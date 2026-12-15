use super::*;

#[cfg(feature = "voice")]
use crate::methods::voice;

#[cfg(feature = "code-index-builtin")]
use std::{path::PathBuf, sync::Arc};

#[cfg(feature = "code-index-builtin")]
use tracing::info;

fn deserialize_optional_usize<'de, D>(deserializer: D) -> Result<Option<Option<usize>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(Some(Option::<usize>::deserialize(deserializer)?))
}

/// Parameters accepted by `memory.config.update`.
///
/// Every field is optional: an absent field keeps the current configured
/// value. Unknown fields reject the whole request.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryConfigUpdateParams {
    #[serde(default)]
    style: Option<String>,
    #[serde(default)]
    agent_write_mode: Option<String>,
    #[serde(default)]
    user_profile_write_mode: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_usize")]
    dimensions: Option<Option<usize>>,
    #[serde(default)]
    citations: Option<String>,
    #[serde(default)]
    llm_reranking: Option<bool>,
    #[serde(default)]
    search_merge_strategy: Option<String>,
    #[serde(default)]
    disable_rag: Option<bool>,
    #[serde(default)]
    prompt_memory_mode: Option<String>,
    #[serde(default)]
    enable_prefetch: Option<bool>,
    #[serde(default)]
    prefetch_limit: Option<u64>,
    #[serde(default)]
    enable_self_improvement: Option<bool>,
}

