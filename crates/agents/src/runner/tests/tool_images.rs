use std::sync::{Arc, Mutex};

use {
    async_trait::async_trait,
    chelix_common::{
        hooks::{HookAction, HookEvent, HookHandler, HookPayload, HookRegistry},
        tool_lifecycle::{ToolImage, ToolLifecycleUpdate},
    },
    chelix_sessions::ToolResultStore,
    serde_json::{Value, json},
    tokio_util::sync::CancellationToken,
};

use {
    super::helpers::{
        TEST_CONTEXT_WINDOW, TEST_MAX_INPUT_TOKENS, TEST_MAX_OUTPUT_TOKENS,
        evaluate_context_budget, recording_tool_lifecycle, test_config_fixture,
    },
    crate::{
        model::ToolCall,
        multimodal::ToolResultContent,
        runner::{
            OnToolPermission, ToolInvocationExecutor, ToolPermissionDecision, ToolPermissionPhase,
            tool_execution::ToolExecutionOutcome,
        },
        tool_registry::{AgentTool, ToolRegistry, ToolResultPersistence, Truncation},
    },
};

struct ImageTool;

#[async_trait]
impl AgentTool for ImageTool {
    fn name(&self) -> &str {
        "image_tool"
    }

    fn description(&self) -> &str {
        "Return a test image"
    }

    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn result_persistence(&self, _: &Value) -> ToolResultPersistence {
        ToolResultPersistence::Off
    }

    fn truncation(&self, _: &Value) -> Truncation {
        Truncation::Off
    }

    async fn execute(&self, _: Value) -> anyhow::Result<Value> {
        Ok(json!({"data": "A".repeat(1024)}))
    }

    async fn take_result_image(&self, result: &mut Value) -> anyhow::Result<Option<ToolImage>> {
        let base64 = result["data"].take().as_str().unwrap().to_owned();
        Ok(Some(ToolImage {
            media_type: "image/png".into(),
            width: 96,
            height: 64,
            base64,
        }))
    }
}

struct BlockResult;

#[async_trait]
impl HookHandler for BlockResult {
    fn name(&self) -> &str {
        "block-result"
    }

    fn events(&self) -> &[HookEvent] {
        &[HookEvent::ToolResultPersist]
    }

    async fn handle(
        &self,
        _: HookEvent,
        _: &HookPayload,
    ) -> chelix_common::error::Result<HookAction> {
        Ok(HookAction::Block("private".into()))
    }
}

async fn invoke(
    supports_tool_images: bool,
    hooks: Option<Arc<HookRegistry>>,
    permission: Option<OnToolPermission>,
) -> (ToolExecutionOutcome, ToolLifecycleUpdate) {
    let mut tools = ToolRegistry::new();
    tools.register(Box::new(ImageTool));
    let dir = tempfile::tempdir().unwrap();
    let store = ToolResultStore::new(dir.path().to_path_buf());
    let fixture = test_config_fixture().await;
    let events = Arc::new(Mutex::new(Vec::new()));
    let record = recording_tool_lifecycle(&events);
    let budget = evaluate_context_budget(
        &[],
        &[],
        TEST_CONTEXT_WINDOW,
        TEST_MAX_INPUT_TOKENS,
        TEST_MAX_OUTPUT_TOKENS,
    );
    let executor = ToolInvocationExecutor {
        tools: &tools,
        tool_result_store: &store,
        config_service: &fixture.service,
        agent_id: "main",
        tool_context: None,
        hook_registry: hooks.as_ref(),
        session_key: "t:1",
        channel: None,
        tool_choice: None,
        on_lifecycle: Some(&record),
        on_permission: permission.as_ref(),
        context_budget: &budget,
        supports_tool_images,
    };
    let call = ToolCall {
        id: "call_image".into(),
        name: ImageTool.name().into(),
        arguments: json!({}),
        argument_diagnostic: None,
    };
    let outcome = executor
        .execute_cancellable(&call, 1, &CancellationToken::new())
        .await
        .unwrap();
    let terminal = events.lock().unwrap().pop().unwrap().lifecycle.update;
    (outcome, terminal)
}

#[tokio::test]
async fn approved_image_reaches_the_outcome_and_completed_intact() {
    let (outcome, terminal) = invoke(true, None, None).await;
    let ToolResultContent::Image { image } = outcome.result else {
        panic!("expected image")
    };
    assert_eq!(image.base64, "A".repeat(1024));
    assert!(
        matches!(terminal, ToolLifecycleUpdate::Completed { success: true, image: Some(saved), .. } if saved == image)
    );
}

#[tokio::test]
async fn blocked_result_returns_the_hook_error() {
    let mut hooks = HookRegistry::new();
    hooks.register(Arc::new(BlockResult));
    let (outcome, terminal) = invoke(true, Some(Arc::new(hooks)), None).await;
    assert!(
        matches!(outcome.result, ToolResultContent::Text(text) if text.contains("blocked by hook: private"))
    );
    assert!(matches!(terminal, ToolLifecycleUpdate::Completed {
        image: None,
        ..
    }));
}

#[tokio::test]
async fn denied_image_returns_the_after_result_decision() {
    let permission: OnToolPermission = Arc::new(|request| {
        Box::pin(async move {
            Ok(match request.phase {
                ToolPermissionPhase::BeforeExecution => ToolPermissionDecision::Approve,
                ToolPermissionPhase::AfterResult => ToolPermissionDecision::Deny {
                    feedback: "private".into(),
                },
            })
        })
    });
    let (outcome, terminal) = invoke(true, None, Some(permission)).await;
    assert!(matches!(outcome.result, ToolResultContent::Text(text) if text.contains("private")));
    assert!(matches!(terminal, ToolLifecycleUpdate::Completed {
        success: false,
        image: None,
        ..
    }));
}

#[tokio::test]
async fn unsupported_image_returns_a_tool_error() {
    let (outcome, terminal) = invoke(false, None, None).await;
    assert!(!outcome.success);
    assert!(
        matches!(outcome.result, ToolResultContent::Text(text) if text.contains("does not support tool result images"))
    );
    assert!(matches!(terminal, ToolLifecycleUpdate::Completed {
        success: false,
        image: None,
        ..
    }));
}
