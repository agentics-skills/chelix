use {
    crate::multimodal::{RawToolResult, ToolResultBlocks},
    anyhow::Result,
    async_trait::async_trait,
    chelix_config::schema::McpServerId,
    std::{
        collections::{HashMap, HashSet},
        sync::{Arc, Mutex},
    },
    tracing::warn,
};

pub use crate::tool_schema_defaults::ToolSchemaDefaults;

/// In-context truncation behavior for a tool's results.
///
/// Full outputs are always persisted to disk regardless of this setting;
/// it only controls whether the in-context copy may be truncated. `Off`
/// prevents recursion for tools that intentionally return oversized
/// content (e.g. a Read mode that reads persisted tool results back).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Truncation {
    /// Keep the leading bytes up to the budget, then append the full-output pointer.
    #[default]
    Standard,
    /// Keep a caller-supplied leading prefix, then the trailing bytes that fit in the remaining budget, and append the full-output pointer. A zero prefix keeps only the trailing bytes.
    End,
    /// Never truncate the in-context copy of this result.
    Off,
}

/// On-disk representation for a tool's complete result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolResultPersistence {
    /// Do not persist this result. Tools that select this must also disable
    /// truncation so an oversized result never loses its full-output pointer.
    Off,
    /// Persist the exact agent-facing result. Strings use `content.txt`;
    /// structured values use `content.json` plus `schema.json`.
    #[default]
    On,
}

/// Agent-callable tool.
#[async_trait]
pub trait AgentTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> serde_json::Value;
    /// Parameter schema with the current runtime defaults interpolated.
    /// Default keeps `parameters_schema()` unchanged.
    fn parameters_schema_with_defaults(&self, _defaults: &ToolSchemaDefaults) -> serde_json::Value {
        self.parameters_schema()
    }
    /// Validate fully enriched parameters before the runner emits a
    /// caller-visible start event. Implementations should use this for
    /// constraints that cannot be expressed by the runner's lightweight
    /// top-level schema validator.
    fn validate(&self, _params: &serde_json::Value) -> Result<()> {
        Ok(())
    }
    /// Produce a UI-only representation for a lifecycle stage.
    fn ui_presentation(
        &self,
        _lifecycle: &chelix_common::tool_lifecycle::ToolLifecycleEvent,
    ) -> Result<Option<chelix_sessions::ui_history_types::UiPresentation>> {
        Ok(None)
    }
    /// Truncation behavior for this call's result. Tools can override this
    /// per tool (ignore `params`) or per call (inspect `params`). This is an
    /// internal knob — it is never exposed through the tool's JSON schema.
    fn truncation(&self, _params: &serde_json::Value) -> Truncation {
        Truncation::Standard
    }
    /// Whether to persist this call's complete agent-facing result.
    fn result_persistence(&self, _params: &serde_json::Value) -> ToolResultPersistence {
        ToolResultPersistence::On
    }
    /// Optional per-call in-context byte budget. When `Some`, used instead of
    /// `max_tool_result_bytes` for this result.
    fn in_context_result_bytes(&self, _params: &serde_json::Value) -> Option<usize> {
        None
    }
    /// Leading bytes of this call's command status to keep when truncation is End. The default is 0.
    fn in_context_preserved_prefix(
        &self,
        _params: &serde_json::Value,
        _raw_result: &serde_json::Value,
    ) -> usize {
        0
    }
    /// Convert the raw implementation/protocol result into the value exposed
    /// to the LLM and persisted as tool context. The default contract exposes
    /// the complete raw value unchanged, including MCP structured results.
    async fn agent_result(
        &self,
        _params: &serde_json::Value,
        raw_result: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        Ok(raw_result.clone())
    }
    /// Extract ordered blocks from the hook-approved result, retaining its text projection.
    async fn take_result_blocks(
        &self,
        _result: &mut serde_json::Value,
    ) -> Result<Option<ToolResultBlocks>> {
        anyhow::bail!("{} returned images without a block extractor", self.name())
    }
    /// Preserve the result kind selected by the tool alongside its hook payload.
    async fn execute_for_runner(
        &self,
        params: serde_json::Value,
        context: &crate::tool_context::ToolExecutionContext,
    ) -> Result<RawToolResult> {
        self.execute_with_context(params, context)
            .await
            .map(RawToolResult::Value)
    }
    async fn execute(&self, params: serde_json::Value) -> Result<serde_json::Value>;
    /// Execute with trusted runner context separated from public tool arguments.
    ///
    /// The default dispatches the runner-enriched internal execution payload.
    /// Tools that consume typed context override this method and read their
    /// public arguments from `params`.
    async fn execute_with_context(
        &self,
        params: serde_json::Value,
        context: &crate::tool_context::ToolExecutionContext,
    ) -> Result<serde_json::Value> {
        self.execute(context.execution_arguments().cloned().unwrap_or(params))
            .await
    }
}