pub(super) fn register(reg: &mut MethodRegistry) {
    // Update
    reg.register(
        "update.run",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .update
                    .run(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );

    // Onboarding / Wizard
    reg.register(
        "wizard.start",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .onboarding
                    .wizard_start(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "wizard.next",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .onboarding
                    .wizard_next(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "wizard.cancel",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .onboarding
                    .wizard_cancel()
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "wizard.status",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .onboarding
                    .wizard_status()
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "user.get",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .onboarding
                    .user_get()
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "user.update",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .onboarding
                    .user_update(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );

    // Web login
    reg.register(
        "web.login.start",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .web_login
                    .start(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "web.login.wait",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .web_login
                    .wait(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );

    // ── Projects ────────────────────────────────────────────────────

    reg.register(
        "projects.list",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .project
                    .list()
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "projects.get",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .project
                    .get(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "projects.upsert",
        Box::new(|ctx| {
            Box::pin(async move {
                // Check if code_index_enabled is transitioning from off → on
                #[cfg(feature = "code-index-builtin")]
                {
                    let project_id = ctx
                        .params
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());

                    let new_enabled: Option<bool> = ctx
                        .params
                        .get("code_index_enabled")
                        .and_then(|v| v.as_bool());

                    if new_enabled == Some(true)
                        && let Some(ref pid) = project_id
                    {
                        // Fetch old project to check previous state
                        if let Ok(old) = ctx
                            .state
                            .services
                            .project
                            .get(serde_json::json!({ "id": pid }))
                            .await
                        {
                            let old_enabled = old
                                .get("code_index_enabled")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true);

                            if !old_enabled {
                                let dir = old
                                    .get("directory")
                                    .and_then(|v| v.as_str())
                                    .map(PathBuf::from);

                                if let Some(project_dir) = dir {
                                    info!(
                                        project_id = %pid,
                                        "code-index: re-indexing project (enabled by user)"
                                    );
                                    let code_index = Arc::clone(&ctx.state.code_index);
                                    let pid_owned = pid.clone();
                                    tokio::spawn(async move {
                                        if let Err(e) = code_index
                                            .index_project(&pid_owned, true, &project_dir)
                                            .await
                                        {
                                            tracing::warn!(
                                                project_id = %pid_owned,
                                                error = %e,
                                                "code-index: background re-index failed"
                                            );
                                        }
                                    });
                                }
                            }
                        }
                    }
                }

                ctx.state
                    .services
                    .project
                    .upsert(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "projects.delete",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .project
                    .delete(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "projects.detect",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .project
                    .detect(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "projects.complete_path",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .project
                    .complete_path(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
    reg.register(
        "projects.context",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .project
                    .context(ctx.params.clone())
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );

    // ── Voice Config ───────────────────────────────────────────────
    #[cfg(feature = "voice")]
    {
        reg.register(
                "voice.config.get",
                Box::new(|ctx| {
                    Box::pin(async move {
                        let configuration = ctx.state.services.configuration().clone();
                        let config = crate::config_document::read_config(&configuration)
                            .await
                            .map_err(ServiceError::message)?;
                        Ok(serde_json::json!({
                            "tts": {
                                "enabled": config.voice.tts.enabled,
                                "provider": config.voice.tts.provider,
                                "elevenlabs_configured": config.voice.tts.elevenlabs.api_key.is_some(),
                                "openai_configured": config.voice.tts.openai.api_key.is_some(),
                            },
                            "stt": {
                                "enabled": config.voice.stt.enabled,
                                "provider": config.voice.stt.provider,
                                "whisper_configured": crate::voice::whisper_key_configured(&config),
                                "deepgram_configured": config.voice.stt.deepgram.api_key.is_some(),
                                "google_configured": config.voice.stt.google.api_key.is_some(),
                                "elevenlabs_configured": config.voice.stt.elevenlabs.api_key.is_some(),
                                "whisper_cli_configured": config.voice.stt.whisper_cli.model_path.is_some(),
                                "sherpa_onnx_configured": config.voice.stt.sherpa_onnx.model_dir.is_some(),
                            },
                        }))
                    })
                }),
            );
        // Comprehensive provider listing with availability detection
        reg.register(
            "voice.providers.all",
            Box::new(|ctx| {
                Box::pin(async move {
                    let configuration = ctx.state.services.configuration().clone();
                    let config = crate::config_document::read_config(&configuration)
                        .await
                        .map_err(ServiceError::message)?;
                    let providers = voice::detect_voice_providers(&config).await;
                    Ok(serde_json::json!(providers))
                })
            }),
        );
        reg.register(
            "voice.elevenlabs.catalog",
            Box::new(|ctx| {
                Box::pin(async move {
                    let configuration = ctx.state.services.configuration().clone();
                    let config = crate::config_document::read_config(&configuration)
                        .await
                        .map_err(ServiceError::message)?;
                    Ok(voice::fetch_elevenlabs_catalog(&config).await)
                })
            }),
        );
        // Enable/disable a voice provider (updates config file)
        reg.register(
            "voice.provider.toggle",
            Box::new(|ctx| {
                Box::pin(async move {
                    let provider = ctx
                        .params
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing provider")
                        })?;
                    let enabled = ctx
                        .params
                        .get("enabled")
                        .and_then(|v| v.as_bool())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing enabled")
                        })?;
                    let provider_type = ctx
                        .params
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("stt");

                    let configuration = ctx.state.services.configuration().clone();
                    voice::toggle_voice_provider(&configuration, provider, enabled, provider_type)
                        .await
                        .map_err(|e| {
                            ErrorShape::new(
                                error_codes::UNAVAILABLE,
                                format!("failed to toggle provider: {e}"),
                            )
                        })?;

                    // Broadcast change
                    broadcast(
                        &ctx.state,
                        "voice.config.changed",
                        serde_json::json!({ "provider": provider, "enabled": enabled }),
                        BroadcastOpts::default(),
                    )
                    .await;

                    Ok(serde_json::json!({ "ok": true, "provider": provider, "enabled": enabled }))
                })
            }),
        );
        reg.register(
            "voice.override.session.set",
            Box::new(|ctx| {
                Box::pin(async move {
                    let session_key = ctx
                        .params
                        .get("sessionKey")
                        .or_else(|| ctx.params.get("session_key"))
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing sessionKey")
                        })?
                        .to_string();

                    let override_cfg = crate::state::TtsRuntimeOverride {
                        provider: ctx
                            .params
                            .get("provider")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        voice_id: ctx
                            .params
                            .get("voiceId")
                            .or_else(|| ctx.params.get("voice_id"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        model: ctx
                            .params
                            .get("model")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                    };

                    ctx.state
                        .inner
                        .write()
                        .await
                        .tts_session_overrides
                        .insert(session_key.clone(), override_cfg.clone());

                    Ok(serde_json::to_value(override_cfg).unwrap_or_else(
                        |_| serde_json::json!({ "ok": true, "sessionKey": session_key }),
                    ))
                })
            }),
        );
        reg.register(
            "voice.override.session.clear",
            Box::new(|ctx| {
                Box::pin(async move {
                    let session_key = ctx
                        .params
                        .get("sessionKey")
                        .or_else(|| ctx.params.get("session_key"))
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing sessionKey")
                        })?
                        .to_string();

                    ctx.state
                        .inner
                        .write()
                        .await
                        .tts_session_overrides
                        .remove(&session_key);
                    Ok(serde_json::json!({ "ok": true, "sessionKey": session_key }))
                })
            }),
        );
        reg.register(
            "voice.override.channel.set",
            Box::new(|ctx| {
                Box::pin(async move {
                    let channel_type = ctx
                        .params
                        .get("channelType")
                        .or_else(|| ctx.params.get("channel_type"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("telegram");
                    let account_id = ctx
                        .params
                        .get("accountId")
                        .or_else(|| ctx.params.get("account_id"))
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing accountId")
                        })?;

                    let key = format!("{}:{}", channel_type, account_id);
                    let override_cfg = crate::state::TtsRuntimeOverride {
                        provider: ctx
                            .params
                            .get("provider")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        voice_id: ctx
                            .params
                            .get("voiceId")
                            .or_else(|| ctx.params.get("voice_id"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        model: ctx
                            .params
                            .get("model")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                    };

                    ctx.state
                        .inner
                        .write()
                        .await
                        .tts_channel_overrides
                        .insert(key.clone(), override_cfg.clone());

                    Ok(serde_json::json!({ "ok": true, "key": key, "override": override_cfg }))
                })
            }),
        );
        reg.register(
            "voice.override.channel.clear",
            Box::new(|ctx| {
                Box::pin(async move {
                    let channel_type = ctx
                        .params
                        .get("channelType")
                        .or_else(|| ctx.params.get("channel_type"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("telegram");
                    let account_id = ctx
                        .params
                        .get("accountId")
                        .or_else(|| ctx.params.get("account_id"))
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing accountId")
                        })?;

                    let key = format!("{}:{}", channel_type, account_id);
                    ctx.state
                        .inner
                        .write()
                        .await
                        .tts_channel_overrides
                        .remove(&key);
                    Ok(serde_json::json!({ "ok": true, "key": key }))
                })
            }),
        );
        reg.register(
            "voice.config.save_key",
            Box::new(|ctx| {
                Box::pin(async move {
                    let provider = ctx
                        .params
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing provider")
                        })?;
                    let api_key = ctx
                        .params
                        .get("api_key")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing api_key")
                        })?;

                    let configuration = ctx.state.services.configuration().clone();
                    let provider_name = provider.to_string();
                    let params = ctx.params.clone();
                    configuration
                        .update(move |cfg| {
                            match provider_name.as_str() {
                                "elevenlabs" | "elevenlabs-stt" => {
                                    cfg.voice.tts.provider =
                                        Some(chelix_config::VoiceTtsProvider::ElevenLabs);
                                    cfg.voice.tts.enabled = true;
                                    cfg.voice.stt.provider =
                                        Some(chelix_config::VoiceSttProvider::ElevenLabs);
                                    cfg.voice.stt.enabled = true;
                                },
                                "openai" | "openai-tts" => {
                                    cfg.voice.tts.provider =
                                        Some(chelix_config::VoiceTtsProvider::OpenAi);
                                    cfg.voice.tts.enabled = true;
                                },
                                "google-tts" | "google" => {
                                    cfg.voice.tts.provider =
                                        Some(chelix_config::VoiceTtsProvider::Google);
                                    cfg.voice.tts.enabled = true;
                                    cfg.voice.stt.provider =
                                        Some(chelix_config::VoiceSttProvider::Google);
                                    cfg.voice.stt.enabled = true;
                                },
                                "whisper" => {
                                    cfg.voice.stt.provider =
                                        Some(chelix_config::VoiceSttProvider::Whisper);
                                    cfg.voice.stt.enabled = true;
                                },
                                "deepgram" => {
                                    cfg.voice.stt.provider =
                                        Some(chelix_config::VoiceSttProvider::Deepgram);
                                    cfg.voice.stt.enabled = true;
                                },
                                _ => {},
                            }

                            voice::apply_voice_provider_settings(cfg, &provider_name, &params);
                            Ok(())
                        })
                        .await
                        .map_err(|e| {
                            ErrorShape::new(
                                error_codes::UNAVAILABLE,
                                format!("failed to save: {e}"),
                            )
                        })?;
                    let key_updates: &[(&[&str], Option<&str>)] = match provider {
                        "elevenlabs" | "elevenlabs-stt" => &[
                            (&["voice", "tts", "elevenlabs", "api_key"], Some(api_key)),
                            (&["voice", "stt", "elevenlabs", "api_key"], Some(api_key)),
                        ],
                        "openai" | "openai-tts" => {
                            &[(&["voice", "tts", "openai", "api_key"], Some(api_key))]
                        },
                        "google" | "google-tts" => &[
                            (&["voice", "tts", "google", "api_key"], Some(api_key)),
                            (&["voice", "stt", "google", "api_key"], Some(api_key)),
                        ],
                        "whisper" => &[(&["voice", "stt", "whisper", "api_key"], Some(api_key))],
                        "deepgram" => &[(&["voice", "stt", "deepgram", "api_key"], Some(api_key))],
                        _ => &[],
                    };
                    crate::voice::patch_voice_config_strings(
                        &configuration,
                        crate::config_document::owned_string_paths(key_updates),
                    )
                    .await
                    .map_err(|error| {
                        ErrorShape::new(
                            error_codes::UNAVAILABLE,
                            format!("failed to save key: {error}"),
                        )
                    })?;

                    // Broadcast voice config change event
                    broadcast(
                        &ctx.state,
                        "voice.config.changed",
                        serde_json::json!({ "provider": provider }),
                        BroadcastOpts::default(),
                    )
                    .await;

                    Ok(serde_json::json!({ "ok": true, "provider": provider }))
                })
            }),
        );
        reg.register(
            "voice.config.save_settings",
            Box::new(|ctx| {
                Box::pin(async move {
                    let provider = ctx
                        .params
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing provider")
                        })?;

                    let configuration = ctx.state.services.configuration().clone();
                    let provider_name = provider.to_string();
                    let params = ctx.params.clone();
                    configuration
                        .update(move |cfg| {
                            voice::apply_voice_provider_settings(cfg, &provider_name, &params);
                            Ok(())
                        })
                        .await
                        .map_err(|e| {
                            ErrorShape::new(
                                error_codes::UNAVAILABLE,
                                format!("failed to save settings: {e}"),
                            )
                        })?;

                    broadcast(
                        &ctx.state,
                        "voice.config.changed",
                        serde_json::json!({ "provider": provider, "settings": true }),
                        BroadcastOpts::default(),
                    )
                    .await;

                    Ok(serde_json::json!({ "ok": true, "provider": provider }))
                })
            }),
        );
        reg.register(
            "voice.config.remove_key",
            Box::new(|ctx| {
                Box::pin(async move {
                    let provider = ctx
                        .params
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ErrorShape::new(error_codes::INVALID_REQUEST, "missing provider")
                        })?;

                    let key_updates: &[(&[&str], Option<&str>)] = match provider {
                        "elevenlabs" | "elevenlabs-stt" => &[
                            (&["voice", "tts", "elevenlabs", "api_key"], None),
                            (&["voice", "stt", "elevenlabs", "api_key"], None),
                        ],
                        "openai" | "openai-tts" => {
                            &[(&["voice", "tts", "openai", "api_key"], None)]
                        },
                        "whisper" => &[(&["voice", "stt", "whisper", "api_key"], None)],
                        "deepgram" => &[(&["voice", "stt", "deepgram", "api_key"], None)],
                        "google" | "google-tts" => &[
                            (&["voice", "tts", "google", "api_key"], None),
                            (&["voice", "stt", "google", "api_key"], None),
                        ],
                        _ => &[],
                    };
                    let configuration = ctx.state.services.configuration().clone();
                    crate::voice::patch_voice_config_strings(
                        &configuration,
                        crate::config_document::owned_string_paths(key_updates),
                    )
                    .await
                    .map_err(|error| {
                        ErrorShape::new(
                            error_codes::UNAVAILABLE,
                            format!("failed to save: {error}"),
                        )
                    })?;

                    // Broadcast voice config change event
                    broadcast(
                        &ctx.state,
                        "voice.config.changed",
                        serde_json::json!({ "provider": provider, "removed": true }),
                        BroadcastOpts::default(),
                    )
                    .await;

                    Ok(serde_json::json!({ "ok": true, "provider": provider }))
                })
            }),
        );
        reg.register(
            "voice.config.voxtral_requirements",
            Box::new(|_ctx| {
                Box::pin(async move {
                    // Detect OS and architecture
                    let os = std::env::consts::OS;
                    let arch = std::env::consts::ARCH;

                    // Check Python version
                    let python_info = voice::check_python_version().await;

                    // Check CUDA availability
                    let cuda_info = voice::check_cuda_availability().await;

                    // Determine compatibility
                    let (compatible, reasons) =
                        voice::check_voxtral_compatibility(os, arch, &python_info, &cuda_info);

                    Ok(serde_json::json!({
                        "os": os,
                        "arch": arch,
                        "python": python_info,
                        "cuda": cuda_info,
                        "compatible": compatible,
                        "reasons": reasons,
                    }))
                })
            }),
        );
    }

    // ── Memory ─────────────────────────────────────────────────────

    reg.register(
        "memory.status",
        Box::new(|ctx| {
            Box::pin(async move {
                if let Some(ref mm) = ctx.state.memory_manager {
                    match mm.status().await {
                        Ok(status) => Ok(serde_json::json!({
                            "available": true,
                            "total_files": status.total_files,
                            "total_chunks": status.total_chunks,
                            "db_size": status.db_size_bytes,
                            "db_size_display": status.db_size_display(),
                            "embedding_url": status.embedding_url,
                            "has_embeddings": mm.has_embeddings(),
                        })),
                        Err(e) => Ok(serde_json::json!({
                            "available": false,
                            "error": e.to_string(),
                        })),
                    }
                } else {
                    Ok(serde_json::json!({
                        "available": false,
                        "error": "Memory system not initialized",
                    }))
                }
            })
        }),
    );

    reg.register(
        "memory.config.get",
        Box::new(|ctx| {
            Box::pin(async move {
                let configuration = ctx.state.services.configuration().clone();
                let config = crate::config_document::read_config(&configuration)
                    .await
                    .map_err(ServiceError::message)?;
                let memory = &config.memory;
                let chat = &config.chat;
                Ok(serde_json::json!({
                    "style": match memory.style {
                        chelix_config::MemoryStyle::Hybrid => "hybrid",
                        chelix_config::MemoryStyle::PromptOnly => "prompt-only",
                        chelix_config::MemoryStyle::SearchOnly => "search-only",
                        chelix_config::MemoryStyle::Off => "off",
                    },
                    "agent_write_mode": match memory.agent_write_mode {
                        chelix_config::AgentMemoryWriteMode::Hybrid => "hybrid",
                        chelix_config::AgentMemoryWriteMode::PromptOnly => "prompt-only",
                        chelix_config::AgentMemoryWriteMode::SearchOnly => "search-only",
                        chelix_config::AgentMemoryWriteMode::Off => "off",
                    },
                    "user_profile_write_mode": match memory.user_profile_write_mode {
                        chelix_config::UserProfileWriteMode::ExplicitAndAuto => "explicit-and-auto",
                        chelix_config::UserProfileWriteMode::ExplicitOnly => "explicit-only",
                        chelix_config::UserProfileWriteMode::Off => "off",
                    },
                    "url": memory.url,
                    "dimensions": memory.dimensions,
                    "api_key_configured": memory.api_key.is_some(),
                    "citations": match memory.citations {
                        chelix_config::MemoryCitationsMode::On => "on",
                        chelix_config::MemoryCitationsMode::Off => "off",
                        chelix_config::MemoryCitationsMode::Auto => "auto",
                    },
                    "disable_rag": memory.disable_rag,
                    "llm_reranking": memory.llm_reranking,
                    "search_merge_strategy": match memory.search_merge_strategy {
                        chelix_config::MemorySearchMergeStrategy::Rrf => "rrf",
                        chelix_config::MemorySearchMergeStrategy::Linear => "linear",
                    },
                    "prompt_memory_mode": match chat.prompt_memory_mode {
                        chelix_config::PromptMemoryMode::LiveReload => "live-reload",
                        chelix_config::PromptMemoryMode::FrozenAtSessionStart => "frozen-at-session-start",
                    },
                    "enable_prefetch": memory.enable_prefetch,
                    "prefetch_limit": memory.prefetch_limit,
                    "enable_self_improvement": config.skills.enable_self_improvement,
                }))
            })
        }),
    );

    reg.register(
        "memory.config.update",
        Box::new(|ctx| {
            Box::pin(async move {
                let params: MemoryConfigUpdateParams = serde_json::from_value(ctx.params.clone())
                    .map_err(|error| {
                    ErrorShape::new(
                        error_codes::INVALID_REQUEST,
                        format!("invalid memory.config.update params: {error}"),
                    )
                })?;
                let configuration = ctx.state.services.configuration().clone();
                let current_config = crate::config_document::read_config(&configuration)
                    .await
                    .map_err(ServiceError::message)?;
                let current_memory = &current_config.memory;
                let current_chat = &current_config.chat;
                let style = params
                    .style
                    .as_deref()
                    .unwrap_or(match current_memory.style {
                        chelix_config::MemoryStyle::Hybrid => "hybrid",
                        chelix_config::MemoryStyle::PromptOnly => "prompt-only",
                        chelix_config::MemoryStyle::SearchOnly => "search-only",
                        chelix_config::MemoryStyle::Off => "off",
                    });
                let agent_write_mode = params.agent_write_mode.as_deref().unwrap_or(
                    match current_memory.agent_write_mode {
                        chelix_config::AgentMemoryWriteMode::Hybrid => "hybrid",
                        chelix_config::AgentMemoryWriteMode::PromptOnly => "prompt-only",
                        chelix_config::AgentMemoryWriteMode::SearchOnly => "search-only",
                        chelix_config::AgentMemoryWriteMode::Off => "off",
                    },
                );
                let user_profile_write_mode = params.user_profile_write_mode.as_deref().unwrap_or(
                    match current_memory.user_profile_write_mode {
                        chelix_config::UserProfileWriteMode::ExplicitAndAuto => "explicit-and-auto",
                        chelix_config::UserProfileWriteMode::ExplicitOnly => "explicit-only",
                        chelix_config::UserProfileWriteMode::Off => "off",
                    },
                );
                let citations =
                    params
                        .citations
                        .as_deref()
                        .unwrap_or(match current_memory.citations {
                            chelix_config::MemoryCitationsMode::On => "on",
                            chelix_config::MemoryCitationsMode::Off => "off",
                            chelix_config::MemoryCitationsMode::Auto => "auto",
                        });
                let llm_reranking = params.llm_reranking.unwrap_or(current_memory.llm_reranking);
                let search_merge_strategy = params.search_merge_strategy.as_deref().unwrap_or(
                    match current_memory.search_merge_strategy {
                        chelix_config::MemorySearchMergeStrategy::Rrf => "rrf",
                        chelix_config::MemorySearchMergeStrategy::Linear => "linear",
                    },
                );
                let style_value = parse_memory_style(style)?;
                let agent_write_mode_value = parse_agent_memory_write_mode(agent_write_mode)?;
                let user_profile_write_mode_value =
                    parse_user_profile_write_mode(user_profile_write_mode)?;
                let citations_value = parse_memory_citations_mode(citations)?;
                let search_merge_strategy_value =
                    parse_memory_search_merge_strategy(search_merge_strategy)?;
                let disable_rag = params.disable_rag;
                let prompt_memory_mode = params.prompt_memory_mode.as_deref().unwrap_or(
                    match current_chat.prompt_memory_mode {
                        chelix_config::PromptMemoryMode::LiveReload => "live-reload",
                        chelix_config::PromptMemoryMode::FrozenAtSessionStart => {
                            "frozen-at-session-start"
                        },
                    },
                );
                let prompt_memory_mode_value = parse_prompt_memory_mode(prompt_memory_mode)?;
                let enable_prefetch = params
                    .enable_prefetch
                    .unwrap_or(current_memory.enable_prefetch);
                let prefetch_limit = params
                    .prefetch_limit
                    .map(|v| v as usize)
                    .unwrap_or(current_memory.prefetch_limit);
                let enable_self_improvement = params
                    .enable_self_improvement
                    .unwrap_or(current_config.skills.enable_self_improvement);
                let explicit_clear = params.url.as_ref().is_some_and(|url| url.trim().is_empty())
                    && matches!(params.dimensions, Some(None));
                let mut next_memory = current_memory.clone();
                if explicit_clear {
                    next_memory.url = None;
                    next_memory.api_key = None;
                    next_memory.dimensions = None;
                } else {
                    if let Some(url) = params.url.clone() {
                        next_memory.url = if url.trim().is_empty() {
                            None
                        } else {
                            Some(url)
                        };
                    }
                    if let Some(dimensions) = params.dimensions {
                        next_memory.dimensions = dimensions;
                    }
                    if let Some(api_key) = params.api_key.clone() {
                        next_memory.api_key = if api_key.is_empty() {
                            None
                        } else {
                            Some(secrecy::SecretString::from(api_key))
                        };
                    }
                }
                if let Err(message) = next_memory.embedding_fields_complete() {
                    return Err(ErrorShape::new(error_codes::INVALID_REQUEST, message));
                }
                let response_url = next_memory.url.clone();
                let response_dimensions = next_memory.dimensions;
                let api_key_configured = next_memory.api_key.is_some();
                let effective_disable_rag = configuration
                    .update(move |cfg| {
                        cfg.memory.style = style_value;
                        cfg.memory.agent_write_mode = agent_write_mode_value;
                        cfg.memory.user_profile_write_mode = user_profile_write_mode_value;
                        cfg.memory.url = next_memory.url;
                        cfg.memory.api_key = next_memory.api_key;
                        cfg.memory.dimensions = next_memory.dimensions;
                        cfg.memory.citations = citations_value;
                        cfg.memory.llm_reranking = llm_reranking;
                        cfg.memory.search_merge_strategy = search_merge_strategy_value;
                        if let Some(value) = disable_rag {
                            cfg.memory.disable_rag = value;
                        }
                        cfg.memory.enable_prefetch = enable_prefetch;
                        cfg.memory.prefetch_limit = prefetch_limit;
                        cfg.skills.enable_self_improvement = enable_self_improvement;
                        cfg.chat.prompt_memory_mode = prompt_memory_mode_value;
                        Ok(cfg.memory.disable_rag)
                    })
                    .await
                    .map_err(ServiceError::message)?;

                Ok(serde_json::json!({
                    "style": style,
                    "agent_write_mode": agent_write_mode,
                    "user_profile_write_mode": user_profile_write_mode,
                    "url": response_url,
                    "dimensions": response_dimensions,
                    "api_key_configured": api_key_configured,
                    "citations": citations,
                    "disable_rag": effective_disable_rag,
                    "llm_reranking": llm_reranking,
                    "search_merge_strategy": search_merge_strategy,
                    "prompt_memory_mode": prompt_memory_mode,
                    "enable_prefetch": enable_prefetch,
                    "prefetch_limit": prefetch_limit,
                    "enable_self_improvement": enable_self_improvement,
                }))
            })
        }),
    );

    // ── Hooks methods ────────────────────────────────────────────────

    // hooks.list — return discovered hooks with live stats.
    reg.register(
        "hooks.list",
        Box::new(|ctx| {
            Box::pin(async move {
                let inner = ctx.state.inner.read().await;
                let mut list = inner.discovered_hooks.clone();

                // Enrich with live stats from the registry.
                if let Some(ref registry) = inner.hook_registry {
                    for hook in &mut list {
                        if let Some(stats) = registry.handler_stats(&hook.name) {
                            let calls = stats.call_count.load(std::sync::atomic::Ordering::Relaxed);
                            let failures = stats
                                .failure_count
                                .load(std::sync::atomic::Ordering::Relaxed);
                            let total_us = stats
                                .total_latency_us
                                .load(std::sync::atomic::Ordering::Relaxed);
                            hook.call_count = calls;
                            hook.failure_count = failures;
                            hook.avg_latency_ms = total_us.checked_div(calls).unwrap_or(0) / 1000;
                        }
                    }
                }

                Ok(serde_json::json!({ "hooks": list }))
            })
        }),
    );

    // hooks.enable — re-enable a previously disabled hook.
    reg.register(
        "hooks.enable",
        Box::new(|ctx| {
            Box::pin(async move {
                let name = ctx
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ErrorShape::new(error_codes::INVALID_REQUEST, "missing name"))?;

                ctx.state.inner.write().await.disabled_hooks.remove(name);

                // Persist disabled hooks list.
                persist_disabled_hooks(&ctx.state).await;

                // Rebuild hooks.
                reload_hooks(&ctx.state).await?;

                Ok(serde_json::json!({ "ok": true }))
            })
        }),
    );

    // hooks.disable — disable a hook without removing its files.
    reg.register(
        "hooks.disable",
        Box::new(|ctx| {
            Box::pin(async move {
                let name = ctx
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ErrorShape::new(error_codes::INVALID_REQUEST, "missing name"))?;

                ctx.state
                    .inner
                    .write()
                    .await
                    .disabled_hooks
                    .insert(name.to_string());

                // Persist disabled hooks list.
                persist_disabled_hooks(&ctx.state).await;

                // Rebuild hooks.
                reload_hooks(&ctx.state).await?;

                Ok(serde_json::json!({ "ok": true }))
            })
        }),
    );

    // hooks.save — write HOOK.md content back to disk.
    reg.register(
        "hooks.save",
        Box::new(|ctx| {
            Box::pin(async move {
                let name = ctx
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ErrorShape::new(error_codes::INVALID_REQUEST, "missing name"))?;
                let content = ctx
                    .params
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ErrorShape::new(error_codes::INVALID_REQUEST, "missing content")
                    })?;

                // Find the hook's source path.
                let source_path = {
                    let inner = ctx.state.inner.read().await;
                    inner
                        .discovered_hooks
                        .iter()
                        .find(|h| h.name == name)
                        .map(|h| h.source_path.clone())
                };

                let source_path = source_path.ok_or_else(|| {
                    ErrorShape::new(error_codes::INVALID_REQUEST, "hook not found")
                })?;

                // Write the content to HOOK.md.
                let hook_md_path = PathBuf::from(&source_path).join("HOOK.md");
                std::fs::write(&hook_md_path, content).map_err(|e| {
                    ErrorShape::new(
                        error_codes::UNAVAILABLE,
                        format!("failed to write HOOK.md: {e}"),
                    )
                })?;

                // Reload hooks to pick up the changes.
                reload_hooks(&ctx.state).await?;

                Ok(serde_json::json!({ "ok": true }))
            })
        }),
    );

    // hooks.reload — re-run discovery and rebuild the registry.
    reg.register(
        "hooks.reload",
        Box::new(|ctx| {
            Box::pin(async move {
                reload_hooks(&ctx.state).await?;
                Ok(serde_json::json!({ "ok": true }))
            })
        }),
    );

    // ── Logs ────────────────────────────────────────────────────────────────

    reg.register(
        "logs.tail",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .logs
                    .tail(ctx.params)
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );

    reg.register(
        "logs.list",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .logs
                    .list(ctx.params)
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );

    reg.register(
        "logs.status",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .logs
                    .status()
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );

    reg.register(
        "logs.ack",
        Box::new(|ctx| {
            Box::pin(async move {
                ctx.state
                    .services
                    .logs
                    .ack()
                    .await
                    .map_err(ErrorShape::from)
            })
        }),
    );
}
