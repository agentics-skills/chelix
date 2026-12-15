use std::collections::HashMap;

use {
    chelix_channels::{
        config_view::ChannelConfigView,
        gating::{DmPolicy, GroupPolicy, MentionMode},
    },
    chelix_common::{ConfigModelOverride, secret_serde},
    secrecy::SecretString,
    serde::{Deserialize, Serialize, ser::SerializeStruct},
};

pub(crate) const DEFAULT_STREAM_PROGRESS_MAX_CHARS: usize = 3500;

/// Per-channel model/reasoning and provider metadata override.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_override: Option<ConfigModelOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

/// Per-user model/reasoning and provider metadata override.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_override: Option<ConfigModelOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

/// How streaming responses are delivered.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreamMode {
    /// Edit a placeholder message in place as tokens arrive.
    #[default]
    EditInPlace,
    /// No streaming — send the final response as a single message.
    Off,
}

/// Configuration for a single Telegram bot account.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelegramAccountConfig {
    /// Bot token from @BotFather.
    #[serde(serialize_with = "secret_serde::serialize_secret")]
    pub token: SecretString,

    /// DM access policy.
    pub dm_policy: DmPolicy,

    /// Group access policy.
    pub group_policy: GroupPolicy,

    /// Mention activation mode for groups.
    pub mention_mode: MentionMode,

    /// User/peer allowlist for DMs.
    pub allowlist: Vec<String>,

    /// Group/chat ID allowlist.
    pub group_allowlist: Vec<String>,

    /// How streaming responses are delivered.
    pub stream_mode: StreamMode,

    /// Minimum interval between edit-in-place updates (ms).
    pub edit_throttle_ms: u64,

    /// Send a short non-silent message when edit-in-place streaming finishes.
    /// This can trigger a reliable "completion" push notification in Telegram.
    pub stream_notify_on_complete: bool,

    /// Minimum number of characters to accumulate before sending the first
    /// streamed message. Helps avoid early push notifications with tiny drafts.
    pub stream_min_initial_chars: usize,

    /// Maximum number of recent progress characters to show in the temporary
    /// progress message. Older progress is discarded from the visible tail.
    pub stream_progress_max_chars: usize,

    /// Default canonical model/reasoning override for this bot's sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_override: Option<ConfigModelOverride>,

    /// Provider name associated with `model_override` (e.g. "openrouter").
    /// Stored alongside the model ID for display and debugging; the registry
    /// resolves the provider from the model ID at runtime.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,

    /// Default agent ID for this bot's sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,

    /// Enable OTP self-approval for non-allowlisted DM users (default: true).
    pub otp_self_approval: bool,

    /// Cooldown in seconds after 3 failed OTP attempts (default: 300).
    pub otp_cooldown_secs: u64,

    /// Send bot responses as Telegram replies to the user's message.
    /// When false (default), responses are sent as standalone messages.
    pub reply_to_message: bool,

    /// Per-channel model/provider overrides (chat_id -> override).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub channel_overrides: HashMap<String, ChannelOverride>,

    /// Per-user model/provider overrides (user_id -> override).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub user_overrides: HashMap<String, UserOverride>,
}

impl std::fmt::Debug for TelegramAccountConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramAccountConfig")
            .field("token", &"[REDACTED]")
            .field("dm_policy", &self.dm_policy)
            .field("group_policy", &self.group_policy)
            .field("channel_overrides", &self.channel_overrides)
            .field("user_overrides", &self.user_overrides)
            .finish_non_exhaustive()
    }
}

/// Wrapper that serializes secret fields as `"[REDACTED]"` for API responses.
pub struct RedactedConfig<'a>(pub &'a TelegramAccountConfig);

