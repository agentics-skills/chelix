//! Streaming variant of the agent loop.

use std::sync::Arc;

use {
    anyhow::Result,
    tracing::{debug, info, trace, warn},
};

#[cfg(feature = "metrics")]
use chelix_metrics::{counter, histogram, labels, llm as llm_metrics};

use {futures::StreamExt, tokio_util::sync::CancellationToken};

use chelix_common::{
    ContextBudgetMetadata, ProviderSegmentMaterializer, ProviderSegmentOutcome,
    hooks::{HookAction, HookPayload, HookRegistry},
    tool_lifecycle::{ToolLifecycleEvent, ToolLifecycleUpdate},
};

use chelix_config::ToolMode;

use crate::{
    model::{
        ChatMessage, CompletionOptions, LlmProvider, StreamEvent, ToolCall, ToolChoice, Usage,
        UserContent, decode_tool_call_arguments_from_str, push_capped_provider_raw_event,
    },
    multimodal::{ToolResultBlock, ToolResultContent},
    response_sanitizer::{clean_response, recover_tool_calls_from_content},
    tool_loop_detector::ToolCallFingerprint,
    tool_parsing::{looks_like_failed_tool_call, parse_tool_calls_from_text},
    tool_registry::ToolRegistry,
};

use super::{
    AGENT_RUN_CANCELLED_REASON, AUTO_CONTINUE_NUDGE, AgentLoopLimits, AgentRunError,
    AgentRunResult, AssistantIterationOutput, FinalTextSource, MALFORMED_TOOL_RETRY_PROMPT,
    OnEvent, OnToolLifecycle, OnToolPermission, RunnerEvent, RunnerToolCall,
    RunnerToolLifecycleEvent, ToolCallBudget, ToolInvocationExecutor, UsageAccumulator,
    apply_before_llm_call_modify_payload, apply_loop_detector_intervention,
    channel_binding_from_internal_params, deliver_tool_lifecycle, dispatch_after_llm_call_hook,
    dispatch_before_agent_start_hook, empty_tool_name_retry_prompt, fallback_final_text_source,
    find_empty_tool_name_call, finish_agent_run, has_named_tool_call, is_substantive_answer_text,
    lifecycle_now_ms, record_answer_text,
    retry::{
        EMPTY_PROVIDER_RESPONSE_ERROR, RATE_LIMIT_MAX_RETRIES, SERVER_MAX_RETRIES,
        UNKNOWN_MAX_RETRIES, next_retry_delay_ms,
    },
    streaming_tool_call_message_content,
};

use chelix_sessions::ToolResultStore;

use crate::tool_loop_detector::ToolLoopDetector;

async fn emit_stream_tool_lifecycle(
    tools: &ToolRegistry,
    callback: Option<&OnToolLifecycle>,
    tool_call_id: &str,
    tool_name: &str,
    sequence: &mut u64,
    update: ToolLifecycleUpdate,
    iteration_tool_calls: Option<Arc<[RunnerToolCall]>>,
    iteration_usage: Option<Usage>,
    context_budget: Option<ContextBudgetMetadata>,
) -> Result<(), AgentRunError> {
    let lifecycle = ToolLifecycleEvent {
        tool_call_id: tool_call_id.to_owned(),
        tool_name: tool_name.to_owned(),
        sequence: *sequence,
        emitted_at_ms: lifecycle_now_ms()?,
        run_id: None,
        context_budget: update
            .stage()
            .is_terminal()
            .then(|| context_budget.clone())
            .flatten(),
        update,
    };
    *sequence = sequence.saturating_add(1);
    let mut event = RunnerToolLifecycleEvent::new(lifecycle);
    event.iteration_tool_calls = iteration_tool_calls;
    event.iteration_usage = iteration_usage;
    event.context_budget = context_budget;
    deliver_tool_lifecycle(tools, callback, event).await
}

async fn cancel_stream_tool_lifecycles(
    tools: &ToolRegistry,
    callback: Option<&OnToolLifecycle>,
    tool_calls: &[ToolCall],
    sequences: &mut std::collections::HashMap<String, u64>,
    reason: &str,
    context_budget: &ContextBudgetMetadata,
) -> Result<(), AgentRunError> {
    for tool_call in tool_calls {
        let Some(sequence) = sequences.get_mut(&tool_call.id) else {
            continue;
        };
        emit_stream_tool_lifecycle(
            tools,
            callback,
            &tool_call.id,
            &tool_call.name,
            sequence,
            ToolLifecycleUpdate::Cancelled {
                arguments: None,
                reason: reason.to_owned(),
            },
            None,
            None,
            Some(context_budget.clone()),
        )
        .await?;
    }
    Ok(())
}

/// Close an active provider segment with the supplied terminal outcome.
///
/// A segment the provider never opened has nothing to close, and an already
/// closed segment was closed by its own terminal event; both are left as they
/// are. Any other rejection is a real ordering defect and is propagated.
fn close_active_segment(
    materializer: &mut ProviderSegmentMaterializer,
    on_event: Option<&OnEvent>,
    outcome: ProviderSegmentOutcome,
) -> Result<(), AgentRunError> {
    let Some(segment_id) = materializer.segment.segment_id.clone() else {
        return Ok(());
    };
    if materializer.segment.outcome != ProviderSegmentOutcome::Active {
        return Ok(());
    }
    materializer.close(outcome).map_err(|error| {
        AgentRunError::Other(anyhow::anyhow!(
            "provider segment close rejected with outcome {outcome:?}: {error}"
        ))
    })?;
    if let Some(cb) = on_event {
        cb(RunnerEvent::SegmentClose {
            segment_id,
            outcome,
            usage: None,
        });
    }
    Ok(())
}

