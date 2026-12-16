//! Bridge MCP tools to the `AgentTool` trait so they can be used in the agent loop.

use std::sync::Arc;

use async_trait::async_trait;

use {
    crate::{
        error::{Error, Result},
        traits::McpClientTrait,
        types::{McpToolDef, ToolContent, ToolsCallResult},
    },
    chelix_common::tool_lifecycle::RawToolResult,
    chelix_config::schema::McpServerId,
};

/// Recursively strip null values from nested objects and arrays.
///
/// Top-level null stripping is handled by the caller; this recurses into
/// values that are themselves objects or arrays.
fn strip_nulls_recursive(map: &mut serde_json::Map<String, serde_json::Value>) {
    for value in map.values_mut() {
        match value {
            serde_json::Value::Object(inner) => {
                inner.retain(|_, v| !v.is_null());
                strip_nulls_recursive(inner);
            },
            serde_json::Value::Array(arr) => {
                for item in arr.iter_mut() {
                    if let serde_json::Value::Object(inner) = item {
                        inner.retain(|_, v| !v.is_null());
                        strip_nulls_recursive(inner);
                    }
                }
            },
            _ => {},
        }
    }
}

/// An `AgentTool` implementation that delegates to an MCP server via `McpClient`.
pub struct McpToolBridge {
    /// Prefixed tool name: `mcp__<server>__<tool>`.
    prefixed_name: String,
    /// Original tool name on the MCP server.
    original_name: String,
    /// Name of the MCP server this tool belongs to.
    server_name: McpServerId,
    description: String,
    input_schema: serde_json::Value,
    client: Arc<tokio::sync::RwLock<dyn McpClientTrait>>,
}

impl McpToolBridge {
    /// Create a bridge for a single MCP tool.
    pub fn new(
        server_name: &str,
        tool_def: &McpToolDef,
        client: Arc<tokio::sync::RwLock<dyn McpClientTrait>>,
    ) -> Self {
        Self {
            prefixed_name: format!("mcp__{}__{}", server_name, tool_def.name),
            original_name: tool_def.name.clone(),
            server_name: McpServerId::from(server_name),
            description: tool_def
                .description
                .clone()
                .unwrap_or_else(|| format!("MCP tool: {}", tool_def.name)),
            input_schema: tool_def.input_schema.clone(),
            client,
        }
    }

    /// Create bridges for all tools from a client.
    pub fn from_client(
        server_name: &str,
        tools: &[McpToolDef],
        client: Arc<tokio::sync::RwLock<dyn McpClientTrait>>,
    ) -> Vec<Self> {
        tools
            .iter()
            .map(|t| Self::new(server_name, t, Arc::clone(&client)))
            .collect()
    }

    pub fn prefixed_name(&self) -> &str {
        &self.prefixed_name
    }

    /// The MCP server this tool belongs to.
    pub fn server_name(&self) -> &McpServerId {
        &self.server_name
    }
}

/// Trait for agent-callable tools, matching `AgentTool` in chelix-agents.
///
/// We define our own copy here to avoid a circular dependency on chelix-agents.
/// The gateway wires `McpToolBridge` into the `ToolRegistry` via a thin adapter.
#[async_trait]
pub trait McpAgentTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> serde_json::Value;
    async fn execute(&self, params: serde_json::Value) -> Result<RawToolResult>;
}

#[async_trait]
impl McpAgentTool for McpToolBridge {
    fn name(&self) -> &str {
        &self.prefixed_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.input_schema.clone()
    }

    async fn execute(&self, params: serde_json::Value) -> Result<RawToolResult> {
        // Clean up arguments before forwarding to the MCP server:
        // 1. Strip internal metadata keys (e.g. _session_key) injected by the
        //    agent runner — these break servers with strict validation.
        // 2. Strip null values — these arise from strict-mode schema patching
        //    that makes optional properties nullable.  MCP servers expect
        //    optional fields to be absent, not null.
        let params = match params {
            serde_json::Value::Object(mut map) => {
                map.retain(|k, v| !k.starts_with('_') && !v.is_null());
                strip_nulls_recursive(&mut map);
                serde_json::Value::Object(map)
            },
            other => other,
        };

        let client = self.client.read().await;
        tool_result(client.call_tool(&self.original_name, params).await?)
    }
}