/// Where a tool originates from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSource {
    /// Built-in tool shipped with the binary.
    Builtin,
    /// Tool provided by an MCP server.
    Mcp { server: McpServerId },
}

/// Internal entry pairing a tool with its source metadata.
pub(crate) struct ToolEntry {
    pub(crate) tool: Arc<dyn AgentTool>,
    pub(crate) source: ToolSource,
}

/// A public tool's name and short description for the prompt catalog.
///
/// Unlike [`ToolRegistry::list_schemas`], the catalog ignores lazy schema
/// visibility, so every allowed public tool is always advertised by name.
/// It never carries parameter schemas — those are fetched on demand via
/// `get_tool` in lazy mode, or sent through the API in full mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCatalogEntry {
    pub name: String,
    pub description: String,
}

/// Shared set of tool names whose schemas are visible in lazy registry mode.
///
/// Uses `std::sync::Mutex` (not tokio) because the lock is held for
/// microseconds — just a `HashSet` insert/lookup — and this keeps
/// `list_schemas()` usable from sync contexts.
pub(crate) type LazyVisibleTools = Arc<Mutex<HashSet<String>>>;

/// Registry of available tools for an agent run.
///
/// Tools are stored as `Arc<dyn AgentTool>` so the registry can be cheaply
/// cloned (e.g. for sub-agents that need a filtered copy of the parent's tools).
pub struct ToolRegistry {
    tools: HashMap<String, ToolEntry>,
    /// In lazy mode, only these tool schemas are exposed through `list_schemas()`.
    /// Execution still uses the full `tools` map.
    lazy_visible: Option<LazyVisibleTools>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            lazy_visible: None,
        }
    }

    pub(crate) fn set_lazy_visible(&mut self, visible: LazyVisibleTools) {
        self.lazy_visible = Some(visible);
    }

    fn with_tools(&self, tools: HashMap<String, ToolEntry>) -> Self {
        Self {
            tools,
            lazy_visible: self.lazy_visible.clone(),
        }
    }

    /// Register a built-in tool. Warns (and overwrites) on name collision.
    pub fn register(&mut self, tool: Box<dyn AgentTool>) {
        let name = tool.name().to_string();
        let new_source = ToolSource::Builtin;
        if let Some(existing) = self.tools.get(&name) {
            warn!(
                tool = %name,
                old_source = ?existing.source,
                new_source = ?new_source,
                "tool name collision — new registration overwrites existing entry"
            );
        }
        self.tools.insert(name, ToolEntry {
            tool: Arc::from(tool),
            source: new_source,
        });
    }

    /// Register a tool from an MCP server. Warns (and overwrites) on name collision.
    pub fn register_mcp(&mut self, tool: Box<dyn AgentTool>, server: McpServerId) {
        let name = tool.name().to_string();
        let new_source = ToolSource::Mcp { server };
        if let Some(existing) = self.tools.get(&name) {
            warn!(
                tool = %name,
                old_source = ?existing.source,
                new_source = ?new_source,
                "tool name collision — new registration overwrites existing entry"
            );
        }
        self.tools.insert(name, ToolEntry {
            tool: Arc::from(tool),
            source: new_source,
        });
    }

    /// Replace an existing tool by name, preserving its source metadata.
    ///
    /// Returns `true` if an existing tool was replaced, `false` if this was a new entry.
    pub fn replace(&mut self, tool: Box<dyn AgentTool>) -> bool {
        let name = tool.name().to_string();
        let source = self
            .tools
            .get(&name)
            .map(|entry| entry.source.clone())
            .unwrap_or(ToolSource::Builtin);
        self.tools
            .insert(name, ToolEntry {
                tool: Arc::from(tool),
                source,
            })
            .is_some()
    }

    pub fn unregister(&mut self, name: &str) -> bool {
        self.tools.remove(name).is_some()
    }

    /// Remove all MCP-sourced tools. Returns the number of tools removed.
    pub fn unregister_mcp(&mut self) -> usize {
        let before = self.tools.len();
        self.tools
            .retain(|_, entry| !matches!(entry.source, ToolSource::Mcp { .. }));
        before - self.tools.len()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn AgentTool>> {
        self.tools.get(name).map(|e| Arc::clone(&e.tool))
    }

    pub fn list_schemas(&self, defaults: &ToolSchemaDefaults) -> Vec<serde_json::Value> {
        let visible = self
            .lazy_visible
            .as_ref()
            .map(|names| names.lock().unwrap_or_else(|e| e.into_inner()));
        let mut schemas: Vec<serde_json::Value> = self
            .tools
            .iter()
            .filter(|(name, _)| {
                visible
                    .as_ref()
                    .is_none_or(|visible| visible.contains(name.as_str()))
            })
            .map(|(_, entry)| entry_to_schema(entry, defaults))
            .collect();
        schemas.sort_by(|left, right| {
            let left_name = left
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let right_name = right
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            left_name.cmp(right_name)
        });
        schemas
    }

    /// Public tools available in the current filtered registry.
    ///
    /// Ignores lazy schema visibility: every tool is returned, including
    /// `get_tool` when the registry is lazy-wrapped.
    /// Sorted by name. Returns only `name` + `description`, never parameter
    /// schemas — it is the discovery catalog, not the API schema list.
    #[must_use]
    pub fn list_catalog(&self) -> Vec<ToolCatalogEntry> {
        let mut catalog: Vec<ToolCatalogEntry> = self
            .tools
            .iter()
            .map(|(name, entry)| ToolCatalogEntry {
                name: name.clone(),
                description: entry.tool.description().to_string(),
            })
            .collect();
        catalog.sort_by(|left, right| left.name.cmp(&right.name));
        catalog
    }

    /// List tool names currently visible through schema discovery.
    pub fn list_names(&self) -> Vec<String> {
        let visible = self
            .lazy_visible
            .as_ref()
            .map(|names| names.lock().unwrap_or_else(|e| e.into_inner()));
        let mut names: Vec<String> = self
            .tools
            .keys()
            .filter(|name| {
                visible
                    .as_ref()
                    .is_none_or(|visible| visible.contains(name.as_str()))
            })
            .cloned()
            .collect();
        names.sort();
        names
    }

    /// Clone the registry, excluding tools whose names start with `prefix`.
    pub fn clone_without_prefix(&self, prefix: &str) -> ToolRegistry {
        let tools = self
            .tools
            .iter()
            .filter(|(name, _)| !name.starts_with(prefix))
            .map(|(name, entry)| {
                (name.clone(), ToolEntry {
                    tool: Arc::clone(&entry.tool),
                    source: entry.source.clone(),
                })
            })
            .collect();
        self.with_tools(tools)
    }

    /// Clone the registry, excluding tools whose names are in `exclude`.
    pub fn clone_without(&self, exclude: &[&str]) -> ToolRegistry {
        let tools = self
            .tools
            .iter()
            .filter(|(name, _)| !exclude.contains(&name.as_str()))
            .map(|(name, entry)| {
                (name.clone(), ToolEntry {
                    tool: Arc::clone(&entry.tool),
                    source: entry.source.clone(),
                })
            })
            .collect();
        self.with_tools(tools)
    }

    /// Clone the registry keeping only tools that match `predicate`.
    pub fn clone_allowed_by<F>(&self, mut predicate: F) -> ToolRegistry
    where
        F: FnMut(&str) -> bool,
    {
        self.clone_allowed_entries(|name, _| predicate(name))
    }

    /// Clone the registry keeping only tools whose name and source metadata match `predicate`.
    pub fn clone_allowed_entries<F>(&self, mut predicate: F) -> ToolRegistry
    where
        F: FnMut(&str, &ToolSource) -> bool,
    {
        let tools = self
            .tools
            .iter()
            .filter(|(name, entry)| predicate(name, &entry.source))
            .map(|(name, entry)| {
                (name.clone(), ToolEntry {
                    tool: Arc::clone(&entry.tool),
                    source: entry.source.clone(),
                })
            })
            .collect();
        self.with_tools(tools)
    }
}

