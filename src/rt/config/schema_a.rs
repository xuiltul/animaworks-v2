use super::DEFAULT_ANIMA_MODEL;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub(super) fn default_model() -> String {
    DEFAULT_ANIMA_MODEL.to_string()
}
pub(super) fn default_true() -> bool {
    true
}

// ── Small section models ────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SystemConfig {
    #[serde(default = "system_mode_default")]
    pub mode: String,
    #[serde(default)]
    pub timezone: String,
}
pub(super) fn system_mode_default() -> String {
    "server".to_string()
}
impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            mode: system_mode_default(),
            timezone: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CredentialConfig {
    #[serde(rename = "type", default = "credential_type_default")]
    pub r#type: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub keys: IndexMap<String, String>,
    #[serde(default)]
    pub base_url: Option<String>,
}
pub(super) fn credential_type_default() -> String {
    "api_key".to_string()
}
impl Default for CredentialConfig {
    fn default() -> Self {
        Self {
            r#type: credential_type_default(),
            api_key: String::new(),
            keys: IndexMap::new(),
            base_url: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AnimaModelConfig {
    #[serde(default)]
    pub supervisor: Option<String>,
    #[serde(default)]
    pub company: Option<String>,
    #[serde(default)]
    pub speciality: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub heartbeat_enabled: Option<bool>,
    #[serde(default)]
    pub token_budget_monthly: Option<i64>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AnimaDefaults {
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default)]
    pub fallback_model: Option<String>,
    #[serde(default)]
    pub fallback_models: Vec<String>,
    #[serde(default)]
    pub background_model: Option<String>,
    #[serde(default)]
    pub background_credential: Option<String>,
    #[serde(default)]
    pub background_thinking_effort: Option<String>,
    #[serde(default)]
    pub voice_thinking_effort: Option<String>,
    #[serde(default = "max_tokens_default")]
    pub max_tokens: i64,
    #[serde(default = "anima_credential_default")]
    pub credential: String,
    #[serde(default = "context_threshold_default")]
    pub context_threshold: f64,
    #[serde(default = "context_ceiling_default")]
    pub context_absolute_ceiling: f64,
    #[serde(default)]
    pub task_compaction_tokens: i64,
    #[serde(default = "task_compaction_max_default")]
    pub task_compaction_max: i64,
    #[serde(default = "max_session_age_default")]
    pub max_session_age_hours: f64,
    #[serde(default = "history_threshold_default")]
    pub conversation_history_threshold: f64,
    #[serde(default)]
    pub execution_mode: Option<String>,
    #[serde(default)]
    pub supervisor: Option<String>,
    #[serde(default)]
    pub speciality: Option<String>,
    #[serde(default)]
    pub extra_mcp_servers: IndexMap<String, Map<String, Value>>,
    #[serde(default)]
    pub thinking: Option<bool>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    /// Effort per model name or pattern; wins over models.json and `thinking_effort`.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub model_thinking_efforts: IndexMap<String, String>,
    #[serde(default)]
    pub mode_s_auth: Option<String>,
    #[serde(default)]
    pub default_workspace: String,
    #[serde(default = "default_true")]
    pub heartbeat_enabled: bool,
    #[serde(default)]
    pub token_budget_monthly: Option<i64>,
}
pub(super) fn max_tokens_default() -> i64 {
    8192
}
pub(super) fn anima_credential_default() -> String {
    "anthropic".to_string()
}
pub(super) fn context_threshold_default() -> f64 {
    0.50
}
pub(super) fn context_ceiling_default() -> f64 {
    0.75
}
pub(super) fn task_compaction_max_default() -> i64 {
    6
}
pub(super) fn max_session_age_default() -> f64 {
    24.0
}
pub(super) fn history_threshold_default() -> f64 {
    0.30
}
impl Default for AnimaDefaults {
    fn default() -> Self {
        Self {
            model: default_model(),
            fallback_model: None,
            fallback_models: Vec::new(),
            background_model: None,
            background_credential: None,
            background_thinking_effort: None,
            voice_thinking_effort: None,
            max_tokens: max_tokens_default(),
            credential: anima_credential_default(),
            context_threshold: context_threshold_default(),
            context_absolute_ceiling: context_ceiling_default(),
            task_compaction_tokens: 0,
            task_compaction_max: task_compaction_max_default(),
            max_session_age_hours: max_session_age_default(),
            conversation_history_threshold: history_threshold_default(),
            execution_mode: None,
            supervisor: None,
            speciality: None,
            extra_mcp_servers: IndexMap::new(),
            thinking: None,
            thinking_effort: None,
            model_thinking_efforts: IndexMap::new(),
            mode_s_auth: None,
            default_workspace: String::new(),
            heartbeat_enabled: true,
            token_budget_monthly: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PromptConfig {
    #[serde(default = "prompt_exclude_default")]
    pub identity_business_exclude_headings: Vec<String>,
    #[serde(default = "prompt_target_default")]
    pub system_prompt_target_tokens: i64,
    #[serde(default = "prompt_ceiling_default")]
    pub system_prompt_ceiling_pct: f64,
}
pub(super) fn prompt_exclude_default() -> Vec<String> {
    vec![
        "外見".to_string(),
        "基本プロフィール".to_string(),
        "Appearance".to_string(),
        "Basic Profile".to_string(),
    ]
}
pub(super) fn prompt_target_default() -> i64 {
    6000
}
pub(super) fn prompt_ceiling_default() -> f64 {
    0.35
}
impl Default for PromptConfig {
    fn default() -> Self {
        Self {
            identity_business_exclude_headings: prompt_exclude_default(),
            system_prompt_target_tokens: prompt_target_default(),
            system_prompt_ceiling_pct: prompt_ceiling_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PrimingConfig {
    #[serde(default = "priming_tokens_default")]
    pub max_tokens: i64,
    #[serde(default = "priming_timeout_default")]
    pub channel_timeout_seconds: f64,
}
pub(super) fn priming_tokens_default() -> i64 {
    2000
}
pub(super) fn priming_timeout_default() -> f64 {
    60.0
}
impl Default for PrimingConfig {
    fn default() -> Self {
        Self {
            max_tokens: priming_tokens_default(),
            channel_timeout_seconds: priming_timeout_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConsolidationConfig {
    #[serde(default)]
    pub curator_auto_apply_enabled: bool,
    #[serde(default = "default_model")]
    pub llm_model: String,
    #[serde(default)]
    pub llm_credential: String,
}
impl Default for ConsolidationConfig {
    fn default() -> Self {
        Self {
            curator_auto_apply_enabled: false,
            llm_model: default_model(),
            llm_credential: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HelperModelFallback {
    pub model: String,
    #[serde(default)]
    pub credential: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HelperModelRole {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub credential: Option<String>,
    #[serde(default)]
    pub fallbacks: Vec<HelperModelFallback>,
    #[serde(default)]
    pub allow_agent_sdk_fallback: bool,
    #[serde(default)]
    pub max_output_tokens: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HelperModelsConfig {
    #[serde(default)]
    pub episode_summary: Option<HelperModelRole>,
    #[serde(default)]
    pub asset_reconcile: Option<HelperModelRole>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NotificationChannelConfig {
    #[serde(rename = "type")]
    pub r#type: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub config: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HumanNotificationConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub channels: Vec<NotificationChannelConfig>,
    #[serde(default = "default_true")]
    pub web_ui: bool,
}
impl Default for HumanNotificationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            channels: Vec::new(),
            web_ui: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct UserAliasConfig {
    #[serde(default)]
    pub slack_user_id: String,
    #[serde(default)]
    pub chatwork_room_id: String,
    #[serde(default)]
    pub discord_user_id: String,
    #[serde(default)]
    pub outbound_dm: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExternalMessagingChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "channel_mode_default")]
    pub mode: String,
    #[serde(default)]
    pub channel_discovery: bool,
    #[serde(default)]
    pub anima_mapping: IndexMap<String, String>,
    #[serde(default)]
    pub default_anima: String,
    #[serde(default)]
    pub app_id_mapping: IndexMap<String, String>,
    #[serde(default)]
    pub auto_response: bool,
    #[serde(default)]
    pub board_mapping: IndexMap<String, String>,
    #[serde(default)]
    pub board_outbound_sync: Vec<String>,
    #[serde(default)]
    pub board_outbound_sync_all: bool,
    #[serde(default)]
    pub guild_id: String,
    #[serde(default)]
    pub channel_members: IndexMap<String, Vec<String>>,
    #[serde(default)]
    pub default_channel_company: String,
}
pub(super) fn channel_mode_default() -> String {
    "socket".to_string()
}
impl Default for ExternalMessagingChannelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: channel_mode_default(),
            channel_discovery: false,
            anima_mapping: IndexMap::new(),
            default_anima: String::new(),
            app_id_mapping: IndexMap::new(),
            auto_response: false,
            board_mapping: IndexMap::new(),
            board_outbound_sync: Vec::new(),
            board_outbound_sync_all: false,
            guild_id: String::new(),
            channel_members: IndexMap::new(),
            default_channel_company: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ZoomRtmsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub default_anima: String,
    #[serde(default)]
    pub meeting_mapping: IndexMap<String, String>,
    #[serde(default = "zoom_chunk_interval_default")]
    pub chunk_interval_seconds: i64,
    #[serde(default = "zoom_chunk_max_chars_default")]
    pub chunk_max_chars: i64,
}
pub(super) fn zoom_chunk_interval_default() -> i64 {
    300
}
pub(super) fn zoom_chunk_max_chars_default() -> i64 {
    4000
}
impl Default for ZoomRtmsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_anima: String::new(),
            meeting_mapping: IndexMap::new(),
            chunk_interval_seconds: zoom_chunk_interval_default(),
            chunk_max_chars: zoom_chunk_max_chars_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GitHubWebhookConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default = "github_dispatcher_anima_default")]
    pub dispatcher_anima: String,
    #[serde(default)]
    pub bot_login: String,
    #[serde(default)]
    pub reviewer_login: String,
    #[serde(default = "github_quiet_seconds_default")]
    pub quiet_seconds: f64,
    #[serde(default = "default_true")]
    pub drop_bot_noise: bool,
}
pub(super) fn github_dispatcher_anima_default() -> String {
    "rin".to_string()
}
pub(super) fn github_quiet_seconds_default() -> f64 {
    180.0
}
impl Default for GitHubWebhookConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            repos: Vec::new(),
            dispatcher_anima: github_dispatcher_anima_default(),
            bot_login: String::new(),
            reviewer_login: String::new(),
            quiet_seconds: github_quiet_seconds_default(),
            drop_bot_noise: default_true(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExternalMessagingConfig {
    #[serde(default = "external_messaging_preferred_default")]
    pub preferred_channel: String,
    #[serde(default)]
    pub user_aliases: IndexMap<String, UserAliasConfig>,
    #[serde(default)]
    pub chat_dm_redirect: bool,
    #[serde(default)]
    pub slack_cloudtrail_observers: IndexMap<String, String>,
    #[serde(default = "ExternalMessagingChannelConfig::default")]
    pub slack: ExternalMessagingChannelConfig,
    #[serde(default = "ExternalMessagingChannelConfig::default")]
    pub chatwork: ExternalMessagingChannelConfig,
    #[serde(default = "ExternalMessagingChannelConfig::default")]
    pub discord: ExternalMessagingChannelConfig,
    #[serde(default = "ZoomRtmsConfig::default")]
    pub zoom: ZoomRtmsConfig,
}
pub(super) fn external_messaging_preferred_default() -> String {
    "slack".to_string()
}
impl Default for ExternalMessagingConfig {
    fn default() -> Self {
        Self {
            preferred_channel: external_messaging_preferred_default(),
            user_aliases: IndexMap::new(),
            chat_dm_redirect: false,
            slack_cloudtrail_observers: IndexMap::new(),
            slack: ExternalMessagingChannelConfig::default(),
            chatwork: ExternalMessagingChannelConfig::default(),
            discord: ExternalMessagingChannelConfig::default(),
            zoom: ZoomRtmsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExternalTasksSourcesConfig {
    #[serde(default = "default_true")]
    pub github: bool,
    #[serde(default = "default_true")]
    pub slack: bool,
    #[serde(default = "default_true")]
    pub chatwork: bool,
    #[serde(default = "default_true")]
    pub gmail: bool,
}
impl Default for ExternalTasksSourcesConfig {
    fn default() -> Self {
        Self {
            github: true,
            slack: true,
            chatwork: true,
            gmail: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExternalTasksConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "external_tasks_interval_default")]
    pub interval_minutes: i64,
    #[serde(default = "ExternalTasksSourcesConfig::default")]
    pub sources: ExternalTasksSourcesConfig,
}
pub(super) fn external_tasks_interval_default() -> i64 {
    5
}
impl Default for ExternalTasksConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_minutes: external_tasks_interval_default(),
            sources: ExternalTasksSourcesConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MediaProxyConfig {
    #[serde(default = "media_mode_default")]
    pub mode: String,
    #[serde(default = "media_allowed_default")]
    pub allowed_domains: Vec<String>,
    #[serde(default = "media_max_bytes_default")]
    pub max_bytes: i64,
    #[serde(default = "media_max_redirects_default")]
    pub max_redirects: i64,
    #[serde(default = "media_timeout_connect_default")]
    pub timeout_connect_s: f64,
    #[serde(default = "media_timeout_read_default")]
    pub timeout_read_s: f64,
    #[serde(default = "media_rate_requests_default")]
    pub rate_limit_requests: i64,
    #[serde(default = "media_rate_window_default")]
    pub rate_limit_window_s: i64,
}
pub(super) fn media_mode_default() -> String {
    "open_with_scan".to_string()
}
pub(super) fn media_allowed_default() -> Vec<String> {
    vec![
        "cdn.search.brave.com".into(),
        "images.unsplash.com".into(),
        "images.pexels.com".into(),
        "upload.wikimedia.org".into(),
    ]
}
pub(super) fn media_max_bytes_default() -> i64 {
    5 * 1024 * 1024
}
pub(super) fn media_max_redirects_default() -> i64 {
    3
}
pub(super) fn media_timeout_connect_default() -> f64 {
    5.0
}
pub(super) fn media_timeout_read_default() -> f64 {
    10.0
}
pub(super) fn media_rate_requests_default() -> i64 {
    30
}
pub(super) fn media_rate_window_default() -> i64 {
    60
}
impl Default for MediaProxyConfig {
    fn default() -> Self {
        Self {
            mode: media_mode_default(),
            allowed_domains: media_allowed_default(),
            max_bytes: media_max_bytes_default(),
            max_redirects: media_max_redirects_default(),
            timeout_connect_s: media_timeout_connect_default(),
            timeout_read_s: media_timeout_read_default(),
            rate_limit_requests: media_rate_requests_default(),
            rate_limit_window_s: media_rate_window_default(),
        }
    }
}
