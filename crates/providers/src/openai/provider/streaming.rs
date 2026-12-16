use std::pin::Pin;

use {futures::StreamExt, tokio_stream::Stream};

use tracing::{debug, trace};

use crate::{
    http::{retry_after_ms_from_headers, with_retry_after_marker},
    openai_compat::{
        ResponsesEventResult, ResponsesStreamState, SseLineBuffer, SseLineResult,
        StreamingToolState, finalize_responses_stream, finalize_stream, process_openai_sse_line,
        process_responses_sse_line, split_responses_instructions_and_input, to_responses_api_tools,
    },
};

use chelix_agents::{
    model::{ChatMessage, CompletionOptions, StreamEvent},
    multimodal::ToolResultBlock,
};

use super::OpenAiProvider;

impl OpenAiProvider {
    /// Stream using the OpenAI Responses API format (`/responses`) over SSE.
    #[allow(clippy::collapsible_if)]
    pub(super) fn stream_responses_sse(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<serde_json::Value>,
        options: CompletionOptions,
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + '_>> {
        Box::pin(async_stream::stream! {
            let tool_image_count = messages.iter().filter_map(ChatMessage::tool_blocks)
                .flat_map(|(_, blocks)| blocks.blocks())
                .filter(|block| matches!(block, ToolResultBlock::Image { .. })).count();
            let (instructions, input) = split_responses_instructions_and_input(messages);
            let mut body = serde_json::json!({
                "model": self.model,
                "input": input,
                "stream": true,
                "store": false,
            });

            if let Some(instructions) = instructions {
                body["instructions"] = serde_json::Value::String(instructions);
            }

            if !tools.is_empty() {
                match to_responses_api_tools(&tools) {
                    Ok(prepared) => body["tools"] = serde_json::Value::Array(prepared),
                    Err(error) => {
                        yield StreamEvent::Error(error.to_string());
                        return;
                    },
                }
            }
            if let Err(error) = super::core::apply_openai_responses_tool_choice(&mut body, options.tool_choice.as_ref()) {
                yield StreamEvent::Error(error.to_string());
                return;
            }

            if let Some(max_output_tokens) = options.max_output_tokens {
                body["max_output_tokens"] = serde_json::json!(max_output_tokens);
            }

            if let Err(error) = self.apply_reasoning_responses(&mut body) {
                yield StreamEvent::Error(error.to_string());
                return;
            }

            debug!(
                model = %self.model,
                tools_count = tools.len(),
                "openai stream_responses_sse request"
            );
            if tool_image_count > 0 {
                trace!(model = %self.model, tool_image_count, "openai responses stream request with tool images");
            } else {
                trace!(body = %body, "openai responses stream request body");
            }

            let url = self.responses_sse_url();
            let resp = match self
                .client
                .post(&url)
                .header("Authorization", self.bearer_auth_header())
                .header("content-type", "application/json")
                .json(&body)
                .send()
                .await
            {
                Ok(r) => {
                    if let Err(e) = r.error_for_status_ref() {
                        let status = e.status().map(|s| s.as_u16()).unwrap_or(0);
                        let retry_after_ms = retry_after_ms_from_headers(r.headers());
                        let body_text = r.text().await.unwrap_or_default();
                        yield StreamEvent::Error(with_retry_after_marker(
                            format!("HTTP {status}: {body_text}"),
                            retry_after_ms,
                        ));
                        return;
                    }
                    r
                }
                Err(e) => {
                    yield StreamEvent::Error(e.to_string());
                    return;
                }
            };

            let mut byte_stream = resp.bytes_stream();
            let mut buf = SseLineBuffer::default();
            let mut state = ResponsesStreamState::default();
            let mut stream_done = false;

            while let Some(chunk) = byte_stream.next().await {
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(e) => {
                        // The response was cut off. Close the segment so it is
                        // not replayed later as still in progress.
                        for event in state.close_on_transport_error() {
                            yield event;
                        }
                        yield StreamEvent::Error(e.to_string());
                        return;
                    }
                };
                buf.push(&chunk);

                loop {
                    let line = match buf.next_line() {
                        Ok(Some(line)) => line,
                        Ok(None) => break,
                        Err(error) => {
                            for event in state.close_on_transport_error() {
                                yield event;
                            }
                            yield StreamEvent::Error(format!("provider stream sent invalid UTF-8: {error}"));
                            return;
                        }
                    };

                    // Non-data lines carry event names or comments.
                    let Some(data) = sse_data(&line) else {
                        continue;
                    };

                    match process_responses_sse_line(data, &mut state) {
                        ResponsesEventResult::Completed(events) => {
                            for event in events {
                                yield event;
                            }
                            stream_done = true;
                            break;
                        }
                        ResponsesEventResult::Failed(events) => {
                            for event in events {
                                yield event;
                            }
                            return;
                        }
                        ResponsesEventResult::Events(events) => {
                            for event in events {
                                yield event;
                            }
                        }
                    }
                }
                if stream_done {
                    break;
                }
            }

            // Process any residual buffered line on EOF.
            if !stream_done {
                let residual = match buf.finish() {
                    Ok(residual) => residual,
                    Err(error) => {
                        for event in state.close_on_transport_error() {
                            yield event;
                        }
                        yield StreamEvent::Error(format!("provider stream sent invalid UTF-8: {error}"));
                        return;
                    }
                };
                if let Some(data) = residual.as_deref().and_then(sse_data) {
                    match process_responses_sse_line(data, &mut state) {
                        ResponsesEventResult::Completed(events) => {
                            for event in events {
                                yield event;
                            }
                        }
                        ResponsesEventResult::Failed(events) => {
                            for event in events {
                                yield event;
                            }
                            return;
                        }
                        ResponsesEventResult::Events(events) => {
                            for event in events {
                                yield event;
                            }
                        }
                    }
                }
            }

            // Finalize: emit pending ToolCallComplete events + Done with usage.
            for event in finalize_responses_stream(&mut state) {
                yield event;
            }
        })
    }

    #[allow(clippy::collapsible_if)]
    pub(super) fn stream_with_tools_sse(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<serde_json::Value>,
        options: CompletionOptions,
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + '_>> {
        Box::pin(async_stream::stream! {
            let openai_messages = self.serialize_messages_for_request(&messages);
            let mut body = serde_json::json!({
                "model": self.model,
                "messages": openai_messages,
                "stream": true,
                "stream_options": { "include_usage": true },
            });

            if !tools.is_empty() {
                match self.prepare_chat_tools(&tools) {
                    Ok(prepared) => body["tools"] = serde_json::Value::Array(prepared),
                    Err(error) => {
                        yield StreamEvent::Error(error.to_string());
                        return;
                    },
                }
            }
            if let Err(error) = super::core::apply_openai_chat_tool_choice(&mut body, options.tool_choice.as_ref()) {
                yield StreamEvent::Error(error.to_string());
                return;
            }

            if let Some(max_output_tokens) = options.max_output_tokens {
                body["max_completion_tokens"] = serde_json::json!(max_output_tokens);
            }

            if let Err(error) = self.apply_reasoning_effort_chat(&mut body) {
                yield StreamEvent::Error(error.to_string());
                return;
            }

            debug!(
                model = %self.model,
                messages_count = openai_messages.len(),
                tools_count = tools.len(),
                reasoning_effort = ?self.selected_reasoning_effort(),
                "openai stream_with_tools request (sse)"
            );
            trace!(body = %serde_json::to_string(&body).unwrap_or_default(), "openai stream request body (sse)");

            let resp = match self.send_chat_completions_request(&body).await {
                Ok(r) => {
                    if let Err(e) = r.error_for_status_ref() {
                        let status = e.status().map(|s| s.as_u16()).unwrap_or(0);
                        let retry_after_ms = retry_after_ms_from_headers(r.headers());
                        let body_text = r.text().await.unwrap_or_default();
                        yield StreamEvent::Error(with_retry_after_marker(
                            format!("HTTP {status}: {body_text}"),
                            retry_after_ms,
                        ));
                        return;
                    }
                    r
                }
                Err(e) => {
                    yield StreamEvent::Error(e.to_string());
                    return;
                }
            };

            let mut byte_stream = resp.bytes_stream();
            let mut buf = SseLineBuffer::default();
            let mut state = StreamingToolState::default();

            while let Some(chunk) = byte_stream.next().await {
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(e) => {
                        // The response was cut off. Close the segment so it is
                        // not replayed later as still in progress.
                        for event in state.close_on_transport_error() {
                            yield event;
                        }
                        yield StreamEvent::Error(e.to_string());
                        return;
                    }
                };
                buf.push(&chunk);

                loop {
                    let line = match buf.next_line() {
                        Ok(Some(line)) => line,
                        Ok(None) => break,
                        Err(error) => {
                            for event in state.close_on_transport_error() {
                                yield event;
                            }
                            yield StreamEvent::Error(format!("provider stream sent invalid UTF-8: {error}"));
                            return;
                        }
                    };

                    let Some(data) = sse_data(&line) else {
                        continue;
                    };

                    match process_openai_sse_line(data, &mut state) {
                        SseLineResult::Done => {
                            for event in finalize_stream(&mut state) {
                                yield event;
                            }
                            return;
                        }
                        SseLineResult::Events(events) => {
                            for event in events {
                                yield event;
                            }
                        }
                    }
                }
            }

            // Some OpenAI-compatible providers may close the stream without
            // an explicit [DONE] frame or trailing newline. Process any
            // residual buffered line and always finalize on EOF so usage
            // metadata still propagates.
            let residual = match buf.finish() {
                Ok(residual) => residual,
                Err(error) => {
                    for event in state.close_on_transport_error() {
                        yield event;
                    }
                    yield StreamEvent::Error(format!("provider stream sent invalid UTF-8: {error}"));
                    return;
                }
            };
            if let Some(data) = residual.as_deref().and_then(sse_data) {
                match process_openai_sse_line(data, &mut state) {
                    SseLineResult::Done => {
                        for event in finalize_stream(&mut state) {
                            yield event;
                        }
                        return;
                    }
                    SseLineResult::Events(events) => {
                        for event in events {
                            yield event;
                        }
                    }
                }
            }

            for event in finalize_stream(&mut state) {
                yield event;
            }
        })
    }
}

