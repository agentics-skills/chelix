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
        multimodal::{RawToolResult, ToolResultBlock, ToolResultBlocks, ToolResultContent},
        runner::{
            OnToolPermission, ToolInvocationExecutor, ToolPermissionDecision, ToolPermissionPhase,
            tool_execution::ToolExecutionOutcome,
        },
        tool_context::ToolExecutionContext,
        tool_registry::{AgentTool, ToolRegistry},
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

    fn in_context_result_bytes(&self, _: &Value) -> Option<usize> {
        Some(128)
    }

    async fn execute(&self, _: Value) -> anyhow::Result<Value> {
        Ok(json!({"text": "caption ".repeat(32), "data": "A".repeat(1024)}))
    }

    async fn execute_for_runner(
        &self,
        params: Value,
        _: &ToolExecutionContext,
    ) -> anyhow::Result<RawToolResult> {
        self.execute(params).await.map(RawToolResult::WithImages)
    }

    async fn take_result_blocks(
        &self,
        result: &mut Value,
    ) -> anyhow::Result<Option<ToolResultBlocks>> {
        if result.is_string() {
            return Ok(None);
        }
        let base64 = result["data"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("invalid image data"))?
            .to_owned();
        let text = result["text"].as_str().unwrap().to_owned();
        *result = Value::String(text.clone());
        let blocks = vec![ToolResultBlock::Text { text }, ToolResultBlock::Image {
            image: ToolImage {
                media_type: "image/png".into(),
                width: 96,
                height: 64,
                base64,
            },
        }];
        Ok(Some(blocks.try_into().unwrap()))
    }
}

struct ResultHook(Option<Value>);

#[async_trait]
impl HookHandler for ResultHook {
    fn name(&self) -> &str {
        "result-hook"
    }

    fn events(&self) -> &[HookEvent] {
        &[HookEvent::ToolResultPersist]
    }

    async fn handle(
        &self,
        _: HookEvent,
        _: &HookPayload,
    ) -> chelix_common::error::Result<HookAction> {
        Ok(match &self.0 {
            Some(value) => HookAction::ModifyPayload(value.clone()),
            None => HookAction::Block("private".into()),
        })
    }
}

async fn invoke(
    supports_tool_images: bool,
    hooks: Option<Arc<HookRegistry>>,
    permission: Option<OnToolPermission>,
) -> (ToolExecutionOutcome, ToolLifecycleUpdate, bool) {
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
    (outcome, terminal, store.session_dir("t:1").exists())
}

#[tokio::test]
async fn approved_image_reaches_the_outcome_and_completed_intact() {
    let (outcome, terminal, persisted) = invoke(true, None, None).await;
    let ToolResultContent::Blocks { blocks } = outcome.result else {
        panic!("expected image blocks")
    };
    assert!(
        matches!(blocks.blocks(), [ToolResultBlock::Text { text }, ToolResultBlock::Image { image }] if text == &"caption ".repeat(32) && image.base64 == "A".repeat(1024))
    );
    assert!(
        matches!(terminal, ToolLifecycleUpdate::Completed { success: true, result: Some(text), image: Some(saved), .. } if saved == blocks && text == "caption ".repeat(32))
    );
    assert!(!persisted);
}

#[tokio::test]
async fn blocked_result_returns_the_hook_error() {
    let mut hooks = HookRegistry::new();
    hooks.register(Arc::new(ResultHook(None)));
    let (outcome, terminal, _) = invoke(true, Some(Arc::new(hooks)), None).await;
    assert!(
        matches!(outcome.result, ToolResultContent::Text(text) if text.contains("blocked by hook: private"))
    );
    assert!(matches!(terminal, ToolLifecycleUpdate::Completed {
        image: None,
        ..
    }));
}

#[tokio::test]
async fn replacement_text_uses_the_tools_regular_policy() {
    let mut hooks = HookRegistry::new();
    hooks.register(Arc::new(ResultHook(Some(json!("replacement")))));
    let (outcome, _, persisted) = invoke(true, Some(Arc::new(hooks)), None).await;
    assert_eq!(outcome.result, ToolResultContent::text("replacement"));
    assert!(persisted);
}

#[tokio::test]
async fn extraction_error_completes_the_failed_call() {
    let mut hooks = HookRegistry::new();
    hooks.register(Arc::new(ResultHook(Some(json!({"data":null})))));
    let (outcome, terminal, _) = invoke(true, Some(Arc::new(hooks)), None).await;
    assert!(!outcome.success);
    assert!(
        matches!(outcome.result, ToolResultContent::Text(text) if text.contains("invalid image data"))
    );
    assert!(
        matches!(terminal, ToolLifecycleUpdate::Completed { success:false, image:None, error:Some(reason), .. } if reason.contains("invalid image data"))
    );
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
    let (outcome, terminal, _) = invoke(true, None, Some(permission)).await;
    assert!(matches!(outcome.result, ToolResultContent::Text(text) if text.contains("private")));
    assert!(matches!(terminal, ToolLifecycleUpdate::Completed {
        success: false,
        image: None,
        ..
    }));
}

#[tokio::test]
async fn unsupported_image_returns_a_tool_error() {
    let (outcome, terminal, _) = invoke(false, None, None).await;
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