impl Serialize for RedactedConfig<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let c = self.0;
        let mut count = 14; // always-present fields
        count += c.model_override.is_some() as usize;
        count += c.model_provider.is_some() as usize;
        count += c.agent_id.is_some() as usize;
        count += !c.channel_overrides.is_empty() as usize;
        count += !c.user_overrides.is_empty() as usize;
        let mut s = serializer.serialize_struct("TelegramAccountConfig", count)?;
        s.serialize_field("token", secret_serde::REDACTED)?;
        s.serialize_field("dm_policy", &c.dm_policy)?;
        s.serialize_field("group_policy", &c.group_policy)?;
        s.serialize_field("mention_mode", &c.mention_mode)?;
        s.serialize_field("allowlist", &c.allowlist)?;
        s.serialize_field("group_allowlist", &c.group_allowlist)?;
        s.serialize_field("stream_mode", &c.stream_mode)?;
        s.serialize_field("edit_throttle_ms", &c.edit_throttle_ms)?;
        s.serialize_field("stream_notify_on_complete", &c.stream_notify_on_complete)?;
        s.serialize_field("stream_min_initial_chars", &c.stream_min_initial_chars)?;
        s.serialize_field("stream_progress_max_chars", &c.stream_progress_max_chars)?;
        if c.model_override.is_some() {
            s.serialize_field("model_override", &c.model_override)?;
        }
        if c.model_provider.is_some() {
            s.serialize_field("model_provider", &c.model_provider)?;
        }
        if c.agent_id.is_some() {
            s.serialize_field("agent_id", &c.agent_id)?;
        }
        s.serialize_field("otp_self_approval", &c.otp_self_approval)?;
        s.serialize_field("otp_cooldown_secs", &c.otp_cooldown_secs)?;
        s.serialize_field("reply_to_message", &c.reply_to_message)?;
        if !c.channel_overrides.is_empty() {
            s.serialize_field("channel_overrides", &c.channel_overrides)?;
        }
        if !c.user_overrides.is_empty() {
            s.serialize_field("user_overrides", &c.user_overrides)?;
        }
        s.end()
    }
}

impl ChannelConfigView for TelegramAccountConfig {
    fn allowlist(&self) -> &[String] {
        &self.allowlist
    }

    fn group_allowlist(&self) -> &[String] {
        &self.group_allowlist
    }

    fn dm_policy(&self) -> DmPolicy {
        self.dm_policy.clone()
    }

    fn group_policy(&self) -> GroupPolicy {
        self.group_policy.clone()
    }

    fn model_override(&self) -> Option<&ConfigModelOverride> {
        self.model_override.as_ref()
    }

    fn model_provider(&self) -> Option<&str> {
        self.model_provider.as_deref()
    }

    fn agent_id(&self) -> Option<&str> {
        self.agent_id.as_deref()
    }

    fn channel_model_override(&self, channel_id: &str) -> Option<&ConfigModelOverride> {
        self.channel_overrides
            .get(channel_id)
            .and_then(|override_config| override_config.model_override.as_ref())
    }

    fn channel_model_provider(&self, channel_id: &str) -> Option<&str> {
        self.channel_overrides
            .get(channel_id)
            .and_then(|o| o.model_provider.as_deref())
    }

    fn channel_agent_id(&self, channel_id: &str) -> Option<&str> {
        self.channel_overrides
            .get(channel_id)
            .and_then(|o| o.agent_id.as_deref())
    }

    fn user_model_override(&self, user_id: &str) -> Option<&ConfigModelOverride> {
        self.user_overrides
            .get(user_id)
            .and_then(|override_config| override_config.model_override.as_ref())
    }

    fn user_model_provider(&self, user_id: &str) -> Option<&str> {
        self.user_overrides
            .get(user_id)
            .and_then(|o| o.model_provider.as_deref())
    }

    fn user_agent_id(&self, user_id: &str) -> Option<&str> {
        self.user_overrides
            .get(user_id)
            .and_then(|o| o.agent_id.as_deref())
    }
}

