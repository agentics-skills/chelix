//! Model-facing tool results and image data URI conversions.

use {
    chelix_common::tool_lifecycle::ToolImage,
    serde::{Deserialize, Serialize},
};

/// The content of one tool call's result in the agent conversation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
pub enum ToolResultContent {
    Text(String),
    Image {
        #[serde(rename = "toolImage")]
        image: ToolImage,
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
        let content = ToolResultContent::Image {
            image: ToolImage {
                media_type: "image/png".into(),
                width: 96,
                height: 64,
                base64: "AQIDBA==".into(),
            },
        };
        let value = serde_json::to_value(&content).unwrap();
        assert_eq!(value["toolImage"]["mediaType"], "image/png");
        assert_eq!(
            serde_json::from_value::<ToolResultContent>(value).unwrap(),
            content
        );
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
