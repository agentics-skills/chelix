//! Bridge between MCP tools and the agent tool registry.
//!
//! Adapts [`McpToolBridge`](chelix_mcp::tool_bridge::McpToolBridge) (mcp crate)
//! to [`AgentTool`] (agents crate) and provides sync logic to register MCP tools
//! into a [`ToolRegistry`].

use std::sync::Arc;

use {async_trait::async_trait, tokio::sync::RwLock};

#[cfg(feature = "tracing")]
use tracing::info;

use {
    chelix_agents::{
        multimodal::{
            RawToolResult, ToolImageSource, ToolResultBlock, ToolResultBlocks, prepare_tool_image,
        },
        tool_context::ToolExecutionContext,
        tool_registry::{AgentTool, ToolRegistry},
    },
    chelix_mcp::{
        tool_bridge::{McpAgentTool, McpToolBridge, text_result},
        types::ToolContent,
    },
    serde_json::Value,
};

/// Thin adapter that implements `AgentTool` (agents crate) by delegating to
/// `McpToolBridge` which implements `McpAgentTool` (mcp crate).
pub struct McpToolAdapter(pub McpToolBridge);

#[async_trait]
impl AgentTool for McpToolAdapter {
    fn name(&self) -> &str {
        McpAgentTool::name(&self.0)
    }

    fn description(&self) -> &str {
        McpAgentTool::description(&self.0)
    }

    fn parameters_schema(&self) -> Value {
        McpAgentTool::parameters_schema(&self.0)
    }

    async fn execute(&self, params: Value) -> anyhow::Result<Value> {
        Ok(self.0.execute(params).await?.into_value())
    }

    async fn execute_for_runner(
        &self,
        params: Value,
        _: &ToolExecutionContext,
    ) -> anyhow::Result<RawToolResult> {
        Ok(self.0.execute(params).await?)
    }

    async fn take_result_blocks(
        &self,
        result: &mut Value,
    ) -> anyhow::Result<Option<ToolResultBlocks>> {
        take_mcp_blocks(result).await
    }
}

async fn take_mcp_blocks(result: &mut Value) -> anyhow::Result<Option<ToolResultBlocks>> {
    let Some(content) = result.get_mut("content") else {
        return Ok(None);
    };
    let content: Vec<ToolContent> = serde_json::from_value(content.take())?;
    *result = text_result(&content);
    if !content
        .iter()
        .any(|block| matches!(block, ToolContent::Image { .. }))
    {
        return Ok(None);
    }
    tokio::task::spawn_blocking(move || prepare_blocks(content))
        .await?
        .map(Some)
}

fn prepare_blocks(content: Vec<ToolContent>) -> anyhow::Result<ToolResultBlocks> {
    let mut blocks = Vec::with_capacity(content.len());
    for item in content {
        blocks.push(match item {
            ToolContent::Text { text } => ToolResultBlock::Text { text },
            ToolContent::Image { data, mime_type } => ToolResultBlock::Image {
                image: prepare_tool_image(mime_type, data, ToolImageSource::Original)?,
            },
            ToolContent::Resource { .. } => continue,
        });
    }
    ToolResultBlocks::try_from(blocks).map_err(anyhow::Error::msg)
}

/// Synchronize MCP tool bridges into the shared [`ToolRegistry`].
///
/// Removes all existing `mcp__*` tools and re-registers current bridges.
#[cfg_attr(feature = "tracing", tracing::instrument(skip_all, fields(tool_count)))]
pub async fn sync_mcp_tools(
    manager: &chelix_mcp::McpManager,
    registry: &Arc<RwLock<ToolRegistry>>,
) {
    let bridges = manager.tool_bridges().await;

    let mut reg = registry.write().await;

    // Remove all MCP-sourced tools before re-registering current ones.
    reg.unregister_mcp();

    // Register current bridges with their server name metadata.
    let count = bridges.len();
    for bridge in bridges {
        let server = bridge.server_name().clone();
        reg.register_mcp(Box::new(McpToolAdapter(bridge)), server);
    }

    #[cfg(feature = "tracing")]
    if count > 0 {
        info!(tools = count, "MCP tools synced into tool registry");
    }
}

#[cfg(test)]
mod tests {
    use {super::*, chelix_mcp::McpRegistry};

