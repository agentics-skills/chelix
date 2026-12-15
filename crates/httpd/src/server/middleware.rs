//! HTTP middleware stack: CORS, security headers, tracing, compression.

use {
    axum::{
        Router, extract::Request, http::header::ACCEPT_ENCODING, middleware::Next,
        response::Response,
    },
    tower::ServiceExt,
    tower_http::{
        catch_panic::CatchPanicLayer,
        compression::Compression,
        cors::{AllowOrigin, Any, CorsLayer, Vary},
        request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
        sensitive_headers::SetSensitiveHeadersLayer,
        set_header::SetResponseHeaderLayer,
        trace::{DefaultOnRequest, DefaultOnResponse, TraceLayer},
    },
    tracing::Level,
};

use super::handlers::is_same_origin;

/// 2 MiB global request body limit -- sufficient for any JSON API payload, small
/// enough to limit abuse. The upload endpoint has its own 25 MiB limit.
pub(super) const REQUEST_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// Build the CORS layer with dynamic host-based origin validation.
///
/// Instead of `allow_origin(Any)`, this validates the `Origin` header against the
/// request's `Host` header using the same `is_same_origin` logic as the WebSocket
/// CSWSH protection. This is secure for Docker/cloud deployments where the hostname
/// is unknown at build time -- the server dynamically allows its own origin at
/// request time.
pub(super) fn build_cors_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(
            |origin: &axum::http::HeaderValue, parts: &axum::http::request::Parts| {
                let origin_str = origin.to_str().unwrap_or("");
                let host = parts
                    .headers
                    .get(axum::http::header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                is_same_origin(origin_str, host)
            },
        ))
        .allow_methods(Any)
        .allow_headers(Any)
        .vary(Vary::default())
}

async fn compress_response(mut req: Request, next: Next) -> Response {
    use {
        axum::{
            http::{HeaderValue, StatusCode},
            response::IntoResponse,
        },
        http_encoding_headers::{Encoding, decode_header_value},
    };

    let values = req.headers().get_all(ACCEPT_ENCODING);
    if !values.iter().any(|value| {
        value
            .as_bytes()
            .iter()
            .any(|byte| matches!(*byte, b'*' | b'i' | b'I'))
    }) {
        let Ok(response) = Compression::new(next).oneshot(req).await;
        return response.into_response();
    }

    // Negotiate explicit offers only, preserving the handler's status for identity responses.
    let originals = values.iter().cloned().collect::<Vec<_>>();
    let offers = originals
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|line| line.split(','))
        .filter(|part| {
            decode_header_value(&part.to_ascii_lowercase()).is_ok_and(|pairs| {
                pairs
                    .iter()
                    .any(|(coding, weight)| !matches!(coding, Encoding::Wildcard) && *weight > 0.0)
            })
        })
        .collect::<Vec<_>>()
        .join(",");
    let Ok(value) = HeaderValue::try_from(offers) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    req.headers_mut().insert(ACCEPT_ENCODING, value);
    let inner = next.map_request(move |mut request: Request| {
        request.headers_mut().remove(ACCEPT_ENCODING);
        for value in &originals {
            request.headers_mut().append(ACCEPT_ENCODING, value.clone());
        }
        request
    });
    let Ok(response) = Compression::new(inner).oneshot(req).await;
    response.into_response()
}

/// Apply the full middleware stack to the router.
///
/// Layer order (outermost -> innermost for requests):
/// 1. `CatchPanicLayer` -- converts handler panics to 500s
/// 2. `SetSensitiveHeadersLayer` -- marks Authorization/Cookie as redacted
/// 3. `SetRequestIdLayer` -- generates x-request-id before tracing
/// 4. `TraceLayer` (optional) -- logs requests with redacted headers + request ID
/// 5. `CorsLayer` -- handles preflight; logged by trace
/// 6. `PropagateRequestIdLayer` -- copies x-request-id to response
/// 7. Security response headers -- X-Content-Type-Options, X-Frame-Options, etc.
/// 8. `RequestBodyLimitLayer` -- rejects oversized bodies
/// 9. `compress_response` (innermost) -- compresses response body
pub(super) fn apply_middleware_stack<S>(
    router: Router<S>,
    cors: CorsLayer,
    http_request_logs: bool,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    use axum::http::{HeaderValue, header};

    // Inner layers: compression, body limit, security headers, request ID propagation.
    let router = router
        .layer(axum::middleware::from_fn(compress_response))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            REQUEST_BODY_LIMIT,
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::HeaderName::from_static("x-frame-options"),
            HeaderValue::from_static("sameorigin"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("strict-origin-when-cross-origin"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::HeaderName::from_static("permissions-policy"),
            HeaderValue::from_static(
                "camera=(), microphone=(self), geolocation=(), payment=(), autoplay=(self)",
            ),
        ))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(cors);

    // Optional trace layer -- sees redacted headers and request ID.
    let router = apply_http_trace_layer(router, http_request_logs);

    // Outer layers: request ID generation, sensitive header marking, panic catching.
    router
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(SetSensitiveHeadersLayer::new([
            header::AUTHORIZATION,
            header::COOKIE,
            header::SET_COOKIE,
        ]))
        .layer(CatchPanicLayer::new())
}

