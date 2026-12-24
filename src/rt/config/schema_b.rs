use super::schema_a::*;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerConfig {
    #[serde(default = "server_ttl_default")]
    pub session_ttl_days: Option<i64>,
    #[serde(default = "server_ipc_timeout_default")]
    pub ipc_stream_timeout: i64,
    #[serde(default = "server_keepalive_default")]
    pub keepalive_interval: i64,
    #[serde(default = "server_liveness_default")]
    pub runner_liveness_timeout: i64,
    /// Not used: chats in different threads always run side by side. Kept for v1's config.json.
    #[serde(default = "server_chat_concurrency_default")]
    pub chat_max_concurrency: i64,
    #[serde(default = "server_startup_default")]
    pub anima_startup_ready_timeout: i64,
    #[serde(default = "server_stop_timeout_default")]
    pub anima_stop_timeout: f64,
    #[serde(default = "server_restart_drain_default")]
    pub restart_drain_timeout_seconds: i64,
    #[serde(default = "server_health_warmup_default")]
    pub health_check_warmup_seconds: i64,
    #[serde(default = "server_runner_warmup_default")]
    pub runner_warmup_seconds: i64,
    #[serde(default = "server_spawn_timeout_default")]
    pub spawn_timeout: i64,
    #[serde(default = "server_respawn_retries_default")]
    pub supervisor_respawn_max_retries: i64,
    #[serde(default = "server_respawn_interval_default")]
    pub supervisor_respawn_retry_interval_seconds: f64,
    #[serde(default = "server_respawn_backoff_default")]
    pub supervisor_respawn_backoff_max_seconds: f64,
    #[serde(default = "default_true")]
    pub stream_checkpoint_enabled: bool,
    #[serde(default = "server_stream_retry_max_default")]
    pub stream_retry_max: i64,
    #[serde(default = "server_stream_retry_delay_default")]
    pub stream_retry_delay_s: f64,
    #[serde(default = "server_llm_retries_default")]
    pub llm_num_retries: i64,
    #[serde(default)]
    pub ollama_keep_alive: String,
    #[serde(default)]
    pub ollama_total_timeout: i64,
    #[serde(default = "MediaProxyConfig::default")]
    pub media_proxy: MediaProxyConfig,
    #[serde(default)]
    pub base_path: String,
    #[serde(default = "server_auth_default")]
    pub internal_api_auth: String,
}
fn server_ttl_default() -> Option<i64> {
    Some(90)
}
fn server_ipc_timeout_default() -> i64 {
    60
}
fn server_keepalive_default() -> i64 {
    30
}
fn server_liveness_default() -> i64 {
    900
}
fn server_chat_concurrency_default() -> i64 {
    1
}
fn server_startup_default() -> i64 {
    120
}
fn server_stop_timeout_default() -> f64 {
    60.0
}
fn server_restart_drain_default() -> i64 {
    600
}
fn server_health_warmup_default() -> i64 {
    300
}
fn server_runner_warmup_default() -> i64 {
    180
}
fn server_spawn_timeout_default() -> i64 {
    300
}
fn server_respawn_retries_default() -> i64 {
    3
}
fn server_respawn_interval_default() -> f64 {
    30.0
}
fn server_respawn_backoff_default() -> f64 {
    1800.0
}
fn server_stream_retry_max_default() -> i64 {
    3
}
fn server_stream_retry_delay_default() -> f64 {
    5.0
}
fn server_llm_retries_default() -> i64 {
    3
}
fn server_auth_default() -> String {
    "enforce".to_string()
}
impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            session_ttl_days: server_ttl_default(),
            ipc_stream_timeout: server_ipc_timeout_default(),
            keepalive_interval: server_keepalive_default(),
            runner_liveness_timeout: server_liveness_default(),
            chat_max_concurrency: server_chat_concurrency_default(),
            anima_startup_ready_timeout: server_startup_default(),
            anima_stop_timeout: server_stop_timeout_default(),
            restart_drain_timeout_seconds: server_restart_drain_default(),
            health_check_warmup_seconds: server_health_warmup_default(),
            runner_warmup_seconds: server_runner_warmup_default(),
            spawn_timeout: server_spawn_timeout_default(),
            supervisor_respawn_max_retries: server_respawn_retries_default(),
            supervisor_respawn_retry_interval_seconds: server_respawn_interval_default(),
            supervisor_respawn_backoff_max_seconds: server_respawn_backoff_default(),
            stream_checkpoint_enabled: true,
            stream_retry_max: server_stream_retry_max_default(),
            stream_retry_delay_s: server_stream_retry_delay_default(),
            llm_num_retries: server_llm_retries_default(),
            ollama_keep_alive: String::new(),
            ollama_total_timeout: 0,
            media_proxy: MediaProxyConfig::default(),
            base_path: String::new(),
            internal_api_auth: server_auth_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LlmRateGuardConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "llm_block_default")]
    pub default_block_seconds: i64,
    #[serde(default = "llm_max_block_default")]
    pub max_block_seconds: i64,
    #[serde(default = "llm_quota_block_default")]
    pub quota_block_seconds: i64,
    #[serde(default = "llm_max_quota_block_default")]
    pub max_quota_block_seconds: i64,
}
fn llm_block_default() -> i64 {
    60
}
fn llm_max_block_default() -> i64 {
    600
}
fn llm_quota_block_default() -> i64 {
    1800
}
fn llm_max_quota_block_default() -> i64 {
    14400
}
impl Default for LlmRateGuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            default_block_seconds: llm_block_default(),
            max_block_seconds: llm_max_block_default(),
            quota_block_seconds: llm_quota_block_default(),
            max_quota_block_seconds: llm_max_quota_block_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpConfig {
    #[serde(default = "default_true")]
    pub trigger_scoped_tools: bool,
}
impl Default for McpConfig {
    fn default() -> Self {
        Self {
            trigger_scoped_tools: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BackgroundToolConfig {
    #[serde(default = "background_threshold_default")]
    pub threshold_s: i64,
}
fn background_threshold_default() -> i64 {
    30
}
impl Default for BackgroundToolConfig {
    fn default() -> Self {
        Self {
            threshold_s: background_threshold_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BackgroundTaskConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "background_drain_default")]
    pub shutdown_drain_seconds: f64,
    #[serde(default = "background_eligible_default")]
    pub eligible_tools: IndexMap<String, BackgroundToolConfig>,
    #[serde(default = "background_retention_default")]
    pub result_memory_retention_minutes: i64,
    #[serde(default = "background_max_completed_default")]
    pub max_completed_tasks_in_memory: i64,
    #[serde(default = "background_pool_default")]
    pub worker_pool_size: i64,
}
fn background_drain_default() -> f64 {
    600.0
}
fn background_eligible_default() -> IndexMap<String, BackgroundToolConfig> {
    let mut map = IndexMap::new();
    for name in [
        "generate_character_assets",
        "generate_fullbody",
        "generate_bustup",
        "generate_icon",
        "generate_chibi",
        "generate_3d_model",
        "generate_rigged_model",
        "generate_animations",
    ] {
        map.insert(name.to_string(), BackgroundToolConfig { threshold_s: 30 });
    }
    for name in ["local_llm", "run_command"] {
        map.insert(name.to_string(), BackgroundToolConfig { threshold_s: 60 });
    }
    map
}
fn background_retention_default() -> i64 {
    60
}
fn background_max_completed_default() -> i64 {
    200
}
fn background_pool_default() -> i64 {
    1
}
impl Default for BackgroundTaskConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            shutdown_drain_seconds: background_drain_default(),
            eligible_tools: background_eligible_default(),
            result_memory_retention_minutes: background_retention_default(),
            max_completed_tasks_in_memory: background_max_completed_default(),
            worker_pool_size: background_pool_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActivityLogConfig {
    #[serde(default = "default_true")]
    pub rotation_enabled: bool,
    #[serde(default = "activity_log_mode_default")]
    pub rotation_mode: String,
    #[serde(default = "activity_log_max_size_default")]
    pub max_size_mb: i64,
    #[serde(default = "activity_log_max_file_default")]
    pub max_file_size_mb: i64,
    #[serde(default = "activity_log_max_age_default")]
    pub max_age_days: i64,
    #[serde(default = "activity_log_time_default")]
    pub rotation_time: String,
}
fn activity_log_mode_default() -> String {
    "size".to_string()
}
fn activity_log_max_size_default() -> i64 {
    1024
}
fn activity_log_max_file_default() -> i64 {
    100
}
fn activity_log_max_age_default() -> i64 {
    7
}
fn activity_log_time_default() -> String {
    "05:00".to_string()
}
impl Default for ActivityLogConfig {
    fn default() -> Self {
        Self {
            rotation_enabled: true,
            rotation_mode: activity_log_mode_default(),
            max_size_mb: activity_log_max_size_default(),
            max_file_size_mb: activity_log_max_file_default(),
            max_age_days: activity_log_max_age_default(),
            rotation_time: activity_log_time_default(),
        }
    }
}
