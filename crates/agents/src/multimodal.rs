//! Model-facing tool results and image data URI conversions.

use {
    anyhow::{Context, ensure},
    base64::{Engine as _, engine::general_purpose::STANDARD as BASE64},
    chelix_media::image_ops::{get_image_metadata, optimize_for_llm},
    image::ImageFormat,
    serde::{Deserialize, Serialize},
};

pub use chelix_common::tool_lifecycle::{
    RawToolResult, ToolImage, ToolResultBlock, ToolResultBlocks,
};

pub enum ToolImageSource {
    Original,
    Optimized { bytes: usize },
}

/// Validate the encoded image and obtain the dimensions of the bytes sent to the model.
pub fn prepare_tool_image(
    media_type: String,
    base64: String,
    source: ToolImageSource,
) -> anyhow::Result<ToolImage> {
    let data = BASE64
        .decode(&base64)
        .context("invalid tool image base64")?;
    let format = image::guess_format(&data).context("invalid tool image format")?;
    ensure!(
        matches!(
            format,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
        ) && format.to_mime_type() == media_type,
        "unsupported or mismatched tool image MIME type"
    );
    match source {
        ToolImageSource::Original => {
            let optimized = optimize_for_llm(&data, None)?;
            let metadata = get_image_metadata(&optimized.data)?;
            Ok(ToolImage {
                media_type: optimized.media_type,
                width: metadata.width,
                height: metadata.height,
                base64: if optimized.was_resized {
                    BASE64.encode(optimized.data)
                } else {
                    base64
                },
            })
        },
        ToolImageSource::Optimized { bytes } => {
            ensure!(data.len() == bytes, "read_media image byte count mismatch");
            let decoded = image::load_from_memory_with_format(&data, format)
                .context("invalid read_media image data")?;
            Ok(ToolImage {
                media_type,
                width: decoded.width(),
                height: decoded.height(),
                base64,
            })
        },
    }
}

/// The content of one tool call's result in the agent conversation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
pub enum ToolResultContent {
    Text(String),
    Blocks {
        #[serde(rename = "toolImage")]
        blocks: ToolResultBlocks,
    },
}

impl ToolResultContent {
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text(s.into())
    }
}

/// Parse a data URI into its components.
///
/// Returns `Some((media_type, data))` for valid data URIs like:
/// - `data:image/png;base64,iVBORw0KGgo...`
/// - `data:image/jpeg;base64,/9j/4AAQ...`
///
/// Returns `None` for invalid or non-base64 data URIs.
pub fn parse_data_uri(uri: &str) -> Option<(&str, &str)> {
    let rest = uri.strip_prefix("data:")?;
    let (media_type, data) = rest.split_once(";base64,")?;
    if media_type.is_empty() || data.is_empty() {
        return None;
    }
    Some((media_type, data))
}

/// Build a data URI from media type and base64 data.
pub fn build_data_uri(media_type: &str, data: &str) -> String {
    format!("data:{media_type};base64,{data}")
}

#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_result_text_serializes_as_string() {
        let result = ToolResultContent::text("Command executed successfully");
        let json = serde_json::to_value(&result).unwrap();

        assert!(json.is_string());
        assert_eq!(json.as_str().unwrap(), "Command executed successfully");
    }

    #[test]
    fn tool_image_round_trips_as_structured_content() {
        let content = ToolResultContent::Blocks {
            blocks: ToolImage {
                media_type: "image/png".into(),
                width: 96,
                height: 64,
                base64: "AQIDBA==".into(),
            }
            .into(),
        };
        let value = serde_json::to_value(&content).unwrap();
        assert_eq!(value["toolImage"][0]["image"]["mediaType"], "image/png");
        assert_eq!(
            serde_json::from_value::<ToolResultContent>(value).unwrap(),
            content
        );
    }

    #[test]
    fn original_image_uses_optimized_bytes_and_dimensions() -> anyhow::Result<()> {
        use chelix_media::image_ops::DEFAULT_MAX_DIMENSION;
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(DEFAULT_MAX_DIMENSION * 2, 32).write_to(&mut png, ImageFormat::Png)?;
        let image = prepare_tool_image(
            "image/png".into(),
            BASE64.encode(png.into_inner()),
            ToolImageSource::Original,
        )?;
        let output = BASE64.decode(image.base64)?;
        assert_eq!(image.media_type, "image/jpeg");
        assert_eq!(image::guess_format(&output)?, ImageFormat::Jpeg);
        let decoded = image::load_from_memory(&output)?;
        assert_eq!(
            (image.width, image.height),
            (decoded.width(), decoded.height())
        );
        assert_eq!(image.width, DEFAULT_MAX_DIMENSION);
        Ok(())
    }

    #[test]
    fn parse_data_uri_png() {
        let uri = "data:image/png;base64,iVBORw0KGgo";
        let (media_type, data) = parse_data_uri(uri).unwrap();
        assert_eq!(media_type, "image/png");
        assert_eq!(data, "iVBORw0KGgo");
    }

    #[test]
    fn parse_data_uri_jpeg() {
        let uri = "data:image/jpeg;base64,/9j/4AAQ";
        let (media_type, data) = parse_data_uri(uri).unwrap();
        assert_eq!(media_type, "image/jpeg");
        assert_eq!(data, "/9j/4AAQ");
    }

    #[test]
    fn parse_data_uri_webp() {
        let uri = "data:image/webp;base64,UklGR";
        let (media_type, data) = parse_data_uri(uri).unwrap();
        assert_eq!(media_type, "image/webp");
        assert_eq!(data, "UklGR");
    }

    #[test]
    fn parse_data_uri_invalid() {
        assert!(parse_data_uri("not a data uri").is_none());
        assert!(parse_data_uri("data:").is_none());
        assert!(parse_data_uri("data:image/png").is_none());
        assert!(parse_data_uri("data:;base64,ABC").is_none());
        assert!(parse_data_uri("data:image/png;base64,").is_none());
    }

    #[test]
    fn build_data_uri_roundtrip() {
        let uri = build_data_uri("image/png", "iVBORw0KGgo");
        let (media_type, data) = parse_data_uri(&uri).unwrap();
        assert_eq!(media_type, "image/png");
        assert_eq!(data, "iVBORw0KGgo");
    }
}