fn entry_to_schema(e: &ToolEntry, defaults: &ToolSchemaDefaults) -> serde_json::Value {
    let parameters = e.tool.parameters_schema_with_defaults(defaults);
    let mut schema = serde_json::json!({
        "name": e.tool.name(),
        "description": e.tool.description(),
        "parameters": parameters,
    });
    match &e.source {
        ToolSource::Builtin => {
            schema["source"] = serde_json::json!("builtin");
        },
        ToolSource::Mcp { server } => {
            schema["source"] = serde_json::json!("mcp");
            schema["mcpServer"] = serde_json::json!(server.as_str());
        },
    }
    schema
}

#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;
    fn schema_defaults() -> ToolSchemaDefaults {
        let tools = chelix_config::schema::ToolsConfig::default();
        ToolSchemaDefaults {
            max_tool_result_bytes: tools.max_tool_result_bytes,
            execute_command_default_timeout_secs: tools.execute_command.default_timeout_secs,
        }
    }

    struct DummyTool {
        name: String,
    }

    #[async_trait]
    impl AgentTool for DummyTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "test"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }

        async fn execute(&self, _params: serde_json::Value) -> Result<serde_json::Value> {
            Ok(serde_json::json!({}))
        }
    }

    #[test]
    fn test_clone_without_prefix() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "execute_command".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "read_file".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "mcp__github_search".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "mcp__memory_store".to_string(),
        }));

        let filtered = registry.clone_without_prefix("mcp__");
        assert_eq!(filtered.list_schemas(&schema_defaults()).len(), 2);
        assert!(filtered.get("execute_command").is_some());
        assert!(filtered.get("read_file").is_some());
        assert!(filtered.get("mcp__github_search").is_none());
        assert!(filtered.get("mcp__memory_store").is_none());
    }

    #[test]
    fn test_clone_without_prefix_no_match() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "execute_command".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "read_file".to_string(),
        }));

        let filtered = registry.clone_without_prefix("mcp__");
        assert_eq!(filtered.list_schemas(&schema_defaults()).len(), 2);
    }

    #[test]
    fn test_unregister_mcp() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "execute_command".to_string(),
        }));
        registry.register_mcp(
            Box::new(DummyTool {
                name: "mcp__github__search".to_string(),
            }),
            McpServerId::from("github"),
        );
        registry.register_mcp(
            Box::new(DummyTool {
                name: "mcp__memory__store".to_string(),
            }),
            McpServerId::from("memory"),
        );

        let removed = registry.unregister_mcp();
        assert_eq!(removed, 2);
        assert_eq!(registry.list_schemas(&schema_defaults()).len(), 1);
        assert!(registry.get("execute_command").is_some());
    }

    #[test]
    fn test_list_schemas_includes_source() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "execute_command".to_string(),
        }));
        registry.register_mcp(
            Box::new(DummyTool {
                name: "mcp__github__search".to_string(),
            }),
            McpServerId::from("github"),
        );

        let schemas = registry.list_schemas(&schema_defaults());
        let builtin = schemas
            .iter()
            .find(|s| s["name"] == "execute_command")
            .expect("execute_command should exist");
        assert_eq!(builtin["source"], "builtin");
        assert!(builtin.get("mcpServer").is_none() || builtin["mcpServer"].is_null());

        let mcp = schemas
            .iter()
            .find(|s| s["name"] == "mcp__github__search")
            .expect("mcp tool should exist");
        assert_eq!(mcp["source"], "mcp");
        assert_eq!(mcp["mcpServer"], "github");
    }

    #[test]
    fn test_list_names() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "execute_command".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "read_file".to_string(),
        }));

        let names = registry.list_names();
        assert_eq!(names, vec![
            "execute_command".to_string(),
            "read_file".to_string()
        ]);
    }

    #[test]
    fn test_list_schemas_are_sorted_by_name() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "zeta".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "alpha".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "mu".to_string(),
        }));

        let names: Vec<String> = registry
            .list_schemas(&schema_defaults())
            .into_iter()
            .filter_map(|schema| {
                schema
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(ToString::to_string)
            })
            .collect();

        assert_eq!(names, vec!["alpha", "mu", "zeta"]);
    }

    #[test]
    fn test_get_returns_cloned_tool_handle() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "execute_command".to_string(),
        }));
        assert!(registry.get("execute_command").is_some());
        assert!(registry.get("missing").is_none());
    }

    #[test]
    fn test_register_collision_overwrites_with_warning() {
        // The warn! output is emitted via tracing; we assert the overwrite
        // semantics and trust the log at runtime.
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "read_file".to_string(),
        }));
        // Same name again — should overwrite, warn logged.
        registry.register(Box::new(DummyTool {
            name: "read_file".to_string(),
        }));
        assert_eq!(registry.list_names(), vec!["read_file".to_string()]);
    }

    #[test]
    fn test_register_mcp_overwriting_builtin_warns() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "read_file".to_string(),
        }));
        registry.register_mcp(
            Box::new(DummyTool {
                name: "read_file".to_string(),
            }),
            McpServerId::from("filesystem"),
        );
        // Source should now be Mcp even though the builtin was registered first.
        let schema = registry
            .list_schemas(&schema_defaults())
            .into_iter()
            .find(|schema| {
                schema.get("name").and_then(serde_json::Value::as_str) == Some("read_file")
            })
            .unwrap();
        assert_eq!(
            schema.get("source").and_then(serde_json::Value::as_str),
            Some("mcp")
        );
    }

    #[test]
    fn test_list_catalog_sorted_name_and_description_only() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "zeta".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "alpha".to_string(),
        }));

        let catalog = registry.list_catalog();
        assert_eq!(catalog, vec![
            ToolCatalogEntry {
                name: "alpha".to_string(),
                description: "test".to_string(),
            },
            ToolCatalogEntry {
                name: "zeta".to_string(),
                description: "test".to_string(),
            },
        ]);
    }

    #[test]
    fn test_list_catalog_ignores_lazy_visibility() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "execute_command".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "read_file".to_string(),
        }));
        // Restrict lazy schema visibility to a single tool.
        let visible: LazyVisibleTools =
            Arc::new(Mutex::new(HashSet::from(["execute_command".to_string()])));
        registry.set_lazy_visible(visible);

        // Schemas honor the lazy gate…
        assert_eq!(registry.list_schemas(&schema_defaults()).len(), 1);
        // …but the catalog advertises every public tool regardless.
        let names: Vec<String> = registry
            .list_catalog()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, vec![
            "execute_command".to_string(),
            "read_file".to_string()
        ]);
    }

    #[test]
    fn test_clone_allowed_by() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(DummyTool {
            name: "execute_command".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "read_file".to_string(),
        }));
        registry.register(Box::new(DummyTool {
            name: "session_state".to_string(),
        }));

        let filtered =
            registry.clone_allowed_by(|name| name.starts_with("read") || name == "execute_command");
        let names = filtered.list_names();
        assert_eq!(names, vec![
            "execute_command".to_string(),
            "read_file".to_string()
        ]);
    }

    struct BudgetSchemaTool;

    #[async_trait]
    impl AgentTool for BudgetSchemaTool {
        fn name(&self) -> &str {
            "budget_schema_tool"
        }

        fn description(&self) -> &str {
            "test"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({ "source": "plain" })
        }

        fn parameters_schema_with_defaults(
            &self,
            defaults: &ToolSchemaDefaults,
        ) -> serde_json::Value {
            serde_json::json!({ "source": "budget", "maxToolResultBytes": defaults.max_tool_result_bytes, "timeoutSecs": defaults.execute_command_default_timeout_secs })
        }

        async fn execute(&self, _params: serde_json::Value) -> Result<serde_json::Value> {
            Ok(serde_json::json!({}))
        }
    }

    #[test]
    fn list_schemas_interpolates_explicit_defaults() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(BudgetSchemaTool));
        assert_eq!(
            registry
                .get("budget_schema_tool")
                .unwrap()
                .parameters_schema()["source"],
            "plain"
        );
        let defaults = ToolSchemaDefaults {
            max_tool_result_bytes: 999,
            execute_command_default_timeout_secs: 77,
        };
        let schema = registry.list_schemas(&defaults);
        assert_eq!(schema[0]["parameters"]["source"], "budget");
        assert_eq!(schema[0]["parameters"]["maxToolResultBytes"], 999);
        assert_eq!(schema[0]["parameters"]["timeoutSecs"], 77);

        let cloned = registry.clone_without(&[]);
        assert_eq!(
            cloned.list_schemas(&defaults)[0]["parameters"]["maxToolResultBytes"],
            999
        );
    }

    #[tokio::test]
    async fn schema_generation_reads_updated_defaults_and_keeps_lazy_entries() -> Result<()> {
        let mut config = chelix_config::ChelixConfig::default();
        config.agents.entries.insert(
            "main".to_owned(),
            chelix_config::AgentConfig::new(
                "Main",
                "test::model",
                chelix_config::schema::ReasoningEffort::from("off"),
            ),
        );
        config.tools.max_tool_result_bytes = 100;
        config.tools.execute_command.default_timeout_secs = 30;
        let fixture = crate::test_support::ConfigFixture::new(config).await?;
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(BudgetSchemaTool));
        let first = ToolSchemaDefaults::read(&fixture.service, "main").await?;
        let first_schema = registry.list_schemas(&first);
        assert_eq!(first_schema[0]["parameters"]["maxToolResultBytes"], 100);
        assert_eq!(first_schema[0]["parameters"]["timeoutSecs"], 30);

        fixture
            .service
            .update(|config| {
                config.tools.max_tool_result_bytes = 200;
                config.tools.execute_command.default_timeout_secs = 45;
                Ok(())
            })
            .await?;
        let second = ToolSchemaDefaults::read(&fixture.service, "main").await?;
        let second_schema = registry.list_schemas(&second);
        assert_eq!(second_schema[0]["parameters"]["maxToolResultBytes"], 200);
        assert_eq!(second_schema[0]["parameters"]["timeoutSecs"], 45);
        let lazy = crate::lazy_tools::wrap_registry_lazy(registry.clone_without(&[]), &second)?;

        fixture
            .service
            .update(|config| {
                config
                    .agents
                    .entries
                    .get_mut("main")
                    .unwrap()
                    .max_tool_result_bytes = Some(300);
                config.tools.execute_command.default_timeout_secs = 60;
                Ok(())
            })
            .await?;
        let third = ToolSchemaDefaults::read(&fixture.service, "main").await?;
        let third_schema = registry.list_schemas(&third);
        assert_eq!(third_schema[0]["parameters"]["maxToolResultBytes"], 300);
        assert_eq!(third_schema[0]["parameters"]["timeoutSecs"], 60);
        let revealed = lazy
            .get("get_tool")
            .unwrap()
            .execute(serde_json::json!({"name": "budget_schema_tool"}))
            .await?;
        assert_eq!(revealed["parameters"]["maxToolResultBytes"], 200);
        assert_eq!(revealed["parameters"]["timeoutSecs"], 45);
        let rebuilt = crate::lazy_tools::wrap_registry_lazy(registry, &third)?;
        let revealed = rebuilt
            .get("get_tool")
            .unwrap()
            .execute(serde_json::json!({"name": "budget_schema_tool"}))
            .await?;
        assert_eq!(revealed["parameters"]["maxToolResultBytes"], 300);
        assert_eq!(revealed["parameters"]["timeoutSecs"], 60);

        fixture
            .service
            .update(|config| {
                config.agents.entries.remove("main");
                Ok(())
            })
            .await?;
        let error = ToolSchemaDefaults::read(&fixture.service, "main")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "agent 'main' is not configured");
        Ok(())
    }
}