    const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVQI12P4z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC";
    const BLUE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAABCAIAAAB7QOjdAAAAD0lEQVQI12NkYPjPwMAAAAQKAQHG3MtRAAAAAElFTkSuQmCC";

    #[tokio::test]
    async fn extracts_ordered_images_and_projects_their_text() -> anyhow::Result<()> {
        let mut result = serde_json::json!({"content":[
            {"type":"text","text":"first"},
            {"type":"image","data":RED,"mimeType":"image/png"},
            {"type":"text","text":"second"},
            {"type":"image","data":BLUE,"mimeType":"image/png"}
        ]});
        let Some(blocks) = take_mcp_blocks(&mut result).await? else {
            panic!("expected MCP images")
        };
        assert_eq!(result, serde_json::json!({"content":["first","second"]}));
        assert!(matches!(blocks.blocks(), [
            ToolResultBlock::Text { text: first }, ToolResultBlock::Image { image: red },
            ToolResultBlock::Text { text: second }, ToolResultBlock::Image { image: blue }
        ] if first == "first" && red.base64 == RED && red.width == 1 && second == "second" && blue.base64 == BLUE && blue.width == 2));
        Ok(())
    }

    #[tokio::test]
    async fn rejects_a_corrupt_image_in_a_sequence() {
        let mut result = serde_json::json!({"content":[
            {"type":"image","data":RED,"mimeType":"image/png"},
            {"type":"image","data":"iVBORw0KGgo=","mimeType":"image/png"}
        ]});
        assert!(take_mcp_blocks(&mut result).await.is_err());
    }

    /// Minimal fake tool implementing AgentTool for testing sync logic.
    struct FakeTool(&'static str);

    #[async_trait]
    impl AgentTool for FakeTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "fake"
        }

        fn parameters_schema(&self) -> Value {
            serde_json::json!({})
        }

        async fn execute(&self, _params: Value) -> anyhow::Result<Value> {
            Ok(serde_json::json!({}))
        }
    }

    #[tokio::test]
    async fn test_sync_mcp_tools_empty_manager() {
        let registry = Arc::new(RwLock::new(ToolRegistry::new()));
        let reg = McpRegistry::load(&std::path::PathBuf::from("/nonexistent")).unwrap_or_default();
        let manager = chelix_mcp::McpManager::new_with_env_overrides(
            reg,
            std::collections::HashMap::new(),
            std::time::Duration::from_secs(30),
        );

        sync_mcp_tools(&manager, &registry).await;
        let reg_guard = registry.read().await;
        assert!(reg_guard.list_names().is_empty());
    }

    #[tokio::test]
    async fn test_sync_mcp_tools_removes_stale_tools() {
        let registry = Arc::new(RwLock::new(ToolRegistry::new()));
        let reg = McpRegistry::load(&std::path::PathBuf::from("/nonexistent")).unwrap_or_default();
        let manager = chelix_mcp::McpManager::new_with_env_overrides(
            reg,
            std::collections::HashMap::new(),
            std::time::Duration::from_secs(30),
        );

        // Manually register an MCP tool, then sync (which should clear it).
        {
            let mut reg_guard = registry.write().await;
            reg_guard.register_mcp(Box::new(FakeTool("stale_tool")), "stale_server".into());
        }

        sync_mcp_tools(&manager, &registry).await;
        let reg_guard = registry.read().await;
        assert!(
            reg_guard.list_names().is_empty(),
            "stale MCP tools should be removed"
        );
    }

    #[tokio::test]
    async fn test_sync_preserves_non_mcp_tools() {
        let registry = Arc::new(RwLock::new(ToolRegistry::new()));
        let reg = McpRegistry::load(&std::path::PathBuf::from("/nonexistent")).unwrap_or_default();
        let manager = chelix_mcp::McpManager::new_with_env_overrides(
            reg,
            std::collections::HashMap::new(),
            std::time::Duration::from_secs(30),
        );

        // Register a non-MCP tool before sync — it should survive.
        {
            let mut reg_guard = registry.write().await;
            reg_guard.register(Box::new(FakeTool("builtin_tool")));
        }

        sync_mcp_tools(&manager, &registry).await;
        let reg_guard = registry.read().await;
        let names = reg_guard.list_names();
        assert_eq!(names.len(), 1, "non-MCP tool should survive sync");
        assert_eq!(names[0], "builtin_tool");
    }
}