impl Default for TelegramAccountConfig {
    fn default() -> Self {
        Self {
            token: SecretString::from(String::new()),
            dm_policy: DmPolicy::default(),
            group_policy: GroupPolicy::default(),
            mention_mode: MentionMode::default(),
            allowlist: Vec::new(),
            group_allowlist: Vec::new(),
            stream_mode: StreamMode::default(),
            edit_throttle_ms: 2000,
            stream_notify_on_complete: false,
            stream_min_initial_chars: 30,
            stream_progress_max_chars: DEFAULT_STREAM_PROGRESS_MAX_CHARS,
            model_override: None,
            model_provider: None,
            agent_id: None,
            otp_self_approval: true,
            otp_cooldown_secs: 300,
            reply_to_message: false,
            channel_overrides: HashMap::new(),
            user_overrides: HashMap::new(),
        }
    }
}

#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret;

    use super::*;

    fn model_override(model: &str, reasoning_effort: &str) -> ConfigModelOverride {
        ConfigModelOverride {
            model: model.to_string(),
            reasoning_effort: reasoning_effort.into(),
        }
    }

    #[test]
    fn default_config() {
        let cfg = TelegramAccountConfig::default();
        assert_eq!(cfg.dm_policy, DmPolicy::Allowlist);
        assert_eq!(cfg.group_policy, GroupPolicy::Open);
        assert_eq!(cfg.mention_mode, MentionMode::Mention);
        assert_eq!(cfg.stream_mode, StreamMode::EditInPlace);
        assert_eq!(cfg.edit_throttle_ms, 2000);
        assert!(!cfg.stream_notify_on_complete);
        assert_eq!(cfg.stream_min_initial_chars, 30);
        assert_eq!(cfg.stream_progress_max_chars, 3500);
    }

    #[test]
    fn deserialize_from_json() {
        let json = r#"{
            "token": "123:ABC",
            "dm_policy": "allowlist",
            "stream_mode": "off",
            "stream_notify_on_complete": true,
            "stream_min_initial_chars": 42,
            "stream_progress_max_chars": 1234,
            "allowlist": ["user1", "user2"]
        }"#;
        let cfg: TelegramAccountConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.token.expose_secret(), "123:ABC");
        assert_eq!(cfg.dm_policy, DmPolicy::Allowlist);
        assert_eq!(cfg.stream_mode, StreamMode::Off);
        assert!(cfg.stream_notify_on_complete);
        assert_eq!(cfg.stream_min_initial_chars, 42);
        assert_eq!(cfg.stream_progress_max_chars, 1234);
        assert_eq!(cfg.allowlist, vec!["user1", "user2"]);
        // defaults for unspecified fields
        assert_eq!(cfg.group_policy, GroupPolicy::Open);
    }

    #[test]
    fn default_config_has_empty_overrides() {
        let cfg = TelegramAccountConfig::default();
        assert!(cfg.channel_overrides.is_empty());
        assert!(cfg.user_overrides.is_empty());
    }

    #[test]
    fn resolve_model_override_user_overrides_channel() {
        let mut cfg = TelegramAccountConfig {
            model_override: Some(model_override("default-model", "low")),
            ..Default::default()
        };
        cfg.channel_overrides
            .insert("-100123".into(), ChannelOverride {
                model_override: Some(model_override("channel-model", "medium")),
                ..Default::default()
            });
        cfg.user_overrides.insert("456".into(), UserOverride {
            model_override: Some(model_override("user-model", "high")),
            ..Default::default()
        });

        assert_eq!(
            cfg.resolve_model_override("-100123", "456"),
            Some(&model_override("user-model", "high"))
        );
        assert_eq!(
            cfg.resolve_model_override("-100123", "999"),
            Some(&model_override("channel-model", "medium"))
        );
        assert_eq!(
            cfg.resolve_model_override("-100999", "999"),
            Some(&model_override("default-model", "low"))
        );
    }

    #[test]
    fn resolve_agent_user_overrides_channel() {
        let mut cfg = TelegramAccountConfig {
            agent_id: Some("default-agent".into()),
            ..Default::default()
        };
        cfg.channel_overrides
            .insert("-100123".into(), ChannelOverride {
                agent_id: Some("channel-agent".into()),
                ..Default::default()
            });
        cfg.user_overrides.insert("456".into(), UserOverride {
            agent_id: Some("user-agent".into()),
            ..Default::default()
        });

        assert_eq!(cfg.resolve_agent_id("-100123", "456"), Some("user-agent"));
        assert_eq!(
            cfg.resolve_agent_id("-100123", "999"),
            Some("channel-agent")
        );
        assert_eq!(
            cfg.resolve_agent_id("-100999", "999"),
            Some("default-agent")
        );
    }

    #[test]
    fn overrides_round_trip() {
        let json = serde_json::json!({
            "token": "123:ABC",
            "channel_overrides": {
                "-100123": {
                    "model_override": { "model": "gpt-4", "reasoning_effort": "low" },
                    "agent_id": "group-agent"
                }
            },
            "user_overrides": {
                "456": {
                    "model_override": {
                        "model": "anthropic::claude-sonnet-4",
                        "reasoning_effort": "high"
                    },
                    "model_provider": "openrouter",
                    "agent_id": "user-agent"
                }
            }
        });
        let cfg: TelegramAccountConfig = serde_json::from_value(json).unwrap();
        assert_eq!(
            cfg.channel_model_override("-100123"),
            Some(&model_override("gpt-4", "low"))
        );
        assert!(cfg.channel_model_provider("-100123").is_none());
        assert_eq!(cfg.channel_agent_id("-100123"), Some("group-agent"));
        assert_eq!(
            cfg.user_model_override("456"),
            Some(&model_override("anthropic::claude-sonnet-4", "high"))
        );
        assert_eq!(cfg.user_model_provider("456"), Some("openrouter"));
        assert_eq!(cfg.user_agent_id("456"), Some("user-agent"));

        let value = serde_json::to_value(&cfg).unwrap();
        let cfg2: TelegramAccountConfig = serde_json::from_value(value).unwrap();
        assert_eq!(
            cfg2.channel_model_override("-100123"),
            Some(&model_override("gpt-4", "low"))
        );
        assert_eq!(
            cfg2.user_model_override("456"),
            Some(&model_override("anthropic::claude-sonnet-4", "high"))
        );
        assert_eq!(cfg2.channel_agent_id("-100123"), Some("group-agent"));
        assert_eq!(cfg2.user_agent_id("456"), Some("user-agent"));
    }

    #[test]
    fn redacted_hides_token() {
        let cfg = TelegramAccountConfig {
            token: SecretString::from("123:ABC"),
            model_override: Some(model_override("openai::gpt-4o", "low")),
            agent_id: Some("research".into()),
            ..Default::default()
        };
        let redacted = serde_json::to_value(RedactedConfig(&cfg)).unwrap();
        assert_eq!(redacted["token"], "[REDACTED]");
        assert_eq!(redacted["model_override"]["model"], "openai::gpt-4o");
        assert_eq!(redacted["agent_id"], "research");
        assert_eq!(
            redacted["stream_mode"],
            serde_json::to_value(&cfg.stream_mode).unwrap()
        );
        assert_eq!(redacted["stream_progress_max_chars"], 3500);

        // Storage path still exposes the token
        let storage = serde_json::to_value(&cfg).unwrap();
        assert_eq!(storage["token"], "123:ABC");
    }

    #[test]
    fn serialize_roundtrip() {
        let cfg = TelegramAccountConfig {
            token: SecretString::from("tok"),
            dm_policy: DmPolicy::Disabled,
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let cfg2: TelegramAccountConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg2.dm_policy, DmPolicy::Disabled);
        assert_eq!(cfg2.token.expose_secret(), "tok");
    }
}
