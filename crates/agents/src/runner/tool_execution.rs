use std::{sync::Arc, time::Duration};

use {
    chelix_common::{
        ContextBudgetMetadata,
        hooks::{ChannelBinding, HookAction, HookPayload, HookRegistry},
        tool_lifecycle::{ToolLifecycleEvent, ToolLifecycleUpdate},
    },
    chelix_sessions::ToolResultStore,
    tokio::time::{Instant, MissedTickBehavior},
    tokio_util::sync::CancellationToken,
    tracing::{debug, info, warn},
};

use crate::{
    model::{ToolCall, ToolCallArgumentSource, ToolChoice},
    multimodal::{RawToolResult, ToolResultBlocks, ToolResultContent},
    tool_arg_validator::validate_tool_args,
    tool_context::ToolExecutionContext,
    tool_registry::{ToolRegistry, ToolResultPersistence, Truncation},
};

use super::{
    AGENT_RUN_CANCELLED_REASON, AgentRunError, OnToolLifecycle, OnToolPermission,
    RunnerToolLifecycleEvent, TOOL_PERMISSION_SKIP_ERROR, ToolPermissionDecision,
    ToolPermissionPhase, ToolPermissionRequest, deliver_tool_lifecycle, enrich_tool_arguments,
    log_tool_argument_diagnostic, public_tool_arguments, resolve_tool_lookup, sanitize_tool_name,
    tool_permission_deny_error,
    tool_result::{persist_and_truncate, sanitize_tool_result},
};

#[derive(Debug)]
pub(crate) struct ToolExecutionOutcome {
    pub success: bool,
    pub error: Option<String>,
    pub rejected: bool,
    pub result: ToolResultContent,
}

struct InvocationResult {
    raw: RawToolResult,
    has_raw_result: bool,
    success: bool,
    error: Option<String>,
}

impl InvocationResult {
    fn failed(error: String) -> Self {
        Self {
            raw: RawToolResult::Value(serde_json::json!({"error": error})),
            has_raw_result: false,
            success: false,
            error: Some(error),
        }
    }
}

pub(crate) struct ToolInvocationExecutor<'a> {
    pub tools: &'a ToolRegistry,
    pub tool_result_store: &'a ToolResultStore,
    pub config_service: &'a chelix_config_service::ConfigService,
    pub agent_id: &'a str,
    pub tool_context: Option<&'a serde_json::Value>,
    pub hook_registry: Option<&'a Arc<HookRegistry>>,
    pub session_key: &'a str,
    pub channel: Option<&'a ChannelBinding>,
    pub tool_choice: Option<&'a ToolChoice>,
    pub on_lifecycle: Option<&'a OnToolLifecycle>,
    pub on_permission: Option<&'a OnToolPermission>,
    pub context_budget: &'a ContextBudgetMetadata,
    pub supports_tool_images: bool,
}