fn tool_result(mut result: ToolsCallResult) -> Result<RawToolResult> {
    if result.is_error {
        let text = text_items(&result.content).join("\n");
        return Err(Error::message(format!("MCP tool error: {text}")));
    }
    if result
        .content
        .iter()
        .any(|item| matches!(item, ToolContent::Image { .. }))
    {
        result
            .content
            .retain(|item| !matches!(item, ToolContent::Resource { .. }));
        return Ok(RawToolResult::WithImages(
            serde_json::json!({ "content": result.content }),
        ));
    }
    Ok(RawToolResult::Value(text_result(&result.content)))
}

fn text_items(content: &[ToolContent]) -> Vec<&str> {
    content
        .iter()
        .filter_map(|item| match item {
            ToolContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Render the text portion of an MCP response for the agent lifecycle.
#[must_use]
pub fn text_result(content: &[ToolContent]) -> serde_json::Value {
    let texts = text_items(content);
    match texts.as_slice() {
        [text] => serde_json::from_str(text)
            .unwrap_or_else(|_| serde_json::Value::String((*text).to_owned())),
        _ => serde_json::json!({ "content": texts }),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            client::McpClientState,
            types::{McpToolDef, ToolContent, ToolsCallResult},
        },
        std::sync::Arc,
        tokio::sync::RwLock,
    };

    #[test]
    fn image_content_and_text_with_the_same_json_keep_their_types() -> Result<()> {
        let result = tool_result(ToolsCallResult {
            content: vec![ToolContent::Image {
                data: "AQID".into(),
                mime_type: "image/png".into(),
            }],
            is_error: false,
        })?;
        let RawToolResult::WithImages(image) = result else {
            panic!("expected image content")
        };
        assert_eq!(
            image,
            serde_json::json!({"content":[{"type":"image","data":"AQID","mimeType":"image/png"}]})
        );
        let text = tool_result(ToolsCallResult {
            content: vec![ToolContent::Text {
                text: image.to_string(),
            }],
            is_error: false,
        })?;
        assert!(matches!(text, RawToolResult::Value(value) if value == image));
        Ok(())
    }

    /// Mock MCP client that records the arguments passed to `call_tool`.
    struct MockMcpClient {
        received_args: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    }

    #[async_trait]
    impl McpClientTrait for MockMcpClient {
        fn server_name(&self) -> &str {
            "mock"
        }

        fn state(&self) -> McpClientState {
            McpClientState::Ready
        }

        fn tools(&self) -> &[McpToolDef] {
            &[]
        }

        async fn list_tools(&mut self) -> Result<&[McpToolDef]> {
            Ok(&[])
        }

        async fn call_tool(
            &self,
            _name: &str,
            arguments: serde_json::Value,
        ) -> Result<ToolsCallResult> {
            *self.received_args.lock().await = Some(arguments);
            Ok(ToolsCallResult {
                content: vec![ToolContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
            })
        }

        async fn is_alive(&self) -> bool {
            true
        }

        async fn shutdown(&mut self) {}
    }

    #[test]
    fn test_prefixed_name_format() {
        let name = format!("mcp__{}__{}", "filesystem", "read_file");
        assert_eq!(name, "mcp__filesystem__read_file");
    }

    #[test]
    fn test_double_underscore_separator() {
        // Verify tool names use double underscore for unambiguous splitting.
        let name = "mcp__my-server__read_file";
        let parts: Vec<&str> = name.splitn(3, "__").collect();
        assert_eq!(parts, vec!["mcp", "my-server", "read_file"]);
    }

    #[tokio::test]
    async fn test_execute_strips_internal_metadata() {
        let received = Arc::new(tokio::sync::Mutex::new(None));
        let client = MockMcpClient {
            received_args: Arc::clone(&received),
        };
        let client: Arc<RwLock<dyn McpClientTrait>> = Arc::new(RwLock::new(client));

        let tool_def = McpToolDef {
            name: "read_file".to_string(),
            description: Some("Read a file".to_string()),
            input_schema: serde_json::json!({"type": "object"}),
        };
        let bridge = McpToolBridge::new("fs", &tool_def, client);

        let params = serde_json::json!({
            "path": "/tmp/test.txt",
            "_session_key": "abc123",
            "_accept_language": "en",
            "_conn_id": "conn-42",
            "encoding": "utf-8"
        });

        let result = bridge.execute(params).await;
        assert!(result.is_ok());

        let forwarded = received
            .lock()
            .await
            .take()
            .unwrap_or_else(|| panic!("call_tool was called"));
        let map = forwarded
            .as_object()
            .unwrap_or_else(|| panic!("args should be an object"));

        // Real parameters are forwarded.
        assert_eq!(
            map.get("path").and_then(|v| v.as_str()),
            Some("/tmp/test.txt")
        );
        assert_eq!(map.get("encoding").and_then(|v| v.as_str()), Some("utf-8"));

        // Internal metadata keys are stripped.
        assert!(!map.contains_key("_session_key"));
        assert!(!map.contains_key("_accept_language"));
        assert!(!map.contains_key("_conn_id"));
    }

    #[tokio::test]
    async fn test_execute_passes_non_object_params_unchanged() {
        let received = Arc::new(tokio::sync::Mutex::new(None));
        let client = MockMcpClient {
            received_args: Arc::clone(&received),
        };
        let client: Arc<RwLock<dyn McpClientTrait>> = Arc::new(RwLock::new(client));

        let tool_def = McpToolDef {
            name: "echo".to_string(),
            description: Some("Echo".to_string()),
            input_schema: serde_json::json!({"type": "string"}),
        };
        let bridge = McpToolBridge::new("test", &tool_def, client);

        let params = serde_json::json!("hello");
        let result = bridge.execute(params).await;
        assert!(result.is_ok());

        let forwarded = received
            .lock()
            .await
            .take()
            .unwrap_or_else(|| panic!("call_tool was called"));
        assert_eq!(forwarded, serde_json::json!("hello"));
    }

    #[tokio::test]
    async fn test_execute_strips_null_values() {
        let received = Arc::new(tokio::sync::Mutex::new(None));
        let client = MockMcpClient {
            received_args: Arc::clone(&received),
        };
        let client: Arc<RwLock<dyn McpClientTrait>> = Arc::new(RwLock::new(client));

        let tool_def = McpToolDef {
            name: "add_task".to_string(),
            description: Some("Add a task".to_string()),
            input_schema: serde_json::json!({"type": "object"}),
        };
        let bridge = McpToolBridge::new("todoist", &tool_def, client);

        // Simulate what the LLM sends when optional fields are nullable:
        // real values for used fields, null for unused optional fields.
        let params = serde_json::json!({
            "content": "Buy milk",
            "due_string": "today",
            "description": null,
            "deadline_date": null,
            "parent_id": null
        });

        let result = bridge.execute(params).await;
        assert!(result.is_ok());

        let forwarded = received
            .lock()
            .await
            .take()
            .unwrap_or_else(|| panic!("call_tool was called"));
        let map = forwarded
            .as_object()
            .unwrap_or_else(|| panic!("args should be an object"));

        // Real values are forwarded.
        assert_eq!(
            map.get("content").and_then(|v| v.as_str()),
            Some("Buy milk")
        );
        assert_eq!(
            map.get("due_string").and_then(|v| v.as_str()),
            Some("today")
        );

        // Null values are stripped.
        assert!(!map.contains_key("description"));
        assert!(!map.contains_key("deadline_date"));
        assert!(!map.contains_key("parent_id"));
    }

    #[tokio::test]
    async fn test_execute_strips_nulls_in_nested_objects() {
        let received = Arc::new(tokio::sync::Mutex::new(None));
        let client = MockMcpClient {
            received_args: Arc::clone(&received),
        };
        let client: Arc<RwLock<dyn McpClientTrait>> = Arc::new(RwLock::new(client));

        let tool_def = McpToolDef {
            name: "create".to_string(),
            description: Some("Create".to_string()),
            input_schema: serde_json::json!({"type": "object"}),
        };
        let bridge = McpToolBridge::new("svc", &tool_def, client);

        let params = serde_json::json!({
            "tasks": [
                {
                    "content": "Test",
                    "due": "today",
                    "parent_id": null,
                    "section_id": null
                }
            ],
            "project": {
                "name": "Inbox",
                "color": null
            }
        });

        let result = bridge.execute(params).await;
        assert!(result.is_ok());

        let forwarded = received
            .lock()
            .await
            .take()
            .unwrap_or_else(|| panic!("call_tool was called"));

        // Array item nulls stripped
        let task = &forwarded["tasks"][0];
        assert_eq!(task["content"], "Test");
        assert_eq!(task["due"], "today");
        assert!(task.get("parent_id").is_none());
        assert!(task.get("section_id").is_none());

        // Nested object nulls stripped
        let project = &forwarded["project"];
        assert_eq!(project["name"], "Inbox");
        assert!(project.get("color").is_none());
    }
}