/// Assistant message carrying what a failed attempt already produced.
///
/// The next attempt is a new provider request built from the conversation, so
/// the partial output has to enter it as a message. Returns `None` when the
/// attempt produced nothing, in which case there is nothing to carry over.
fn failed_attempt_message(materializer: &ProviderSegmentMaterializer) -> Option<ChatMessage> {
    if materializer.segment.items.is_empty() {
        return None;
    }
    Some(ChatMessage::Assistant {
        content: materializer.segment.message_text(),
        tool_calls: Vec::new(),
        reasoning: materializer.segment.reasoning_content(),
        provider_items: materializer.segment.items.clone(),
        segment_id: materializer.segment.segment_id.clone(),
    })
}

/// Streaming agent loop with explicit runtime limits.
///
/// Tool calls are accumulated from the stream and executed after the stream
/// completes, then the loop continues with the next iteration.
pub async fn run_agent_loop_streaming_with_limits(
    provider: Arc<dyn LlmProvider>,
    tools: &ToolRegistry,
    tools_config: &chelix_config::schema::ToolsConfig,
    config_service: &chelix_config_service::ConfigService,
    agent_id: &str,
    system_prompt: &str,
    user_content: &UserContent,
    on_event: Option<&OnEvent>,
    on_tool_lifecycle: Option<&OnToolLifecycle>,
    on_tool_permission: Option<&OnToolPermission>,
    history: Option<Vec<ChatMessage>>,
    tool_context: Option<serde_json::Value>,
    tool_choice: Option<ToolChoice>,
    hook_registry: Option<Arc<HookRegistry>>,
    sender_name: Option<String>,
    steer_inbox: Option<super::SteerInbox>,
    cancellation_token: &CancellationToken,
    limits: AgentLoopLimits,
) -> Result<AgentRunResult, AgentRunError> {
    let tool_mode = provider.tool_mode();
    let native_tools = matches!(tool_mode, ToolMode::Native);
    let text_tools = matches!(tool_mode, ToolMode::Text);
    let max_auto_continues = tools_config.agent_max_auto_continues;
    let auto_continue_min_tool_calls = tools_config.agent_auto_continue_min_tool_calls;

    let is_multimodal = matches!(user_content, UserContent::Multimodal(_));
    info!(
        provider = provider.name(),
        model = provider.id(),
        ?tool_mode,
        native_tools,
        tools_count = tools.list_names().len(),
        is_multimodal,
        "starting streaming agent loop"
    );
    let context_window = provider.context_window().ok_or_else(|| {
        anyhow::anyhow!(
            "model '{}' has no resolved context metadata; use a registry provider",
            provider.id()
        )
    })?;
    let max_input_tokens = provider.max_input_tokens().ok_or_else(|| {
        anyhow::anyhow!(
            "model '{}' has no resolved max_input_tokens metadata; use a registry provider",
            provider.id()
        )
    })?;
    let max_output_tokens = provider.max_output_tokens().ok_or_else(|| {
        anyhow::anyhow!(
            "model '{}' has no resolved max_output_tokens metadata; use a registry provider",
            provider.id()
        )
    })?;

    let mut messages: Vec<ChatMessage> = vec![ChatMessage::system(system_prompt)];
    let history_len = history.as_ref().map_or(0, Vec::len);

    // Insert conversation history before the current user message.
    if let Some(hist) = history {
        messages.extend(hist);
    }

    if !limits.resume_from_history {
        messages.push(ChatMessage::User {
            content: user_content.clone(),
            name: sender_name,
        });
    }
    let mut compaction_continuation_start = if limits.resume_from_history {
        if history_len > 1 {
            2
        } else {
            messages.len()
        }
    } else {
        1 + history_len
    };
    let mut continuation_tool_rounds = messages[compaction_continuation_start..]
        .iter()
        .filter(|message| {
            matches!(message, ChatMessage::Assistant { tool_calls, .. } if !tool_calls.is_empty())
        })
        .count();
    // Extract session key once for hook payloads.
    let session_key_for_hooks = tool_context
        .as_ref()
        .and_then(|ctx| ctx.get("_session_key"))
        .and_then(|v| v.as_str())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AgentRunError::Other(anyhow::anyhow!("missing session id")))?
        .to_string();
    let channel_for_hooks =
        channel_binding_from_internal_params(&session_key_for_hooks, tool_context.as_ref());

    // Every agent-facing tool result is persisted before it enters LLM context.
    let tool_result_store = ToolResultStore::new(chelix_config::data_dir().join("sessions"));

    match cancellation_token
        .run_until_cancelled(dispatch_before_agent_start_hook(
            hook_registry.as_ref(),
            &session_key_for_hooks,
            provider.id(),
        ))
        .await
    {
        Some(result) => result?,
        None => return Err(AgentRunError::Cancelled),
    };

    let mut iterations = 0;
    let mut provider_calls_started = 0usize;
    let mut tool_call_budget = ToolCallBudget::new(limits.max_tools_threshold);
    let mut usage_accumulator = UsageAccumulator::default();
    let mut server_retries_remaining: u8 = SERVER_MAX_RETRIES;
    let mut rate_limit_retries_remaining: u8 = RATE_LIMIT_MAX_RETRIES;
    let mut rate_limit_backoff_ms: Option<u64> = None;
    let mut unknown_retries_remaining: u8 = UNKNOWN_MAX_RETRIES;
    let mut raw_llm_responses: Vec<serde_json::Value> = Vec::new();
    // Track answer text from iterations that also contained tool calls.
    // When the final iteration is empty (e.g. model stop after a tool call),
    // this is used as the final response text instead of returning silent.
    let mut last_answer_text = String::new();
    let mut last_answer_tool_call_id: Option<String> = None;
    let mut malformed_retry_count: u8 = 0;
    let mut empty_tool_name_retry_count: u8 = 0;
    let mut auto_continue_count: usize = 0;
    let mut loop_detector = ToolLoopDetector::new(
        tools_config.agent_loop_detector_window,
        tools_config.agent_loop_detector_strip_tools_on_second_fire,
    );
    let mut strip_tools_next_iter = false;

    loop {
        if cancellation_token.is_cancelled() {
            return Err(AgentRunError::Cancelled);
        }
        iterations += 1;

        // Re-compute schemas each iteration so schemas revealed via get_tool appear immediately.
        // When the loop detector has escalated to stage 2, do not send tools
        // for this single turn so the model is forced to respond in text
        // (issue #658).
        let schemas_for_api = if native_tools && !strip_tools_next_iter {
            let defaults =
                crate::tool_registry::ToolSchemaDefaults::read(config_service, agent_id).await?;
            let schemas = tools.list_schemas(&defaults);
            match tool_choice.as_ref() {
                Some(ToolChoice::None) => vec![],
                Some(ToolChoice::Any) if schemas.is_empty() => {
                    return Err(AgentRunError::Other(anyhow::anyhow!(
                        "tool_choice any requires at least one active tool"
                    )));
                },
                Some(ToolChoice::Tool { name }) => {
                    if !schemas.iter().any(|schema| {
                        schema.get("name").and_then(serde_json::Value::as_str) == Some(name)
                    }) {
                        return Err(AgentRunError::Other(anyhow::anyhow!(
                            "forced tool_choice references unavailable tool: {name}"
                        )));
                    }
                    schemas
                },
                _ => schemas,
            }
        } else {
            vec![]
        };
        if strip_tools_next_iter {
            strip_tools_next_iter = false;
            loop_detector.clear_strip_tools();
        }

        if let Some(cb) = on_event {
            cb(RunnerEvent::Iteration(iterations));
        }

        info!(
            iteration = iterations,
            messages_count = messages.len(),
            "calling LLM (streaming)"
        );
        trace!(iteration = iterations, messages = ?messages, "LLM request messages");

        // Dispatch BeforeLLMCall hook — may block the LLM call.
        if let Some(ref hooks) = hook_registry {
            let msgs_json: Vec<serde_json::Value> =
                messages.iter().map(|m| m.to_openai_value()).collect();
            let payload = HookPayload::BeforeLLMCall {
                session_key: session_key_for_hooks.clone(),
                provider: provider.name().to_string(),
                model: provider.id().to_string(),
                messages: serde_json::Value::Array(msgs_json),
                tool_count: schemas_for_api.len(),
                iteration: iterations,
            };
            let hook_action = cancellation_token
                .run_until_cancelled(hooks.dispatch(&payload))
                .await
                .ok_or(AgentRunError::Cancelled)?;
            match hook_action {
                Ok(HookAction::Block(reason)) => {
                    warn!(reason = %reason, "LLM call blocked by BeforeLLMCall hook");
                    return Err(AgentRunError::Other(anyhow::anyhow!(
                        "blocked by BeforeLLMCall hook: {reason}"
                    )));
                },
                Ok(HookAction::ModifyPayload(modified_payload)) => {
                    apply_before_llm_call_modify_payload(&mut messages, modified_payload)?;
                },
                Ok(HookAction::Continue) => {},
                Err(e) => {
                    warn!(error = %e, "BeforeLLMCall hook dispatch failed");
                },
            }
        }

        let context_budget = super::evaluate_context_budget(
            &messages,
            &schemas_for_api,
            context_window,
            max_input_tokens,
            max_output_tokens,
        );
        if super::should_trigger_automatic_checkpoint(&limits, iterations, &context_budget) {
            let (summary_messages, continuation_messages) =
                super::split_context_for_compaction(messages, compaction_continuation_start);
            return Err(AgentRunError::ContextCompactionRequired(Box::new(
                super::ContextCompactionRequest {
                    metadata: context_budget,
                    summary_messages,
                    continuation_messages,
                    tool_schemas: schemas_for_api,
                    provider_calls_started,
                    completed_iterations: iterations.saturating_sub(1),
                    tool_calls_made: tool_call_budget.used(),
                    usage: usage_accumulator.total(),
                    raw_llm_responses,
                },
            )));
        }

        if let Some(cb) = on_event {
            cb(RunnerEvent::Thinking);
        }

        // Use streaming API.
        provider_calls_started = provider_calls_started.saturating_add(1);
        #[cfg(feature = "metrics")]
        let iter_start = std::time::Instant::now();
        let mut stream = if schemas_for_api.is_empty() {
            provider.stream(messages.clone())
        } else {
            provider.stream_with_tools_and_options(
                messages.clone(),
                schemas_for_api.clone(),
                CompletionOptions {
                    tool_choice: tool_choice.clone(),
                    max_output_tokens: None,
                },
            )
        };

        // Accumulate answer text, reasoning text, and tool calls from the stream.
        let mut accumulated_text = String::new();
        // Segment identity is owned by the provider: it is adopted from the
        // first announced update and never invented by the runtime.
        let mut materializer = ProviderSegmentMaterializer::pending();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        // Map streaming index -> accumulated JSON args string.
        let mut tool_call_args: std::collections::HashMap<usize, String> =
            std::collections::HashMap::new();
        // Map tool call id -> final argument text announced by the provider.
        // The latest announcement wins; it takes precedence over the
        // concatenated deltas when the call is finalized.
        let mut final_tool_call_args: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        // Map streaming index -> position in the `tool_calls` vec.
        // The streaming index may not start at 0. Some providers use the
        // content-block index, so a text block at index 0 pushes the tool_use
        // to index 1.
        let mut stream_idx_to_vec_pos: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::new();
        let mut tool_lifecycle_sequences: std::collections::HashMap<String, u64> =
            std::collections::HashMap::new();
        let mut request_usage = Usage::default();
        let mut stream_error: Option<String> = None;
        let mut received_done = false;

        loop {
            let event = tokio::select! {
                biased;
                () = cancellation_token.cancelled() => {
                    if let Some(cb) = on_event {
                        cb(RunnerEvent::ThinkingDone);
                    }
                    cancel_stream_tool_lifecycles(
                        tools,
                        on_tool_lifecycle,
                        &tool_calls,
                        &mut tool_lifecycle_sequences,
                        AGENT_RUN_CANCELLED_REASON,
                        &context_budget,
                    )
                    .await?;
                    close_active_segment(
                        &mut materializer,
                        on_event,
                        ProviderSegmentOutcome::Cancelled,
                    )?;
                    return Err(AgentRunError::Cancelled);
                },
                event = stream.next() => event,
            };
            let Some(event) = event else {
                break;
            };
            match event {
                StreamEvent::SegmentStart { segment_id } => {
                    materializer = ProviderSegmentMaterializer::new(segment_id.clone());
                    if let Some(cb) = on_event {
                        cb(RunnerEvent::SegmentStart { segment_id });
                    }
                },
                StreamEvent::ProviderItemUpdate(update) => {
                    materializer.apply_update(&update).map_err(|error| {
                        anyhow::anyhow!("provider item update rejected: {error}")
                    })?;
                    if let chelix_common::ProviderItemUpdatePayload::FunctionCallDone {
                        arguments,
                    } = &update.payload
                    {
                        final_tool_call_args
                            .insert(update.item_id.as_str().to_owned(), arguments.clone());
                    }
                    if let Some(cb) = on_event {
                        cb(RunnerEvent::ProviderItemUpdate(update));
                    }
                },
                StreamEvent::SegmentClose {
                    segment_id,
                    outcome,
                    usage,
                } => {
                    materializer.close(outcome).map_err(|error| {
                        anyhow::anyhow!("provider segment close rejected: {error}")
                    })?;
                    if let Some(cb) = on_event {
                        cb(RunnerEvent::SegmentClose {
                            segment_id,
                            outcome,
                            usage: usage.clone(),
                        });
                    }
                },
                StreamEvent::Delta(text) => {
                    accumulated_text.push_str(&text);
                    if let Some(cb) = on_event {
                        cb(RunnerEvent::TextDelta(text.clone()));
                        cb(RunnerEvent::FinalText(text));
                    }
                },
                StreamEvent::ProviderRaw(raw) => {
                    push_capped_provider_raw_event(&mut raw_llm_responses, raw);
                },
                StreamEvent::ToolCallStart { id, name, index } => {
                    let vec_pos = tool_calls.len();
                    debug!(tool = %name, id = %id, stream_index = index, vec_pos, "tool call started in stream");
                    let mut sequence = 0;
                    emit_stream_tool_lifecycle(
                        tools,
                        on_tool_lifecycle,
                        &id,
                        &name,
                        &mut sequence,
                        ToolLifecycleUpdate::Created {
                            provider_index: Some(index),
                        },
                        None,
                        None,
                        Some(context_budget.clone()),
                    )
                    .await?;
                    tool_lifecycle_sequences.insert(id.clone(), sequence);
                    tool_calls.push(ToolCall {
                        id,
                        name,
                        arguments: serde_json::json!({}),
                        argument_diagnostic: None,
                    });
                    stream_idx_to_vec_pos.insert(index, vec_pos);
                    tool_call_args.insert(index, String::new());
                },
                StreamEvent::ToolCallArgumentsDelta { index, delta } => {
                    let Some(args) = tool_call_args.get_mut(&index) else {
                        continue;
                    };
                    args.push_str(&delta);
                    let Some(&vec_pos) = stream_idx_to_vec_pos.get(&index) else {
                        continue;
                    };
                    let Some(tool_call) = tool_calls.get(vec_pos) else {
                        continue;
                    };
                    let Some(sequence) = tool_lifecycle_sequences.get_mut(&tool_call.id) else {
                        continue;
                    };
                    emit_stream_tool_lifecycle(
                        tools,
                        on_tool_lifecycle,
                        &tool_call.id,
                        &tool_call.name,
                        sequence,
                        ToolLifecycleUpdate::InputStreaming {
                            arguments_delta: delta,
                        },
                        None,
                        None,
                        Some(context_budget.clone()),
                    )
                    .await?;
                },
                StreamEvent::ToolCallComplete { index } => {
                    // Arguments are finalized after stream completes.
                    // Just log for now - we'll parse accumulated args later.
                    debug!(index, "tool call arguments complete");
                },
                StreamEvent::Done(usage) => {
                    received_done = true;
                    request_usage = usage.clone();
                    debug!(
                        input_tokens = request_usage.input_tokens,
                        output_tokens = request_usage.output_tokens,
                        cache_read_tokens = request_usage.cache_read_tokens,
                        cache_write_tokens = request_usage.cache_write_tokens,
                        "stream done"
                    );

                    #[cfg(feature = "metrics")]
                    {
                        let provider_name = provider.name().to_string();
                        let model_id = provider.id().to_string();
                        let duration = iter_start.elapsed().as_secs_f64();
                        counter!(
                            llm_metrics::COMPLETIONS_TOTAL,
                            labels::PROVIDER => provider_name.clone(),
                            labels::MODEL => model_id.clone()
                        )
                        .increment(1);
                        counter!(
                            llm_metrics::INPUT_TOKENS_TOTAL,
                            labels::PROVIDER => provider_name.clone(),
                            labels::MODEL => model_id.clone()
                        )
                        .increment(u64::from(usage.input_tokens));
                        counter!(
                            llm_metrics::OUTPUT_TOKENS_TOTAL,
                            labels::PROVIDER => provider_name.clone(),
                            labels::MODEL => model_id.clone()
                        )
                        .increment(u64::from(usage.output_tokens));
                        counter!(
                            llm_metrics::CACHE_READ_TOKENS_TOTAL,
                            labels::PROVIDER => provider_name.clone(),
                            labels::MODEL => model_id.clone()
                        )
                        .increment(u64::from(usage.cache_read_tokens));
                        counter!(
                            llm_metrics::CACHE_WRITE_TOKENS_TOTAL,
                            labels::PROVIDER => provider_name.clone(),
                            labels::MODEL => model_id.clone()
                        )
                        .increment(u64::from(usage.cache_write_tokens));
                        histogram!(
                            llm_metrics::COMPLETION_DURATION_SECONDS,
                            labels::PROVIDER => provider_name,
                            labels::MODEL => model_id
                        )
                        .record(duration);
                    }
                },
                StreamEvent::Error(msg) => {
                    stream_error = Some(msg);
                    break;
                },
            }
        }

        if stream_error.is_none() && !received_done {
            stream_error = Some("The provider stream ended without a terminal event.".to_string());
        }
        let is_empty_initial_response = stream_error.is_none()
            && tool_call_budget.used() == 0
            && accumulated_text.trim().is_empty()
            && materializer.segment.items.is_empty()
            && tool_calls.is_empty()
            && request_usage.output_tokens == 0;
        if is_empty_initial_response {
            stream_error = Some(EMPTY_PROVIDER_RESPONSE_ERROR.to_string());
        }

        if let Some(cb) = on_event {
            cb(RunnerEvent::ThinkingDone);
        }

        // Handle stream errors according to the provider retry policy.
        if let Some(err) = stream_error {
            let retry_after_ms = next_retry_delay_ms(
                &err,
                &mut server_retries_remaining,
                &mut rate_limit_retries_remaining,
                &mut rate_limit_backoff_ms,
                &mut unknown_retries_remaining,
            );
            if let Some(callback) = on_event {
                callback(RunnerEvent::ProviderError {
                    error: err.clone(),
                    segment_id: materializer.segment.segment_id.clone(),
                    retry_after_ms,
                });
            }
            cancel_stream_tool_lifecycles(
                tools,
                on_tool_lifecycle,
                &tool_calls,
                &mut tool_lifecycle_sequences,
                &format!("provider stream failed: {err}"),
                &context_budget,
            )
            .await?;
            // The attempt is over either way, so its segment is closed before
            // the loop decides whether to retry or to give up.
            close_active_segment(
                &mut materializer,
                on_event,
                ProviderSegmentOutcome::TransportError,
            )?;
            if let Some(delay_ms) = retry_after_ms {
                // Don't count the failed attempt as an iteration.
                iterations -= 1;
                // The retry opens the next segment, but it must not discard the
                // previous one: what the provider already produced becomes part
                // of the conversation the next attempt sees.
                if let Some(message) = failed_attempt_message(&materializer) {
                    messages.push(message);
                    // The attempt may have been cut mid tool call, and a call
                    // without a result makes the next request invalid.
                    crate::model::ensure_tool_call_results_present(&mut messages);
                }
                warn!(
                    error = %err,
                    delay_ms,
                    server_retries_remaining,
                    rate_limit_retries_remaining,
                    unknown_retries_remaining,
                    "LLM error, retrying after delay"
                );
                if let Some(cb) = on_event {
                    cb(RunnerEvent::RetryingAfterError {
                        error: err,
                        delay_ms,
                    });
                }
                if cancellation_token
                    .run_until_cancelled(tokio::time::sleep(std::time::Duration::from_millis(
                        delay_ms,
                    )))
                    .await
                    .is_none()
                {
                    return Err(AgentRunError::Cancelled);
                }
                continue;
            }
            return Err(AgentRunError::Other(anyhow::anyhow!(err)));
        }

        if materializer.segment.outcome == ProviderSegmentOutcome::Active {
            close_active_segment(
                &mut materializer,
                on_event,
                ProviderSegmentOutcome::Completed,
            )?;
        }
        server_retries_remaining = SERVER_MAX_RETRIES;
        unknown_retries_remaining = UNKNOWN_MAX_RETRIES;
        usage_accumulator.record_request(request_usage.clone());

        // Finalize tool call arguments. The provider's final argument text
        // wins over the concatenated deltas; the whole string is decoded
        // strictly exactly once here.
        // Use stream_idx_to_vec_pos to map streaming indices (which may not
        // start at 0) to the actual position in the tool_calls vec.
        for (stream_idx, delta_args) in &tool_call_args {
            let Some(&vec_pos) = stream_idx_to_vec_pos.get(stream_idx) else {
                continue;
            };
            let Some(tool_call) = tool_calls.get_mut(vec_pos) else {
                continue;
            };
            let (source, args_str) = match final_tool_call_args.get(&tool_call.id) {
                Some(final_args) => ("final", final_args),
                None => ("deltas", delta_args),
            };
            debug!(
                stream_idx,
                tool_call_id = %tool_call.id,
                source,
                args_str = %args_str,
                "finalizing tool call args"
            );
            let decoded = decode_tool_call_arguments_from_str(args_str);
            tool_call.arguments = decoded.arguments;
            tool_call.argument_diagnostic = decoded.diagnostic;
        }

        info!(
            iteration = iterations,
            has_text = !accumulated_text.is_empty(),
            tool_calls_count = tool_calls.len(),
            input_tokens = request_usage.input_tokens,
            output_tokens = request_usage.output_tokens,
            cache_read_tokens = request_usage.cache_read_tokens,
            cache_write_tokens = request_usage.cache_write_tokens,
            "streaming LLM response complete"
        );

        // Text mode parses tool calls from model text.
        if text_tools && tool_calls.is_empty() && !accumulated_text.is_empty() {
            let (parsed, remaining) = parse_tool_calls_from_text(&accumulated_text);
            if !parsed.is_empty() {
                info!(
                    count = parsed.len(),
                    first_tool = %parsed[0].name,
                    "parsed text-mode tool call(s)"
                );
                accumulated_text = remaining.unwrap_or_default();
                tool_calls = parsed;
            }
        }

        // Text mode retries one malformed tool call with the exact format.
        if text_tools
            && tool_calls.is_empty()
            && looks_like_failed_tool_call(&Some(accumulated_text.clone()))
            && malformed_retry_count == 0
        {
            malformed_retry_count += 1;
            info!("detected malformed tool call in stream, requesting retry");
            messages.push(
                ChatMessage::assistant(&accumulated_text)
                    .with_reasoning(materializer.segment.reasoning_content())
                    .with_provider_items(materializer.segment.items.clone())
                    .with_segment_id(materializer.segment.segment_id.clone()),
            );
            messages.push(ChatMessage::user(MALFORMED_TOOL_RETRY_PROMPT));
            continue;
        }

        // Text mode also accepts XML tool call blocks.
        if text_tools && tool_calls.is_empty() && !accumulated_text.is_empty() {
            let (cleaned, recovered) = recover_tool_calls_from_content(&accumulated_text);
            if !recovered.is_empty() {
                info!(
                    count = recovered.len(),
                    "recovered tool calls from XML blocks in streamed text"
                );
                accumulated_text = cleaned;
                tool_calls = recovered;
            }
        }

        if let Err(error) = tool_call_budget.reserve_batch(tool_calls.len()) {
            cancel_stream_tool_lifecycles(
                tools,
                on_tool_lifecycle,
                &tool_calls,
                &mut tool_lifecycle_sequences,
                &error.to_string(),
                &context_budget,
            )
            .await?;
            return Err(error);
        }

        if let Some(tc) = find_empty_tool_name_call(&tool_calls) {
            if has_named_tool_call(&tool_calls) {
                warn!(
                    tool_call_id = %tc.id,
                    "streamed tool call batch contains both empty and valid tool names; preserving valid sibling tool calls and falling back to normal tool error handling"
                );
            } else if empty_tool_name_retry_count == 0 {
                empty_tool_name_retry_count += 1;
                info!(tool_call_id = %tc.id, "detected structured tool call with empty name in stream, requesting retry");
                let retry_text = streaming_tool_call_message_content(
                    &mut last_answer_text,
                    &mut last_answer_tool_call_id,
                    &accumulated_text,
                );
                messages.push(
                    ChatMessage::assistant(retry_text.unwrap_or_default())
                        .with_reasoning(materializer.segment.reasoning_content())
                        .with_provider_items(materializer.segment.items.clone())
                        .with_segment_id(materializer.segment.segment_id.clone()),
                );
                messages.push(ChatMessage::user(empty_tool_name_retry_prompt(tc)));
                cancel_stream_tool_lifecycles(
                    tools,
                    on_tool_lifecycle,
                    &tool_calls,
                    &mut tool_lifecycle_sequences,
                    "structured tool call has an empty tool name; requesting provider retry",
                    &context_budget,
                )
                .await?;
                continue;
            }
            warn!(
                tool_call_id = %tc.id,
                "structured tool call in stream still has empty name after retry; falling back to normal tool error handling"
            );
        }

        let after_llm_call = cancellation_token
            .run_until_cancelled(dispatch_after_llm_call_hook(
                hook_registry.as_ref(),
                &session_key_for_hooks,
                provider.name(),
                provider.id(),
                (!accumulated_text.is_empty()).then(|| accumulated_text.clone()),
                &tool_calls,
                &request_usage,
                iterations,
            ))
            .await;
        let Some(after_llm_call) = after_llm_call else {
            cancel_stream_tool_lifecycles(
                tools,
                on_tool_lifecycle,
                &tool_calls,
                &mut tool_lifecycle_sequences,
                AGENT_RUN_CANCELLED_REASON,
                &context_budget,
            )
            .await?;
            return Err(AgentRunError::Cancelled);
        };
        if let Err(error) = after_llm_call {
            cancel_stream_tool_lifecycles(
                tools,
                on_tool_lifecycle,
                &tool_calls,
                &mut tool_lifecycle_sequences,
                &error.to_string(),
                &context_budget,
            )
            .await?;
            return Err(error);
        }

        // If no tool calls, auto-continue or return the text response.
        if tool_calls.is_empty() {
            // Auto-continue: if the model made tool calls earlier in this run
            // and we haven't exhausted nudges, ask it to keep going. Suppress
            // the nudge when the model already produced a substantive final
            // answer — nudging in that case risks losing the answer (GH #628).
            let current_reasoning = materializer.segment.reasoning_content();
            let current_items = materializer.segment.items.clone();
            let current_segment_id = materializer.segment.segment_id.clone();
            let has_reasoning_output = current_reasoning.as_ref().is_some_and(|r| !r.is_empty())
                || !current_items.is_empty();
            if !is_substantive_answer_text(&accumulated_text)
                && !has_reasoning_output
                && tool_call_budget.used() > 0
                && tool_call_budget.used() >= auto_continue_min_tool_calls
                && auto_continue_count < max_auto_continues
            {
                auto_continue_count += 1;
                info!(
                    iterations,
                    auto_continue_count, "model stopped without tool calls, auto-continuing"
                );
                if let Some(cb) = on_event {
                    cb(RunnerEvent::AutoContinue {
                        iteration: iterations,
                    });
                }
                if !accumulated_text.is_empty()
                    || current_reasoning.is_some()
                    || !current_items.is_empty()
                {
                    messages.push(
                        ChatMessage::assistant_with_tools(
                            (!accumulated_text.is_empty()).then(|| accumulated_text.clone()),
                            Vec::new(),
                        )
                        .with_reasoning(current_reasoning)
                        .with_provider_items(current_items)
                        .with_segment_id(current_segment_id),
                    );
                }
                messages.push(ChatMessage::user(AUTO_CONTINUE_NUDGE));
                continue;
            }

            let current_output = AssistantIterationOutput {
                text: accumulated_text,
                reasoning: current_reasoning,
                provider_items: current_items,
                segment_id: current_segment_id,
            };
            // A previous tool iteration can own the display answer only when the
            // current provider iteration returned no output parts at all.
            let used_fallback_text =
                !current_output.has_provider_output() && !last_answer_text.is_empty();
            let final_output = if used_fallback_text {
                AssistantIterationOutput {
                    text: std::mem::take(&mut last_answer_text),
                    ..AssistantIterationOutput::default()
                }
            } else {
                current_output
            };
            let final_text = final_output.text.clone();
            if used_fallback_text {
                let streamed_final_text = clean_response(&final_text);
                if let Some(cb) = on_event
                    && !streamed_final_text.is_empty()
                {
                    cb(RunnerEvent::FinalText(streamed_final_text));
                }
            }
            info!(
                iterations,
                tool_calls = tool_call_budget.used(),
                "streaming agent loop complete — returning text"
            );
            return Ok(finish_agent_run(
                final_output,
                if used_fallback_text {
                    fallback_final_text_source(last_answer_tool_call_id)
                } else {
                    FinalTextSource::NewSegment
                },
                iterations,
                tool_call_budget.used(),
                &usage_accumulator,
                raw_llm_responses,
            ));
        }

        // Persist every output part on the assistant frame owned by this
        // provider iteration before executing its tool calls.
        let text_for_msg = (!accumulated_text.is_empty()).then(|| accumulated_text.clone());
        let reasoning_for_msg = materializer.segment.reasoning_content();
        let current_items = materializer.segment.items.clone();
        let current_segment_id = materializer.segment.segment_id.clone();
        if let Some(ref text) = text_for_msg {
            record_answer_text(
                &mut last_answer_text,
                &mut last_answer_tool_call_id,
                Some(text),
                &tool_calls,
            );
            if let Some(cb) = on_event {
                cb(RunnerEvent::ProgressText(text.clone()));
            }
        }
        if continuation_tool_rounds > 0 {
            compaction_continuation_start = messages.len();
        }
        continuation_tool_rounds += 1;
        messages.push(
            ChatMessage::assistant_with_tools(text_for_msg, tool_calls.clone())
                .with_reasoning(reasoning_for_msg)
                .with_provider_items(current_items)
                .with_segment_id(current_segment_id),
        );

        // Publish the canonical assistant tool-call frame before execution.
        let iteration_tool_calls: Arc<[RunnerToolCall]> =
            tool_calls.iter().map(Into::into).collect::<Vec<_>>().into();
        for tool_call in &tool_calls {
            let existing_sequence = tool_lifecycle_sequences.remove(&tool_call.id);
            let mut sequence = existing_sequence.unwrap_or(0);
            if existing_sequence.is_none() {
                emit_stream_tool_lifecycle(
                    tools,
                    on_tool_lifecycle,
                    &tool_call.id,
                    &tool_call.name,
                    &mut sequence,
                    ToolLifecycleUpdate::Created {
                        provider_index: None,
                    },
                    None,
                    None,
                    Some(context_budget.clone()),
                )
                .await?;
            }
            emit_stream_tool_lifecycle(
                tools,
                on_tool_lifecycle,
                &tool_call.id,
                &tool_call.name,
                &mut sequence,
                ToolLifecycleUpdate::InputReady {
                    arguments: tool_call.arguments.clone(),
                },
                Some(iteration_tool_calls.clone()),
                Some(request_usage.clone()),
                Some(context_budget.clone()),
            )
            .await?;
            tool_lifecycle_sequences.insert(tool_call.id.clone(), sequence);
        }

        // Execute all built-in and MCP tools through the shared lifecycle executor.
        let executor = ToolInvocationExecutor {
            tools,
            tool_result_store: &tool_result_store,
            config_service,
            agent_id,
            tool_context: tool_context.as_ref(),
            hook_registry: hook_registry.as_ref(),
            session_key: &session_key_for_hooks,
            channel: channel_for_hooks.as_ref(),
            tool_choice: tool_choice.as_ref(),
            on_lifecycle: on_tool_lifecycle,
            on_permission: on_tool_permission,
            context_budget: &context_budget,
            supports_tool_images: provider.supports_tool_images(),
        };
        let mut tool_futures = Vec::with_capacity(tool_calls.len());
        for tool_call in &tool_calls {
            let sequence = tool_lifecycle_sequences
                .get(&tool_call.id)
                .copied()
                .ok_or_else(|| {
                    AgentRunError::Other(anyhow::anyhow!(
                        "tool lifecycle sequence missing for call {}",
                        tool_call.id
                    ))
                })?;
            tool_futures.push(executor.execute_cancellable(
                tool_call,
                sequence,
                cancellation_token,
            ));
        }
        let results = futures::future::join_all(tool_futures)
            .await
            .into_iter()
            .collect::<Result<Vec<_>, AgentRunError>>()?;

        let mut round_outcomes = Vec::with_capacity(tool_calls.len());
        for (tool_call, outcome) in tool_calls.iter().zip(results) {
            if outcome.success {
                info!(tool = %tool_call.name, id = %tool_call.id, "tool execution succeeded");
                trace!(tool = %tool_call.name, result = ?outcome.result, "tool result");
            } else if outcome.rejected {
                warn!(
                    tool = %tool_call.name,
                    id = %tool_call.id,
                    "tool call rejected before execution by pre-dispatch validation"
                );
            } else {
                warn!(
                    tool = %tool_call.name,
                    id = %tool_call.id,
                    error = %outcome.error.as_deref().unwrap_or(""),
                    "tool execution failed"
                );
            }

            if loop_detector.is_enabled() {
                round_outcomes.push(if outcome.success {
                    ToolCallFingerprint::success(&tool_call.name, &tool_call.arguments)
                } else {
                    ToolCallFingerprint::failure(
                        &tool_call.name,
                        &tool_call.arguments,
                        outcome.error.as_deref(),
                    )
                });
            }

            debug!(
                tool = %tool_call.name,
                id = %tool_call.id,
                result_len = match &outcome.result {
                    ToolResultContent::Text(text) => text.len(),
                    ToolResultContent::Blocks { blocks } => blocks.blocks().iter().map(|block| match block {
                        ToolResultBlock::Text { text } => text.len(),
                        ToolResultBlock::Image { image } => image.base64.len(),
                    }).sum::<usize>(),
                },
                "appending tool result to messages"
            );
            messages.push(ChatMessage::Tool {
                tool_call_id: tool_call.id.clone(),
                content: outcome.result,
            });
        }

        // Record and act on the complete LLM tool-call batch exactly once.
        let loop_action = loop_detector.record_round(&round_outcomes);
        apply_loop_detector_intervention(
            &loop_detector,
            loop_action,
            &mut messages,
            &mut strip_tools_next_iter,
            on_event,
        );

        // Drain any pending /steer text and inject as a system note.
        // Uses system role to avoid consecutive-user-message violations
        // with strict providers that enforce role alternation.
        if let Some(ref inbox) = steer_inbox {
            let mut guard = inbox.lock().await;
            if !guard.is_empty() {
                let combined = guard.drain(..).collect::<Vec<_>>().join("\n");
                debug!(steer_text = %combined, "injecting /steer guidance");
                messages.push(ChatMessage::system(format!(
                    "[Steering note from the user — adjust your approach accordingly]: {combined}"
                )));
            }
        }
    }
}