impl ToolInvocationExecutor<'_> {
    pub async fn execute_cancellable(
        &self,
        tool_call: &ToolCall,
        first_sequence: u64,
        cancellation_token: &CancellationToken,
    ) -> Result<ToolExecutionOutcome, AgentRunError> {
        self.execute_inner(tool_call, first_sequence, Some(cancellation_token))
            .await
    }

    async fn execute_inner(
        &self,
        tool_call: &ToolCall,
        first_sequence: u64,
        cancellation_token: Option<&CancellationToken>,
    ) -> Result<ToolExecutionOutcome, AgentRunError> {
        let sanitized = sanitize_tool_name(&tool_call.name);
        if *sanitized != tool_call.name {
            debug!(
                original = %tool_call.name,
                sanitized = %sanitized,
                "sanitized mangled tool name"
            );
        }
        let (tool, resolved_name) = resolve_tool_lookup(self.tools, sanitized.as_ref());
        let execution_name = resolved_name.into_owned();
        let raw_arguments = tool_call.arguments.clone();
        let public_arguments = public_tool_arguments(&raw_arguments);
        let mut execution_arguments = raw_arguments.clone();
        enrich_tool_arguments(&mut execution_arguments, self.tool_context, &tool_call.id);
        log_tool_argument_diagnostic(&execution_name, tool_call.argument_diagnostic.as_ref());
        let malformed_arguments = tool_call
            .argument_diagnostic
            .as_ref()
            .filter(|diagnostic| diagnostic.source == ToolCallArgumentSource::MalformedString);
        let validation_error = if matches!(self.tool_choice, Some(ToolChoice::None)) {
            Some(format!(
                "tool `{execution_name}` cannot be called: tool use is disabled for this turn"
            ))
        } else if let Some(diagnostic) = malformed_arguments {
            // The provider's argument text is not a JSON object. The call is
            // refused with the exact parser error instead of executing a
            // guessed substitute, mirroring the strict decode boundary.
            warn!(
                tool = %execution_name,
                summary = %diagnostic.short_summary(),
                "tool call rejected: arguments are not valid JSON"
            );
            Some(format!(
                "Tool call rejected before execution by `{execution_name}`: failed to parse \
                 function arguments: {}. {}",
                diagnostic.parse_error.as_deref().unwrap_or("invalid JSON"),
                diagnostic.llm_detail()
            ))
        } else if let Some(ref tool) = tool {
            let schema = tool.parameters_schema();
            match validate_tool_args(&schema, &tool_call.arguments) {
                Ok(()) => tool.validate(&tool_call.arguments).err().map(|error| {
                    warn!(
                        tool = %execution_name,
                        error = %error,
                        "tool call rejected by implementation validation"
                    );
                    format!("Tool call rejected before execution by `{execution_name}`: {error}")
                }),
                Err(error) => {
                    warn!(
                        tool = %execution_name,
                        summary = %error.short_summary_with_argument_diagnostic(
                            tool_call.argument_diagnostic.as_ref(),
                        ),
                        "tool call rejected by pre-dispatch schema validation"
                    );
                    Some(error.to_llm_error_message_with_argument_diagnostic(
                        &execution_name,
                        tool_call.argument_diagnostic.as_ref(),
                    ))
                },
            }
        } else {
            Some(format!("unknown tool: {execution_name}"))
        };

        let mut sequence = first_sequence;
        if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
            self.emit(
                tool_call,
                &mut sequence,
                ToolLifecycleUpdate::Cancelled {
                    arguments: Some(public_arguments),
                    reason: AGENT_RUN_CANCELLED_REASON.to_owned(),
                },
                None,
            )
            .await?;
            return Err(AgentRunError::Cancelled);
        }

        self.emit(
            tool_call,
            &mut sequence,
            ToolLifecycleUpdate::WaitingForExecution {
                arguments: public_arguments.clone(),
            },
            None,
        )
        .await?;

        if let Some(outcome) = self
            .finish_permission(
                tool_call,
                tool.as_ref(),
                public_arguments.clone(),
                &execution_arguments,
                ToolPermissionPhase::BeforeExecution,
                cancellation_token,
                &mut sequence,
                true,
            )
            .await?
        {
            return Ok(outcome);
        }

        if let Some(error) = validation_error {
            let (result, _) = self
                .prepare_agent_result(
                    tool_call,
                    tool.as_ref(),
                    &execution_arguments,
                    &mut InvocationResult::failed(error.clone()),
                )
                .await?;
            self.emit(
                tool_call,
                &mut sequence,
                ToolLifecycleUpdate::Rejected {
                    arguments: public_arguments,
                    reason: error.clone(),
                    result: result.clone(),
                },
                None,
            )
            .await?;
            return Ok(ToolExecutionOutcome {
                success: false,
                error: Some(error),
                rejected: true,
                result: ToolResultContent::Text(result),
            });
        }

        let execution = self.run_before_hook_and_execute(
            tool_call,
            &execution_name,
            tool.as_ref(),
            raw_arguments,
            execution_arguments,
            &mut sequence,
        );
        let raw_execution = match cancellation_token {
            Some(cancellation_token) => {
                match cancellation_token.run_until_cancelled(execution).await {
                    Some(result) => result?,
                    None => {
                        self.emit_cancelled(tool_call, &mut sequence, Some(public_arguments))
                            .await?;
                        return Err(AgentRunError::Cancelled);
                    },
                }
            },
            None => execution.await?,
        };
        let (mut invocation, effective_public_arguments, effective_arguments) = raw_execution;
        let public_arguments = public_tool_arguments(&effective_public_arguments);
        let (result, blocks) = self
            .prepare_agent_result(
                tool_call,
                tool.as_ref(),
                &effective_arguments,
                &mut invocation,
            )
            .await?;
        let InvocationResult {
            raw,
            has_raw_result,
            success,
            error,
        } = invocation;

        self.emit(
            tool_call,
            &mut sequence,
            ToolLifecycleUpdate::ResultReady {
                arguments: public_arguments.clone(),
                success,
                result: Some(result.clone()),
                error: error.clone(),
            },
            None,
        )
        .await?;

        if let Some(outcome) = self
            .finish_permission(
                tool_call,
                tool.as_ref(),
                public_arguments.clone(),
                &effective_arguments,
                ToolPermissionPhase::AfterResult,
                cancellation_token,
                &mut sequence,
                false,
            )
            .await?
        {
            return Ok(outcome);
        }

        self.emit(
            tool_call,
            &mut sequence,
            ToolLifecycleUpdate::Completed {
                arguments: public_arguments,
                success,
                result: Some(result.clone()),
                image: blocks.clone(),
                error: error.clone(),
            },
            has_raw_result.then(|| raw.into_value()),
        )
        .await?;

        Ok(ToolExecutionOutcome {
            success,
            error,
            rejected: false,
            result: match blocks {
                Some(blocks) => ToolResultContent::Blocks { blocks },
                None => ToolResultContent::Text(result),
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_permission(
        &self,
        tool_call: &ToolCall,
        tool: Option<&Arc<dyn crate::tool_registry::AgentTool>>,
        public_arguments: serde_json::Value,
        execution_arguments: &serde_json::Value,
        phase: ToolPermissionPhase,
        cancellation_token: Option<&CancellationToken>,
        sequence: &mut u64,
        emit_result_ready: bool,
    ) -> Result<Option<ToolExecutionOutcome>, AgentRunError> {
        match self
            .await_permission(tool_call, phase, cancellation_token)
            .await
        {
            Ok(ToolPermissionDecision::Approve) => Ok(None),
            Ok(ToolPermissionDecision::Skip) => self
                .complete_as_error(
                    tool_call,
                    tool,
                    public_arguments,
                    execution_arguments,
                    TOOL_PERMISSION_SKIP_ERROR.to_owned(),
                    sequence,
                    emit_result_ready,
                )
                .await
                .map(Some),
            Ok(ToolPermissionDecision::Deny { feedback }) => self
                .complete_as_error(
                    tool_call,
                    tool,
                    public_arguments,
                    execution_arguments,
                    tool_permission_deny_error(&feedback),
                    sequence,
                    emit_result_ready,
                )
                .await
                .map(Some),
            Err(AgentRunError::Cancelled) => {
                self.emit_cancelled(tool_call, sequence, Some(public_arguments))
                    .await?;
                Err(AgentRunError::Cancelled)
            },
            Err(error) => Err(error),
        }
    }

    async fn await_permission(
        &self,
        tool_call: &ToolCall,
        phase: ToolPermissionPhase,
        cancellation_token: Option<&CancellationToken>,
    ) -> Result<ToolPermissionDecision, AgentRunError> {
        let Some(callback) = self.on_permission else {
            return Ok(ToolPermissionDecision::Approve);
        };
        let request = ToolPermissionRequest {
            session_key: self.session_key.to_owned(),
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            phase,
        };
        let wait = callback(request);
        match cancellation_token {
            Some(token) => match token.run_until_cancelled(wait).await {
                Some(result) => result,
                None => Err(AgentRunError::Cancelled),
            },
            None => wait.await,
        }
    }

    async fn emit_cancelled(
        &self,
        tool_call: &ToolCall,
        sequence: &mut u64,
        arguments: Option<serde_json::Value>,
    ) -> Result<(), AgentRunError> {
        self.emit(
            tool_call,
            sequence,
            ToolLifecycleUpdate::Cancelled {
                arguments,
                reason: AGENT_RUN_CANCELLED_REASON.to_owned(),
            },
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_as_error(
        &self,
        tool_call: &ToolCall,
        tool: Option<&Arc<dyn crate::tool_registry::AgentTool>>,
        public_arguments: serde_json::Value,
        execution_arguments: &serde_json::Value,
        error: String,
        sequence: &mut u64,
        emit_result_ready: bool,
    ) -> Result<ToolExecutionOutcome, AgentRunError> {
        let (result, _) = self
            .prepare_agent_result(
                tool_call,
                tool,
                execution_arguments,
                &mut InvocationResult::failed(error.clone()),
            )
            .await?;
        if emit_result_ready {
            self.emit(
                tool_call,
                sequence,
                ToolLifecycleUpdate::ResultReady {
                    arguments: public_arguments.clone(),
                    success: false,
                    result: Some(result.clone()),
                    error: Some(error.clone()),
                },
                None,
            )
            .await?;
        }
        self.emit(
            tool_call,
            sequence,
            ToolLifecycleUpdate::Completed {
                arguments: public_arguments,
                success: false,
                result: Some(result.clone()),
                image: None,
                error: Some(error.clone()),
            },
            None,
        )
        .await?;
        Ok(ToolExecutionOutcome {
            success: false,
            error: Some(error),
            rejected: false,
            result: ToolResultContent::Text(result),
        })
    }

    async fn run_before_hook_and_execute(
        &self,
        tool_call: &ToolCall,
        execution_name: &str,
        tool: Option<&Arc<dyn crate::tool_registry::AgentTool>>,
        mut public_arguments: serde_json::Value,
        mut arguments: serde_json::Value,
        sequence: &mut u64,
    ) -> Result<(InvocationResult, serde_json::Value, serde_json::Value), AgentRunError> {
        if let Some(hooks) = self.hook_registry {
            let payload = HookPayload::BeforeToolCall {
                session_key: self.session_key.to_owned(),
                tool_name: execution_name.to_owned(),
                arguments: arguments.clone(),
                channel: self.channel.cloned(),
            };
            match hooks.dispatch(&payload).await {
                Ok(HookAction::Block(reason)) => {
                    warn!(tool = %execution_name, reason = %reason, "tool call blocked by hook");
                    let error = format!("blocked by hook: {reason}");
                    return Ok((InvocationResult::failed(error), public_arguments, arguments));
                },
                Ok(HookAction::ModifyPayload(value)) => {
                    public_arguments = public_arguments_after_hook(&value, self.tool_context);
                    arguments = public_arguments.clone();
                    enrich_tool_arguments(&mut arguments, self.tool_context, &tool_call.id);
                    if let Some(tool) = tool {
                        let schema = tool.parameters_schema();
                        if let Err(validation_error) =
                            validate_tool_args(&schema, &public_arguments)
                        {
                            let error = validation_error.to_llm_error_message(execution_name);
                            warn!(
                                tool = %execution_name,
                                summary = %validation_error.short_summary(),
                                "tool call rejected after BeforeToolCall hook modified arguments"
                            );
                            return Ok((
                                InvocationResult::failed(error),
                                public_arguments,
                                arguments,
                            ));
                        }
                        if let Err(validation_error) = tool.validate(&public_arguments) {
                            let error = format!(
                                "Tool call rejected before execution by `{execution_name}`: {validation_error}"
                            );
                            warn!(
                                tool = %execution_name,
                                error = %validation_error,
                                "tool call rejected after BeforeToolCall hook modified arguments"
                            );
                            return Ok((
                                InvocationResult::failed(error),
                                public_arguments,
                                arguments,
                            ));
                        }
                    }
                },
                Ok(HookAction::Continue) => {},
                Err(error) => {
                    warn!(tool = %execution_name, error = %error, "BeforeToolCall hook dispatch failed");
                },
            }
        }

        let Some(tool) = tool else {
            let error = format!("unknown tool: {execution_name}");
            return Ok((InvocationResult::failed(error), public_arguments, arguments));
        };

        let lifecycle_arguments = public_tool_arguments(&public_arguments);
        self.emit(
            tool_call,
            sequence,
            ToolLifecycleUpdate::Executing {
                arguments: lifecycle_arguments.clone(),
                started_at_ms: lifecycle_now_ms()?,
            },
            None,
        )
        .await?;
        info!(tool = %execution_name, id = %tool_call.id, args = %arguments, "executing tool");

        self.emit(
            tool_call,
            sequence,
            ToolLifecycleUpdate::ExecutionProgress {
                arguments: lifecycle_arguments.clone(),
                elapsed_ms: 0,
                message: "wait for result [0] sec.".to_owned(),
            },
            None,
        )
        .await?;

        let execution_context =
            ToolExecutionContext::from_runner(self.tool_context, arguments.clone());
        let execution = tool.execute_for_runner(public_arguments.clone(), &execution_context);
        tokio::pin!(execution);
        let mut interval = tokio::time::interval_at(
            Instant::now() + Duration::from_secs(1),
            Duration::from_secs(1),
        );
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut elapsed_seconds = 0_u64;

        let execution_result = loop {
            tokio::select! {
                result = &mut execution => break result,
                _ = interval.tick() => {
                    elapsed_seconds = elapsed_seconds.saturating_add(1);
                    self.emit(
                        tool_call,
                        sequence,
                        ToolLifecycleUpdate::ExecutionProgress {
                            arguments: lifecycle_arguments.clone(),
                            elapsed_ms: elapsed_seconds.saturating_mul(1_000),
                            message: progress_message(elapsed_seconds, execution_context.retry_count()),
                        },
                        None,
                    )
                    .await?;
                },
            }
        };

        match execution_result {
            Ok(raw) => {
                let value = raw.value();
                let success = value.get("error").is_none()
                    && value.get("success").and_then(serde_json::Value::as_bool) != Some(false);
                let error = value
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                self.dispatch_after_tool_call(execution_name, success, Some(value.clone()))
                    .await;
                Ok((
                    InvocationResult {
                        raw,
                        has_raw_result: true,
                        success,
                        error,
                    },
                    public_arguments,
                    arguments,
                ))
            },
            Err(error) => {
                self.dispatch_after_tool_call(execution_name, false, None)
                    .await;
                Ok((
                    InvocationResult::failed(error.to_string()),
                    public_arguments,
                    arguments,
                ))
            },
        }
    }

    async fn dispatch_after_tool_call(
        &self,
        tool_name: &str,
        success: bool,
        result: Option<serde_json::Value>,
    ) {
        let Some(hooks) = self.hook_registry else {
            return;
        };
        let payload = HookPayload::AfterToolCall {
            session_key: self.session_key.to_owned(),
            tool_name: tool_name.to_owned(),
            success,
            result,
            channel: self.channel.cloned(),
        };
        if let Err(error) = hooks.dispatch(&payload).await {
            warn!(tool = %tool_name, error = %error, "AfterToolCall hook dispatch failed");
        }
    }

    async fn prepare_blocks(
        &self,
        tool: &dyn crate::tool_registry::AgentTool,
        result: &mut serde_json::Value,
    ) -> anyhow::Result<Option<ToolResultBlocks>> {
        if let Some(error) = result.get("error") {
            match error.as_str() {
                Some(reason) => anyhow::bail!("{reason}"),
                None => anyhow::bail!("tool image result rejected by hook: {error}"),
            }
        }
        anyhow::ensure!(
            result.get("success").and_then(serde_json::Value::as_bool) != Some(false),
            "tool image result rejected by hook"
        );
        let Some(mut blocks) = tool.take_result_blocks(result).await? else {
            return Ok(None);
        };
        anyhow::ensure!(
            self.supports_tool_images,
            "the selected model or API does not support tool result images"
        );
        blocks.map_text(sanitize_tool_result);
        Ok(Some(blocks))
    }

    async fn prepare_agent_result(
        &self,
        tool_call: &ToolCall,
        tool: Option<&Arc<dyn crate::tool_registry::AgentTool>>,
        arguments: &serde_json::Value,
        invocation: &mut InvocationResult,
    ) -> Result<(String, Option<ToolResultBlocks>), AgentRunError> {
        let raw_result = invocation.raw.value();
        let has_raw_result = invocation.has_raw_result;
        let mut agent_result = if has_raw_result {
            match tool {
                Some(tool) => tool.agent_result(arguments, raw_result).await?,
                None => raw_result.clone(),
            }
        } else {
            raw_result.clone()
        };
        let truncation = tool
            .map(|tool| tool.truncation(arguments))
            .unwrap_or_default();
        let mut preserve_prefix = match truncation {
            Truncation::End if has_raw_result => tool
                .map(|tool| tool.in_context_preserved_prefix(arguments, raw_result))
                .unwrap_or(0),
            Truncation::End | Truncation::Standard | Truncation::Off => 0,
        };

        if let Some(hooks) = self.hook_registry {
            let payload = HookPayload::ToolResultPersist {
                session_key: self.session_key.to_owned(),
                tool_name: sanitize_tool_name(&tool_call.name).into_owned(),
                result: agent_result.clone(),
                channel: self.channel.cloned(),
            };
            match hooks.dispatch(&payload).await {
                Ok(HookAction::ModifyPayload(value)) => {
                    debug!(tool = %tool_call.name, "ToolResultPersist replaced tool result");
                    agent_result = value;
                    preserve_prefix = 0;
                },
                Ok(HookAction::Block(reason)) => {
                    warn!(tool = %tool_call.name, reason = %reason, "ToolResultPersist blocked result — substituting error marker");
                    agent_result = serde_json::json!({
                        "error": format!("blocked by hook: {reason}")
                    });
                    preserve_prefix = 0;
                },
                Ok(HookAction::Continue) => {},
                Err(error) => {
                    warn!(tool = %tool_call.name, error = %error, "ToolResultPersist hook dispatch failed");
                },
            }
        }

        let blocks = if invocation.success
            && matches!(invocation.raw, RawToolResult::WithImages(_))
            && let Some(tool) = tool
        {
            match self.prepare_blocks(tool.as_ref(), &mut agent_result).await {
                Ok(blocks) => blocks,
                Err(error) => {
                    let reason = format!("{}: {error}", tool_call.name);
                    warn!(tool = %tool_call.name, error = %reason, "tool image rejected");
                    let text = serde_json::to_string_pretty(&serde_json::json!({"error": reason}))
                        .map_err(anyhow::Error::from)?;
                    invocation.success = false;
                    invocation.error = Some(reason);
                    return Ok((text, None));
                },
            }
        } else {
            None
        };
        let (truncation, persistence) = if blocks.is_some() {
            (Truncation::Off, ToolResultPersistence::Off)
        } else {
            (
                truncation,
                tool.map(|tool| tool.result_persistence(arguments))
                    .unwrap_or_default(),
            )
        };
        let id = self.agent_id.to_owned();
        let max_tool_result_bytes = self
            .config_service
            .read(move |config| {
                config
                    .agent_runtime_limits(&id)
                    .map(|limits| limits.max_tool_result_bytes)
            })
            .await
            .map_err(anyhow::Error::from)??;
        let max_bytes = tool
            .and_then(|tool| tool.in_context_result_bytes(arguments))
            .unwrap_or(max_tool_result_bytes);
        persist_and_truncate(
            self.tool_result_store,
            self.session_key,
            &tool_call.id,
            &agent_result,
            max_bytes,
            truncation,
            persistence,
            preserve_prefix,
        )
        .await
        .map(|text| (text, blocks))
        .map_err(Into::into)
    }

    async fn emit(
        &self,
        tool_call: &ToolCall,
        sequence: &mut u64,
        update: ToolLifecycleUpdate,
        raw_result: Option<serde_json::Value>,
    ) -> Result<(), AgentRunError> {
        let context_budget = update
            .stage()
            .is_terminal()
            .then(|| self.context_budget.clone());
        let lifecycle = ToolLifecycleEvent {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            sequence: *sequence,
            emitted_at_ms: lifecycle_now_ms()?,
            run_id: None,
            context_budget,
            update,
        };
        *sequence = sequence.saturating_add(1);
        let mut runner_event = RunnerToolLifecycleEvent::new(lifecycle);
        runner_event.raw_result = raw_result;
        runner_event.context_budget = Some(self.context_budget.clone());
        deliver_tool_lifecycle(self.tools, self.on_lifecycle, runner_event).await
    }
}

fn progress_message(elapsed_seconds: u64, retry_count: u64) -> String {
    let message = format!("wait for result [{elapsed_seconds}] sec.");
    if retry_count == 0 {
        message
    } else {
        format!("{message} Provider request retries: {retry_count}.")
    }
}

fn public_arguments_after_hook(
    arguments: &serde_json::Value,
    trusted_context: Option<&serde_json::Value>,
) -> serde_json::Value {
    let Some(arguments) = arguments.as_object() else {
        return arguments.clone();
    };
    let mut public_arguments = arguments.clone();
    if let Some(context) = trusted_context.and_then(serde_json::Value::as_object) {
        for key in context.keys() {
            public_arguments.remove(key);
        }
    }
    public_arguments.remove("_tool_call_id");
    serde_json::Value::Object(public_arguments)
}

pub(crate) fn lifecycle_now_ms() -> Result<u64, AgentRunError> {
    let milliseconds = time::OffsetDateTime::now_utc().unix_timestamp_nanos()
        / time::Duration::milliseconds(1).whole_nanoseconds();
    u64::try_from(milliseconds).map_err(|error| {
        AgentRunError::Other(anyhow::anyhow!(
            "current UTC timestamp is outside the supported lifecycle range: {error}"
        ))
    })
}

#[cfg(test)]
mod search_retry_progress_tests {
    use super::progress_message;

    #[test]
    fn progress_reports_retries_without_changing_other_tool_messages() {
        assert_eq!(progress_message(1, 0), "wait for result [1] sec.");
        assert_eq!(
            progress_message(5, 1),
            "wait for result [5] sec. Provider request retries: 1."
        );
    }
}