/// Payload of an SSE `data:` line; `None` for empty and non-data lines.
fn sse_data(line: &str) -> Option<&str> {
    if line.is_empty() {
        return None;
    }
    line.strip_prefix("data: ")
        .or_else(|| line.strip_prefix("data:"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use {
        axum::{
            Json, Router, body::Body, http::header::CONTENT_TYPE, response::Response, routing::post,
        },
        chelix_agents::{
            model::{ChatMessage, LlmProvider, StreamEvent, ToolCall},
            multimodal::{ToolResultBlock, ToolResultContent},
        },
        chelix_common::{ProviderSegmentOutcome, tool_lifecycle::ToolImage},
        futures::StreamExt,
        secrecy::SecretString,
    };

    use super::{
        super::core::tests::{configure_image_model, configure_reasoning},
        OpenAiProvider,
    };

    async fn responses_sse_events(body: String) -> Vec<StreamEvent> {
        let app = Router::new().route(
            "/v1/responses",
            post(move || {
                let body = body.clone();
                async move {
                    Response::builder()
                        .header(CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(body))
                        .unwrap()
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider = configure_reasoning(
            OpenAiProvider::new_with_name(
                SecretString::from("test-key"),
                "gpt-5.4".to_string(),
                format!("http://{addr}"),
                "example".to_string(),
            )
            .with_wire_api(chelix_config::schema::WireApi::Responses),
            vec!["off".into()],
            "off".into(),
        );

        provider
            .stream(vec![ChatMessage::user("hello")])
            .collect()
            .await
    }

    #[tokio::test]
    async fn responses_sse_sends_stateless_tool_image_request() {
        let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route(
            "/v1/responses",
            post(move |Json(request): Json<serde_json::Value>| {
                let request_tx = request_tx.clone();
                async move {
                    request_tx.send(request).unwrap();
                    Response::builder()
                        .header(CONTENT_TYPE, "text/event-stream")
                        .body(Body::from("data: [DONE]\n\n"))
                        .unwrap()
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider = configure_image_model(
            OpenAiProvider::new_with_name(
                SecretString::from("test-key"),
                "gpt-5.4".to_string(),
                format!("http://{addr}"),
                "example".to_string(),
            )
            .with_wire_api(chelix_config::schema::WireApi::Responses),
        );
        let arguments = serde_json::json!({"filePath": "/workspace/image.png"});
        let call = ToolCall {
            id: "call_42".into(),
            name: "read_media".into(),
            arguments: arguments.clone(),
            argument_diagnostic: None,
        };
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let image = ToolImage {
            media_type: "image/png".into(),
            width: 1,
            height: 1,
            base64: png.into(),
        };
        let result = ChatMessage::Tool {
            tool_call_id: call.id.clone(),
            content: ToolResultContent::Blocks {
                blocks: image.clone().into(),
            },
        };
        let snapshot = ToolCall {
            id: "call_43".into(),
            name: "mcp__browser__snapshot".into(),
            arguments: serde_json::json!({}),
            argument_diagnostic: None,
        };
        let blue = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAABCAIAAAB7QOjdAAAAD0lEQVQI12NkYPjPwMAAAAQKAQHG3MtRAAAAAElFTkSuQmCC";
        let snapshots = ChatMessage::Tool {
            tool_call_id: snapshot.id.clone(),
            content: ToolResultContent::Blocks {
                blocks: vec![
                    ToolResultBlock::Text {
                        text: "before".into(),
                    },
                    ToolResultBlock::Image {
                        image: image.clone(),
                    },
                    ToolResultBlock::Text {
                        text: "after".into(),
                    },
                    ToolResultBlock::Image {
                        image: ToolImage {
                            width: 2,
                            base64: blue.into(),
                            ..image
                        },
                    },
                ]
                .try_into()
                .unwrap(),
            },
        };
        let events: Vec<_> = provider
            .stream(vec![
                ChatMessage::assistant_with_tools(None, vec![call, snapshot]),
                result,
                snapshots,
            ])
            .collect()
            .await;
        assert!(matches!(events.as_slice(), [StreamEvent::Done(_)]));
        let request = request_rx.recv().await.unwrap();
        assert_eq!(request["stream"], true);
        assert_eq!(request["store"], false);
        assert_eq!(
            request["input"],
            serde_json::json!([
                {"type": "function_call", "name": "read_media", "call_id": "call_42", "arguments": arguments.to_string()},
                {"type": "function_call", "name": "mcp__browser__snapshot", "call_id": "call_43", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_42", "output": [{
                    "type": "input_image", "image_url": format!("data:image/png;base64,{png}"), "detail": "high"
                }]},
                {"type":"function_call_output", "call_id":"call_43", "output":[
                    {"type":"input_text","text":"before"},
                    {"type":"input_image","image_url":format!("data:image/png;base64,{png}"),"detail":"high"},
                    {"type":"input_text","text":"after"},
                    {"type":"input_image","image_url":format!("data:image/png;base64,{blue}"),"detail":"high"}
                ]}
            ])
        );
    }

    #[tokio::test]
    async fn responses_sse_processes_completed_event_without_trailing_newline() {
        let completed = serde_json::json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 12,
                    "output_tokens": 7,
                    "input_tokens_details": { "cached_tokens": 3 }
                }
            }
        });

        let events = responses_sse_events(format!("data: {completed}")).await;

        assert!(matches!(
            events.as_slice(),
            [
                StreamEvent::SegmentStart { .. },
                StreamEvent::ProviderRaw(raw),
                StreamEvent::SegmentClose {
                    outcome: ProviderSegmentOutcome::Completed,
                    ..
                },
                StreamEvent::Done(usage),
            ]
                if raw == &completed
                    && usage.input_tokens == 12
                    && usage.output_tokens == 7
                    && usage.cache_read_tokens == 3
        ));
    }

    #[tokio::test]
    async fn responses_sse_reassembles_multibyte_text_split_across_http_chunks() {
        let delta = serde_json::json!({
            "type": "response.output_text.delta",
            "item_id": "msg_1",
            "delta": "й"
        });
        let completed = serde_json::json!({"type": "response.completed", "response": {}});
        let body = format!("data: {delta}\n\ndata: {completed}\n\n").into_bytes();
        // `й` is two bytes; cut the body between them.
        let split_at = body
            .windows(2)
            .position(|window| window == "й".as_bytes())
            .unwrap()
            + 1;
        let (head, tail) = body.split_at(split_at);
        let chunks = vec![head.to_vec(), tail.to_vec()];

        let app = Router::new().route(
            "/v1/responses",
            post(move || {
                let chunks = chunks.clone();
                async move {
                    let stream = futures::stream::iter(
                        chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
                    );
                    Response::builder()
                        .header(CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let provider = configure_reasoning(
            OpenAiProvider::new_with_name(
                SecretString::from("test-key"),
                "gpt-5.4".to_string(),
                format!("http://{addr}"),
                "example".to_string(),
            )
            .with_wire_api(chelix_config::schema::WireApi::Responses),
            vec!["off".into()],
            "off".into(),
        );

        let events: Vec<_> = provider
            .stream(vec![ChatMessage::user("hello")])
            .collect()
            .await;

        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Delta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "й");
        assert!(matches!(events.last(), Some(StreamEvent::Done(_))));
    }

    #[tokio::test]
    async fn responses_sse_stops_after_failed_event_without_done() {
        let failed = serde_json::json!({
            "type": "response.failed",
            "response": { "error": { "message": "upstream failed" } }
        });

        let events = responses_sse_events(format!("data: {failed}\n\n")).await;

        assert!(matches!(
            events.as_slice(),
            [
                StreamEvent::SegmentStart { .. },
                StreamEvent::ProviderRaw(raw),
                StreamEvent::SegmentClose {
                    outcome: ProviderSegmentOutcome::Failed,
                    ..
                },
                StreamEvent::Error(message),
            ]
                if raw == &failed && message == "upstream failed"
        ));
    }
}