/// Apply optional HTTP request/response tracing layer.
fn apply_http_trace_layer<S>(router: Router<S>, enabled: bool) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    if enabled {
        let http_trace = TraceLayer::new_for_http()
            .make_span_with(|request: &axum::http::Request<_>| {
                let request_id = request
                    .headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-")
                    .to_owned();
                let user_agent = request
                    .headers()
                    .get(axum::http::header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-")
                    .to_owned();
                let referer = request
                    .headers()
                    .get(axum::http::header::REFERER)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-")
                    .to_owned();
                tracing::info_span!(
                    "http_request",
                    method = %request.method(),
                    uri = %request.uri(),
                    request_id = %request_id,
                    user_agent = %user_agent,
                    referer = %referer
                )
            })
            .on_request(DefaultOnRequest::new().level(Level::INFO))
            .on_response(DefaultOnResponse::new().level(Level::INFO));
        router.layer(http_trace)
    } else {
        router
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{HeaderMap, HeaderValue, StatusCode, header},
        routing::get,
    };

    use super::*;

    #[tokio::test]
    async fn cors_layer_sets_preflight_vary_headers() -> Result<(), Box<dyn std::error::Error>> {
        let app = Router::new()
            .route("/", get(|| async { StatusCode::OK }))
            .layer(build_cors_layer());
        let response = app.oneshot(Request::new(Body::empty())).await?;
        let vary = response
            .headers()
            .get_all(header::VARY)
            .iter()
            .map(HeaderValue::to_str)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(vary, [
            "origin, access-control-request-method, access-control-request-headers"
        ]);
        Ok(())
    }

    #[tokio::test]
    async fn compression_preserves_status_vary_and_request_headers()
    -> Result<(), Box<dyn std::error::Error>> {
        let router = Router::new().route(
            "/",
            get(|headers: HeaderMap| async move {
                let mut seen = HeaderMap::new();
                for value in headers.get_all(ACCEPT_ENCODING) {
                    seen.append("seen", value.clone());
                }
                (StatusCode::ACCEPTED, seen, "a".repeat(1024))
            }),
        );
        let app = router.layer(axum::middleware::from_fn(compress_response));
        let cases: &[(&[&str], Option<&str>)] = &[
            (&["*"], None),
            (&["*;q=0"], None),
            (&["identity;q=0"], None),
            (&["IDENTITY ; Q=0.000"], None),
            (&["*;q=1, gzip;q=0.1"], Some("gzip")),
            (&["identity;q=0", "zstd"], Some("zstd")),
            (&["identity;q=1, gzip;q=0.5"], None),
        ];
        for &(lines, expected) in cases {
            let mut request = Request::new(Body::empty());
            for line in lines {
                request.headers_mut().append(ACCEPT_ENCODING, line.parse()?);
            }
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::ACCEPTED, "{lines:?}");
            let headers = response.headers();
            let encoding = headers
                .get(header::CONTENT_ENCODING)
                .map(HeaderValue::to_str)
                .transpose()?;
            assert_eq!(encoding, expected, "{lines:?}");
            let vary = headers
                .get_all(header::VARY)
                .iter()
                .map(HeaderValue::to_str)
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(vary, ["accept-encoding"], "{lines:?}");
            let seen = headers
                .get_all("seen")
                .iter()
                .map(HeaderValue::to_str)
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(seen, lines);
        }
        Ok(())
    }
}
