use super::schema_a::default_true;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HousekeepingConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "housekeeping_time_default")]
    pub run_time: String,
    #[serde(default = "hk_prompt_log_default")]
    pub prompt_log_retention_days: i64,
    #[serde(default = "hk_daemon_max_default")]
    pub daemon_log_max_size_mb: i64,
    #[serde(default = "hk_daemon_keep_default")]
    pub daemon_log_keep_generations: i64,
    #[serde(default = "hk_anima_log_retention_default")]
    pub anima_log_retention_days: i64,
    #[serde(default = "hk_anima_log_size_default")]
    pub anima_log_total_max_size_mb: i64,
    #[serde(default = "hk_frontend_backup_default")]
    pub frontend_log_backup_count: i64,
    #[serde(default = "hk_cron_log_default")]
    pub cron_log_retention_days: i64,
    #[serde(default = "hk_shortterm_default")]
    pub shortterm_retention_days: i64,
    #[serde(default = "hk_shortterm_archive_default")]
    pub shortterm_archive_retention_days: i64,
    #[serde(default = "hk_thread_gc_default")]
    pub shortterm_thread_gc_days: i64,
    #[serde(default = "hk_curator_default")]
    pub curator_report_retention_days: i64,
    #[serde(default = "hk_task_results_default")]
    pub task_results_retention_days: i64,
    #[serde(default = "hk_tmp_default")]
    pub tmp_retention_days: i64,
    #[serde(default = "hk_backup_default")]
    pub backup_retention_days: i64,
    #[serde(default = "hk_codex_log_default")]
    pub codex_log_max_size_mb: i64,
    #[serde(default = "hk_codex_tmp_default")]
    pub codex_tmp_retention_hours: i64,
    #[serde(default = "hk_codex_sessions_default")]
    pub codex_sessions_retention_days: i64,
    #[serde(default = "hk_scratch_default")]
    pub anima_scratch_retention_hours: i64,
    #[serde(default = "hk_worktrees_default")]
    pub shared_worktrees_idle_hours: i64,
    #[serde(default = "default_true")]
    pub workspace_sweep_enabled: bool,
    #[serde(default = "hk_gitdirs_default")]
    pub anima_tmp_gitdirs_retention_days: i64,
    #[serde(default = "hk_local_log_default")]
    pub anima_local_log_retention_days: i64,
    #[serde(default = "hk_pending_default")]
    pub pending_processing_stale_hours: i64,
    #[serde(default = "hk_bg_running_default")]
    pub background_running_stale_hours: i64,
    #[serde(default = "hk_current_state_default")]
    pub current_state_stale_hours: i64,
    #[serde(default = "hk_suppressed_max_default")]
    pub suppressed_messages_max_size_mb: i64,
    #[serde(default = "hk_suppressed_keep_default")]
    pub suppressed_messages_keep_generations: i64,
    #[serde(default = "hk_sdk_max_default")]
    pub sdk_bash_injection_max_size_mb: i64,
    #[serde(default = "hk_archive_superseded_default")]
    pub archive_superseded_retention_days: i64,
    #[serde(default = "hk_archive_keep_default")]
    pub archive_versions_keep_per_file: i64,
}
fn housekeeping_time_default() -> String {
    "05:30".to_string()
}
fn hk_prompt_log_default() -> i64 {
    3
}
fn hk_daemon_max_default() -> i64 {
    50
}
fn hk_daemon_keep_default() -> i64 {
    5
}
fn hk_anima_log_retention_default() -> i64 {
    30
}
fn hk_anima_log_size_default() -> i64 {
    200
}
fn hk_frontend_backup_default() -> i64 {
    7
}
fn hk_cron_log_default() -> i64 {
    14
}
fn hk_shortterm_default() -> i64 {
    7
}
fn hk_shortterm_archive_default() -> i64 {
    30
}
fn hk_thread_gc_default() -> i64 {
    30
}
fn hk_curator_default() -> i64 {
    30
}
fn hk_task_results_default() -> i64 {
    7
}
fn hk_tmp_default() -> i64 {
    14
}
fn hk_backup_default() -> i64 {
    90
}
fn hk_codex_log_default() -> i64 {
    200
}
fn hk_codex_tmp_default() -> i64 {
    12
}
fn hk_codex_sessions_default() -> i64 {
    7
}
fn hk_scratch_default() -> i64 {
    24
}
fn hk_worktrees_default() -> i64 {
    24
}
fn hk_gitdirs_default() -> i64 {
    14
}
fn hk_local_log_default() -> i64 {
    30
}
fn hk_pending_default() -> i64 {
    24
}
fn hk_bg_running_default() -> i64 {
    48
}
fn hk_current_state_default() -> i64 {
    24
}
fn hk_suppressed_max_default() -> i64 {
    10
}
fn hk_suppressed_keep_default() -> i64 {
    5
}
fn hk_sdk_max_default() -> i64 {
    10
}
fn hk_archive_superseded_default() -> i64 {
    7
}
fn hk_archive_keep_default() -> i64 {
    5
}
impl Default for HousekeepingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            run_time: housekeeping_time_default(),
            prompt_log_retention_days: hk_prompt_log_default(),
            daemon_log_max_size_mb: hk_daemon_max_default(),
            daemon_log_keep_generations: hk_daemon_keep_default(),
            anima_log_retention_days: hk_anima_log_retention_default(),
            anima_log_total_max_size_mb: hk_anima_log_size_default(),
            frontend_log_backup_count: hk_frontend_backup_default(),
            cron_log_retention_days: hk_cron_log_default(),
            shortterm_retention_days: hk_shortterm_default(),
            shortterm_archive_retention_days: hk_shortterm_archive_default(),
            shortterm_thread_gc_days: hk_thread_gc_default(),
            curator_report_retention_days: hk_curator_default(),
            task_results_retention_days: hk_task_results_default(),
            tmp_retention_days: hk_tmp_default(),
            backup_retention_days: hk_backup_default(),
            codex_log_max_size_mb: hk_codex_log_default(),
            codex_tmp_retention_hours: hk_codex_tmp_default(),
            codex_sessions_retention_days: hk_codex_sessions_default(),
            anima_scratch_retention_hours: hk_scratch_default(),
            shared_worktrees_idle_hours: hk_worktrees_default(),
            workspace_sweep_enabled: true,
            anima_tmp_gitdirs_retention_days: hk_gitdirs_default(),
            anima_local_log_retention_days: hk_local_log_default(),
            pending_processing_stale_hours: hk_pending_default(),
            background_running_stale_hours: hk_bg_running_default(),
            current_state_stale_hours: hk_current_state_default(),
            suppressed_messages_max_size_mb: hk_suppressed_max_default(),
            suppressed_messages_keep_generations: hk_suppressed_keep_default(),
            sdk_bash_injection_max_size_mb: hk_sdk_max_default(),
            archive_superseded_retention_days: hk_archive_superseded_default(),
            archive_versions_keep_per_file: hk_archive_keep_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InboxConfig {
    #[serde(default = "inbox_quiet_default")]
    pub inbox_quiet_seconds: f64,
    #[serde(default = "inbox_quiet_max_default")]
    pub inbox_quiet_max_wait_seconds: f64,
    #[serde(default = "inbox_ttl_default")]
    pub ttl_hours: f64,
    #[serde(default = "inbox_expired_default")]
    pub expired_retention_days: i64,
    #[serde(default = "inbox_processed_default")]
    pub processed_retention_days: i64,
    #[serde(default = "inbox_quarantine_default")]
    pub quarantine_retention_days: i64,
}
fn inbox_quiet_default() -> f64 {
    90.0
}
fn inbox_quiet_max_default() -> f64 {
    300.0
}
fn inbox_ttl_default() -> f64 {
    24.0
}
fn inbox_expired_default() -> i64 {
    7
}
fn inbox_processed_default() -> i64 {
    30
}
fn inbox_quarantine_default() -> i64 {
    30
}
impl Default for InboxConfig {
    fn default() -> Self {
        Self {
            inbox_quiet_seconds: inbox_quiet_default(),
            inbox_quiet_max_wait_seconds: inbox_quiet_max_default(),
            ttl_hours: inbox_ttl_default(),
            expired_retention_days: inbox_expired_default(),
            processed_retention_days: inbox_processed_default(),
            quarantine_retention_days: inbox_quarantine_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HeartbeatConfig {
    #[serde(default = "hb_interval_default")]
    pub interval_minutes: i64,
    #[serde(default = "hb_state_max_default")]
    pub current_state_max_chars: i64,
    #[serde(default = "hb_state_cleanup_default")]
    pub current_state_cleanup_chars: i64,
    #[serde(default = "hb_md_max_default")]
    pub heartbeat_md_max_bytes: i64,
    #[serde(default = "hb_recent_dialogue_default")]
    pub recent_dialogue_max_age_hours: i64,
    #[serde(default = "hb_soft_timeout_default")]
    pub soft_timeout_seconds: i64,
    #[serde(default)]
    pub hard_timeout_seconds: i64,
    #[serde(default = "hb_cron_suppress_default")]
    pub cron_followup_repeat_suppress_hours: f64,
    #[serde(default = "hb_min_next_wake_default")]
    pub min_next_wake_minutes: i64,
    #[serde(default = "hb_full_profile_timeout_default")]
    pub full_profile_hard_timeout_seconds: i64,
    #[serde(default = "hb_human_messages_default")]
    pub human_messages_per_day: i64,
    #[serde(default = "hb_digest_default")]
    pub digest_max_chars: i64,
    #[serde(default = "default_true")]
    pub initiative_evaluation_enabled: bool,
    #[serde(default = "hb_initiative_time_default")]
    pub initiative_evaluation_time: String,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub enable_read_ack: bool,
    #[serde(default = "default_true")]
    pub delegation_dm_enabled: bool,
    #[serde(default = "hb_resolved_reminder_default")]
    pub resolved_interaction_reminder_hours: i64,
}
fn hb_interval_default() -> i64 {
    30
}
fn hb_state_max_default() -> i64 {
    8000
}
fn hb_state_cleanup_default() -> i64 {
    2000
}
fn hb_md_max_default() -> i64 {
    8000
}
fn hb_recent_dialogue_default() -> i64 {
    6
}
fn hb_soft_timeout_default() -> i64 {
    300
}
fn hb_cron_suppress_default() -> f64 {
    6.0
}
fn hb_min_next_wake_default() -> i64 {
    20
}
fn hb_full_profile_timeout_default() -> i64 {
    900
}
fn hb_human_messages_default() -> i64 {
    2
}
fn hb_digest_default() -> i64 {
    3000
}
fn hb_initiative_time_default() -> String {
    "thu:06:00".to_string()
}
fn hb_resolved_reminder_default() -> i64 {
    48
}
impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            interval_minutes: hb_interval_default(),
            current_state_max_chars: hb_state_max_default(),
            current_state_cleanup_chars: hb_state_cleanup_default(),
            heartbeat_md_max_bytes: hb_md_max_default(),
            recent_dialogue_max_age_hours: hb_recent_dialogue_default(),
            soft_timeout_seconds: hb_soft_timeout_default(),
            hard_timeout_seconds: 0,
            cron_followup_repeat_suppress_hours: hb_cron_suppress_default(),
            min_next_wake_minutes: hb_min_next_wake_default(),
            full_profile_hard_timeout_seconds: hb_full_profile_timeout_default(),
            human_messages_per_day: hb_human_messages_default(),
            digest_max_chars: hb_digest_default(),
            initiative_evaluation_enabled: true,
            initiative_evaluation_time: hb_initiative_time_default(),
            default_model: None,
            enable_read_ack: false,
            delegation_dm_enabled: true,
            resolved_interaction_reminder_hours: hb_resolved_reminder_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PhoneConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "phone_anima_default")]
    pub anima: String,
    #[serde(default)]
    pub public_base_url: String,
    #[serde(default)]
    pub from_number: String,
    #[serde(default)]
    pub owner_numbers: Vec<String>,
    #[serde(default = "phone_from_person_default")]
    pub from_person: String,
    #[serde(default = "phone_thread_default")]
    pub thread_id: String,
    #[serde(default = "phone_pin_vault_default")]
    pub pin_vault_key: String,
    #[serde(default = "phone_sid_default")]
    pub account_sid_vault_key: String,
    #[serde(default = "phone_token_default")]
    pub auth_token_vault_key: String,
    #[serde(default = "phone_alert_attempts_default")]
    pub alert_max_attempts: i64,
    #[serde(default = "phone_alert_interval_default")]
    pub alert_retry_interval_sec: f64,
    #[serde(default = "phone_turn_timeout_default")]
    pub turn_timeout_sec: f64,
    #[serde(default = "phone_silence_default")]
    pub turn_end_silence_ms: i64,
}
fn phone_anima_default() -> String {
    "aoi".to_string()
}
fn phone_from_person_default() -> String {
    "human".to_string()
}
fn phone_thread_default() -> String {
    "phone".to_string()
}
fn phone_pin_vault_default() -> String {
    "AOI_PHONE_PIN".to_string()
}
fn phone_sid_default() -> String {
    "TWILIO_ACCOUNT_SID".to_string()
}
fn phone_token_default() -> String {
    "TWILIO_AUTH_TOKEN".to_string()
}
fn phone_alert_attempts_default() -> i64 {
    3
}
fn phone_alert_interval_default() -> f64 {
    120.0
}
fn phone_turn_timeout_default() -> f64 {
    300.0
}
fn phone_silence_default() -> i64 {
    1200
}
impl Default for PhoneConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            anima: phone_anima_default(),
            public_base_url: String::new(),
            from_number: String::new(),
            owner_numbers: Vec::new(),
            from_person: phone_from_person_default(),
            thread_id: phone_thread_default(),
            pin_vault_key: phone_pin_vault_default(),
            account_sid_vault_key: phone_sid_default(),
            auth_token_vault_key: phone_token_default(),
            alert_max_attempts: phone_alert_attempts_default(),
            alert_retry_interval_sec: phone_alert_interval_default(),
            turn_timeout_sec: phone_turn_timeout_default(),
            turn_end_silence_ms: phone_silence_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoicevoxConfig {
    #[serde(default = "voicevox_url_default")]
    pub base_url: String,
}
fn voicevox_url_default() -> String {
    "http://localhost:50021".to_string()
}
impl Default for VoicevoxConfig {
    fn default() -> Self {
        Self {
            base_url: voicevox_url_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ElevenLabsVoiceConfig {
    #[serde(default = "elevenlabs_env_default")]
    pub api_key_env: String,
    #[serde(default = "elevenlabs_model_default")]
    pub model_id: String,
}
fn elevenlabs_env_default() -> String {
    "ELEVENLABS_API_KEY".to_string()
}
fn elevenlabs_model_default() -> String {
    "eleven_v4_turbo".to_string()
}
impl Default for ElevenLabsVoiceConfig {
    fn default() -> Self {
        Self {
            api_key_env: elevenlabs_env_default(),
            model_id: elevenlabs_model_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StyleBertVits2Config {
    #[serde(default = "style_bert_url_default")]
    pub base_url: String,
}
fn style_bert_url_default() -> String {
    "http://localhost:5000".to_string()
}
impl Default for StyleBertVits2Config {
    fn default() -> Self {
        Self {
            base_url: style_bert_url_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrodoriConfig {
    #[serde(default = "irodori_url_default")]
    pub base_url: String,
}
fn irodori_url_default() -> String {
    "http://localhost:7861".to_string()
}
impl Default for IrodoriConfig {
    fn default() -> Self {
        Self {
            base_url: irodori_url_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GeminiTtsVoiceConfig {
    #[serde(default = "gemini_tts_model_default")]
    pub model: String,
    #[serde(default = "gemini_env_default")]
    pub api_key_env: String,
    #[serde(default = "gemini_vault_default")]
    pub vault_key: String,
    #[serde(default = "gemini_chunk_default")]
    pub chunk_seconds: f64,
}
fn gemini_tts_model_default() -> String {
    "gemini-3.8-flash-tts".to_string()
}
fn gemini_env_default() -> String {
    "GEMINI_API_KEY".to_string()
}
fn gemini_vault_default() -> String {
    "GEMINI_API_KEY".to_string()
}
fn gemini_chunk_default() -> f64 {
    1.0
}
impl Default for GeminiTtsVoiceConfig {
    fn default() -> Self {
        Self {
            model: gemini_tts_model_default(),
            api_key_env: gemini_env_default(),
            vault_key: gemini_vault_default(),
            chunk_seconds: gemini_chunk_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SileroConfig {
    #[serde(default = "silero_url_default")]
    pub base_url: String,
}
fn silero_url_default() -> String {
    "http://localhost:8000".to_string()
}
impl Default for SileroConfig {
    fn default() -> Self {
        Self {
            base_url: silero_url_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoiceConfig {
    #[serde(default = "voice_stt_model_default")]
    pub stt_model: String,
    #[serde(default = "voice_stt_device_default")]
    pub stt_device: String,
    #[serde(default = "voice_stt_compute_default")]
    pub stt_compute_type: String,
    #[serde(default)]
    pub stt_language: Option<String>,
    #[serde(default)]
    pub stt_refine_enabled: bool,
    #[serde(default = "voice_tts_provider_default")]
    pub default_tts_provider: String,
    #[serde(default)]
    pub front_model: Option<String>,
    #[serde(default)]
    pub front_api_base: Option<String>,
    #[serde(default = "default_true")]
    pub proactive_enabled: bool,
    #[serde(default = "voice_proactive_delay_default")]
    pub proactive_initial_delay_sec: f64,
    #[serde(default = "voice_proactive_lead_default")]
    pub proactive_lead_sec: f64,
    #[serde(default)]
    pub notify_delegations_on_web_disconnect: bool,
    #[serde(default = "VoicevoxConfig::default")]
    pub voicevox: VoicevoxConfig,
    #[serde(default = "ElevenLabsVoiceConfig::default")]
    pub elevenlabs: ElevenLabsVoiceConfig,
    #[serde(default = "StyleBertVits2Config::default")]
    pub style_bert_vits2: StyleBertVits2Config,
    #[serde(default = "IrodoriConfig::default")]
    pub irodori: IrodoriConfig,
    #[serde(default = "GeminiTtsVoiceConfig::default")]
    pub gemini: GeminiTtsVoiceConfig,
    #[serde(default = "SileroConfig::default")]
    pub silero: SileroConfig,
}
fn voice_stt_model_default() -> String {
    "large-v3-turbo".to_string()
}
fn voice_stt_device_default() -> String {
    "auto".to_string()
}
fn voice_stt_compute_default() -> String {
    "default".to_string()
}
fn voice_tts_provider_default() -> String {
    "voicevox".to_string()
}
fn voice_proactive_delay_default() -> f64 {
    10.0
}
fn voice_proactive_lead_default() -> f64 {
    5.0
}
impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            stt_model: voice_stt_model_default(),
            stt_device: voice_stt_device_default(),
            stt_compute_type: voice_stt_compute_default(),
            stt_language: None,
            stt_refine_enabled: false,
            default_tts_provider: voice_tts_provider_default(),
            front_model: None,
            front_api_base: None,
            proactive_enabled: true,
            proactive_initial_delay_sec: voice_proactive_delay_default(),
            proactive_lead_sec: voice_proactive_lead_default(),
            notify_delegations_on_web_disconnect: false,
            voicevox: VoicevoxConfig::default(),
            elevenlabs: ElevenLabsVoiceConfig::default(),
            style_bert_vits2: StyleBertVits2Config::default(),
            irodori: IrodoriConfig::default(),
            gemini: GeminiTtsVoiceConfig::default(),
            silero: SileroConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContinuousModeConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(
        default = "continuous_check_interval_default",
        deserialize_with = "clamped_positive_i64"
    )]
    pub check_interval_minutes: i64,
    #[serde(
        default = "continuous_max_active_goals_default",
        deserialize_with = "clamped_positive_i64"
    )]
    pub max_active_goals: i64,
    #[serde(
        default = "continuous_max_turns_without_progress_default",
        deserialize_with = "clamped_positive_i64"
    )]
    pub max_turns_without_progress: i64,
    #[serde(
        default = "continuous_max_revisit_hours_default",
        deserialize_with = "clamped_positive_i64"
    )]
    pub max_revisit_hours: i64,
    #[serde(default)]
    pub allow_model_fallback: bool,
}
fn continuous_check_interval_default() -> i64 {
    60
}
fn continuous_max_active_goals_default() -> i64 {
    1
}
fn continuous_max_turns_without_progress_default() -> i64 {
    3
}
fn continuous_max_revisit_hours_default() -> i64 {
    24
}
/// Positive settings are clamped to at least 1 so a zero or negative value in
/// config cannot stall the runner or disable progress tracking.
fn clamped_positive_i64<'de, D>(deserializer: D) -> std::result::Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    Ok(value.max(1))
}
impl ContinuousModeConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}
impl Default for ContinuousModeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            check_interval_minutes: continuous_check_interval_default(),
            max_active_goals: continuous_max_active_goals_default(),
            max_turns_without_progress: continuous_max_turns_without_progress_default(),
            max_revisit_hours: continuous_max_revisit_hours_default(),
            allow_model_fallback: false,
        }
    }
}
