use super::schema_a::*;
use super::schema_b::*;
use super::schema_c::*;
use super::schema_e::*;
use anyhow::{Result, anyhow};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ActivityScheduleEntry {
    pub start: String,
    pub end: String,
    pub level: i64,
}
#[derive(Deserialize)]
struct ActivityScheduleEntryRaw {
    start: String,
    end: String,
    level: i64,
}
impl TryFrom<ActivityScheduleEntryRaw> for ActivityScheduleEntry {
    type Error = String;
    fn try_from(raw: ActivityScheduleEntryRaw) -> std::result::Result<Self, Self::Error> {
        let time_re = regex::Regex::new(r"^([01]\d|2[0-3]):[0-5]\d$").expect("valid time regex");
        if !time_re.is_match(&raw.start) {
            return Err(format!(
                "Invalid start time: '{}' (expected HH:MM)",
                raw.start
            ));
        }
        if !time_re.is_match(&raw.end) {
            return Err(format!("Invalid end time: '{}' (expected HH:MM)", raw.end));
        }
        if raw.start == raw.end {
            return Err(format!("start and end must differ: {}", raw.start));
        }
        if !(10..=400).contains(&raw.level) {
            return Err(format!("level must be between 10 and 400: {}", raw.level));
        }
        Ok(Self {
            start: raw.start,
            end: raw.end,
            level: raw.level,
        })
    }
}
impl<'de> Deserialize<'de> for ActivityScheduleEntry {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = ActivityScheduleEntryRaw::deserialize(deserializer)?;
        Self::try_from(raw).map_err(serde::de::Error::custom)
    }
}

// ── Root config ─────────────────────────────────────────────────────────────

fn skills_default() -> Value {
    serde_json::from_str(r##"{"promotion":{"success_count_threshold":3,"confidence_threshold":0.8,"failure_count_max":1,"last_used_within_days":180},"cron":{"max_skill_chars":6000,"max_total_chars":12000,"allow_warn_caution":false,"allow_destructive":false,"allow_external_send":false},"external_roots":[{"path":"~/.claude/skills","engine":"claude","trust_level":"trusted","enabled":true},{"path":"~/.codex/skills","engine":"codex","trust_level":"trusted","enabled":true},{"path":"~/.grok/skills","engine":"grok","trust_level":"trusted","enabled":true},{"path":"~/.agents/skills","engine":"agents","trust_level":"trusted","enabled":true}]}"##).expect("valid skills default")
}
fn chatwork_tool_default() -> Value {
    serde_json::from_str(r##"{"grants":{}}"##).expect("valid chatwork_tool default")
}
fn image_gen_default() -> Value {
    serde_json::from_str(r##"{"backend":"api","image_style":"realistic","prefer_codex":true,"style_reference":null,"style_prefix":"","style_suffix":"","negative_prompt_extra":"","vibe_strength":0.6,"vibe_info_extracted":0.8,"enable_3d":true,"pixel_base_sheet":null,"pixel_concurrency":4,"diffusers_text2img_model":"auto","diffusers_img2img_model":"auto","diffusers_text2img_model_realistic":"","diffusers_text2img_model_anime":"","diffusers_device":"auto","diffusers_torch_dtype":"auto","diffusers_local_files_only":true,"diffusers_num_inference_steps":28,"diffusers_img2img_strength":0.55,"ip_adapter_model":"h94/IP-Adapter","ip_adapter_scale":0.6}"##).expect("valid image_gen default")
}
fn interaction_default() -> Value {
    serde_json::from_str(r##"{"default_approver_ids":[],"web_base_url":""}"##)
        .expect("valid interaction default")
}
fn hub_default() -> Value {
    serde_json::from_str(r##"{"enabled":false,"timeline_enabled":false,"company":"","board":"hub","extra_boards":[],"public_hosts":[],"max_posts_per_hour":20,"max_round_trips":4}"##).expect("valid hub default")
}
fn event_export_default() -> Value {
    serde_json::from_str(r##"{"url":null,"headers":{},"event_types":null,"include_token_usage":true,"max_retries":8,"backoff_base_seconds":2.0,"spool_max_mb":64}"##).expect("valid event_export default")
}
fn logging_default() -> Value {
    serde_json::from_str(r##"{"redaction_enabled":true}"##).expect("valid logging default")
}
fn local_llm_default() -> Value {
    serde_json::from_str(r##"{"base_url":"http://127.0.0.1:11434","default_model":"ollama/qwen2.5-coder:14b","credential":"","auto_apply_presets":false,"presets":{"coding":"ollama/qwen2.5-coder:14b","reasoning":"ollama/deepseek-r1:8b","general":"ollama/glm4:9b"},"role_presets":{"engineer":"coding","researcher":"reasoning","manager":"reasoning","writer":"general","ops":"general","general":"general"}}"##).expect("valid local_llm default")
}
fn ui_default() -> Value {
    serde_json::from_str(r##"{"theme":"default","demo_mode":false}"##).expect("valid ui default")
}
fn cli_default() -> Value {
    serde_json::from_str(r##"{"default_anima":""}"##).expect("valid cli default")
}

fn extension_defaults() -> [(&'static str, Value); 10] {
    [
        ("skills", skills_default()),
        ("chatwork_tool", chatwork_tool_default()),
        ("image_gen", image_gen_default()),
        ("interaction", interaction_default()),
        ("hub", hub_default()),
        ("event_export", event_export_default()),
        ("logging", logging_default()),
        ("local_llm", local_llm_default()),
        ("ui", ui_default()),
        ("cli", cli_default()),
    ]
}

fn shape_with_default(value: &mut Value, default: &Value) {
    match (value, default) {
        (Value::Object(map), Value::Object(def)) => {
            let existing = std::mem::take(map);
            let mut shaped = Map::new();
            for (key, def_value) in def {
                let mut merged = existing
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| def_value.clone());
                if existing.contains_key(key) {
                    shape_with_default(&mut merged, def_value);
                }
                shaped.insert(key.clone(), merged);
            }
            for (key, value) in existing {
                if !shaped.contains_key(&key) {
                    shaped.insert(key, value);
                }
            }
            *map = shaped;
        }
        (Value::Array(items), Value::Array(defaults)) => {
            for (index, item) in items.iter_mut().enumerate() {
                if let Some(default) = defaults.get(index) {
                    shape_with_default(item, default);
                }
            }
        }
        _ => {}
    }
}

const TOP_LEVEL_CONFIG_ORDER: &[&str] = &[
    "version",
    "setup_complete",
    "locale",
    "system",
    "credentials",
    "model_modes",
    "model_context_windows",
    "model_max_tokens",
    "anima_defaults",
    "animas",
    "consolidation",
    "helper_models",
    "skills",
    "chatwork_tool",
    "prompt",
    "priming",
    "image_gen",
    "human_notification",
    "interaction",
    "server",
    "hub",
    "llm_rate_guard",
    "mcp",
    "external_messaging",
    "external_tasks",
    "github_webhook",
    "event_export",
    "background_task",
    "activity_log",
    "logging",
    "heartbeat",
    "voice",
    "phone",
    "housekeeping",
    "inbox",
    "continuous_mode",
    "local_llm",
    "workspaces",
    "github_identities",
    "activity_level",
    "activity_schedule",
    "icon_url_template",
    "ui",
    "cli",
    "enclave",
    "enclaves",
];

fn shape_extension_sections(out: &mut Value) {
    let Some(map) = out.as_object_mut() else {
        return;
    };
    for (name, default) in extension_defaults() {
        if let Some(value) = map.get_mut(name) {
            shape_with_default(value, &default);
        } else {
            map.insert(name.to_string(), default);
        }
    }
    if !map.contains_key("icon_url_template") {
        map.insert(
            "icon_url_template".to_string(),
            Value::String(String::new()),
        );
    }
    let existing = std::mem::take(map);
    let mut ordered = Map::new();
    for key in TOP_LEVEL_CONFIG_ORDER {
        if let Some(value) = existing.get(*key) {
            ordered.insert((*key).to_string(), value.clone());
        }
    }
    for (key, value) in existing {
        if !ordered.contains_key(&key) {
            ordered.insert(key, value);
        }
    }
    *map = ordered;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "config_version_default")]
    pub version: i64,
    #[serde(default)]
    pub setup_complete: bool,
    #[serde(default = "locale_default")]
    pub locale: String,
    #[serde(default)]
    pub system: SystemConfig,
    #[serde(default = "credentials_default")]
    pub credentials: IndexMap<String, CredentialConfig>,
    #[serde(default)]
    pub model_modes: IndexMap<String, String>,
    #[serde(default)]
    pub model_context_windows: IndexMap<String, i64>,
    #[serde(default)]
    pub model_max_tokens: IndexMap<String, i64>,
    #[serde(default)]
    pub anima_defaults: AnimaDefaults,
    #[serde(default)]
    pub animas: IndexMap<String, AnimaModelConfig>,
    #[serde(default)]
    pub consolidation: ConsolidationConfig,
    #[serde(default)]
    pub helper_models: HelperModelsConfig,
    #[serde(default)]
    pub prompt: PromptConfig,
    #[serde(default)]
    pub priming: PrimingConfig,
    #[serde(default)]
    pub human_notification: HumanNotificationConfig,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub llm_rate_guard: LlmRateGuardConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub external_messaging: ExternalMessagingConfig,
    #[serde(default)]
    pub external_tasks: ExternalTasksConfig,
    #[serde(default)]
    pub github_webhook: GitHubWebhookConfig,
    #[serde(default)]
    pub background_task: BackgroundTaskConfig,
    #[serde(default)]
    pub activity_log: ActivityLogConfig,
    #[serde(default)]
    pub heartbeat: HeartbeatConfig,
    #[serde(default)]
    pub voice: VoiceConfig,
    #[serde(default)]
    pub phone: PhoneConfig,
    #[serde(default)]
    pub housekeeping: HousekeepingConfig,
    #[serde(default)]
    pub inbox: InboxConfig,
    /// Written only when changed, so that existing config files stay as they are.
    #[serde(default, skip_serializing_if = "ContinuousModeConfig::is_default")]
    pub continuous_mode: ContinuousModeConfig,
    #[serde(default)]
    pub workspaces: IndexMap<String, String>,
    #[serde(default)]
    pub github_identities: IndexMap<String, String>,
    #[serde(default = "activity_level_default")]
    pub activity_level: i64,
    #[serde(default)]
    pub activity_schedule: Vec<ActivityScheduleEntry>,
    #[serde(default)]
    pub enclave: EnclaveConfig,
    #[serde(default)]
    pub enclaves: IndexMap<String, EnclaveClientConfig>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
    /// Original input value, used to preserve unknown keys inside typed sections.
    #[serde(skip)]
    raw: Option<Value>,
}
fn config_version_default() -> i64 {
    1
}
fn locale_default() -> String {
    "ja".to_string()
}
fn credentials_default() -> IndexMap<String, CredentialConfig> {
    let mut map = IndexMap::new();
    map.insert("anthropic".to_string(), CredentialConfig::default());
    map
}
fn activity_level_default() -> i64 {
    100
}
impl Default for Config {
    fn default() -> Self {
        Self {
            version: config_version_default(),
            setup_complete: false,
            locale: locale_default(),
            system: SystemConfig::default(),
            credentials: credentials_default(),
            model_modes: IndexMap::new(),
            model_context_windows: IndexMap::new(),
            model_max_tokens: IndexMap::new(),
            anima_defaults: AnimaDefaults::default(),
            animas: IndexMap::new(),
            consolidation: ConsolidationConfig::default(),
            helper_models: HelperModelsConfig::default(),
            prompt: PromptConfig::default(),
            priming: PrimingConfig::default(),
            human_notification: HumanNotificationConfig::default(),
            server: ServerConfig::default(),
            llm_rate_guard: LlmRateGuardConfig::default(),
            mcp: McpConfig::default(),
            external_messaging: ExternalMessagingConfig::default(),
            external_tasks: ExternalTasksConfig::default(),
            github_webhook: GitHubWebhookConfig::default(),
            background_task: BackgroundTaskConfig::default(),
            activity_log: ActivityLogConfig::default(),
            heartbeat: HeartbeatConfig::default(),
            voice: VoiceConfig::default(),
            phone: PhoneConfig::default(),
            housekeeping: HousekeepingConfig::default(),
            inbox: InboxConfig::default(),
            continuous_mode: ContinuousModeConfig::default(),
            workspaces: IndexMap::new(),
            github_identities: IndexMap::new(),
            activity_level: activity_level_default(),
            activity_schedule: Vec::new(),
            enclave: EnclaveConfig::default(),
            enclaves: IndexMap::new(),
            extra: Map::new(),
            raw: None,
        }
    }
}
impl Config {
    /// Deserialize a config value, applying v1 pre-validation migrations
    /// (housekeeping's legacy sdk log limit).
    pub fn from_value(value: Value) -> Result<Self> {
        let raw = value.clone();
        let mut value = value;
        if let Some(root) = value.as_object_mut()
            && let Some(Value::Object(hk)) = root.get_mut("housekeeping")
            && !hk.contains_key("sdk_bash_injection_max_size_mb")
            && let Some(legacy) = hk.get("suppressed_messages_max_size_mb").cloned()
        {
            hk.insert("sdk_bash_injection_max_size_mb".to_string(), legacy);
        }
        let mut config: Self =
            serde_json::from_value(value).map_err(|e| anyhow!("Failed to load config: {e}"))?;
        config.raw = Some(raw);
        Ok(config)
    }

    pub(crate) fn raw_snapshot(&self) -> Value {
        self.raw.clone().unwrap_or_else(|| self.to_value())
    }

    pub fn to_value(&self) -> Value {
        let mut out = serde_json::to_value(self).expect("config serializes");
        if let Some(raw) = &self.raw {
            let mut filtered_raw = raw.clone();
            if let Some(raw_animas) = filtered_raw
                .get_mut("animas")
                .and_then(Value::as_object_mut)
            {
                // `animas` is a dynamic map: a removed anima must stay removed
                // instead of being restored from the raw input by the unknown
                // key merge below.
                raw_animas.retain(|name, _| self.animas.contains_key(name));
            }
            merge_missing_unknown(&mut out, &filtered_raw);
            // Anima entries are typed models in v1, so `model_dump` always emits their
            // fields in AnimaModelConfig order even when an older config file listed
            // them differently (e.g. `aliases` before a newly added
            // `token_budget_monthly`). Reorder each entry by the typed schema while
            // keeping any unknown keys from the raw file.
            let orders: Vec<(String, Vec<String>)> = self
                .animas
                .iter()
                .map(|(name, entry)| {
                    let value = serde_json::to_value(entry).expect("anima config serializes");
                    let keys = value
                        .as_object()
                        .map(|map| map.keys().cloned().collect())
                        .unwrap_or_default();
                    (name.clone(), keys)
                })
                .collect();
            if let Some(out_animas) = out.get_mut("animas").and_then(Value::as_object_mut) {
                for (name, keys) in orders {
                    let Some(entry) = out_animas.get_mut(&name).and_then(Value::as_object_mut)
                    else {
                        continue;
                    };
                    let current = std::mem::take(entry);
                    let mut ordered = Map::new();
                    for key in keys {
                        if let Some(value) = current.get(&key) {
                            ordered.insert(key, value.clone());
                        }
                    }
                    for (key, value) in current {
                        if !ordered.contains_key(&key) {
                            ordered.insert(key, value);
                        }
                    }
                    *entry = ordered;
                }
            }
        }
        shape_extension_sections(&mut out);
        out
    }
}

/// Copies keys absent from the typed serialization back into the output.
/// Unknown keys inside typed sections are not modeled as fields, so retain
/// them from the original value (root unknown keys already live in `extra`).
fn merge_missing_unknown(target: &mut Value, raw: &Value) {
    match (target, raw) {
        (Value::Object(target_map), Value::Object(raw_map)) => {
            // v1 rewrites config in model_dump field order. Keep the typed
            // field order and append only keys that the schema does not model.
            let typed_map = std::mem::take(target_map);
            let mut merged = Map::new();
            for (key, mut target_value) in typed_map {
                if let Some(raw_value) = raw_map.get(&key) {
                    // `config` is an arbitrary `Map` (notification channels) and
                    // credential `keys` is an arbitrary string map: the typed value
                    // already contains every entry, so merging the raw input would
                    // resurrect keys removed by an update (e.g. the wizard clearing
                    // `credentials.openai.keys`).
                    if key != "config" && key != "keys" && key != "channel_members" {
                        merge_missing_unknown(&mut target_value, raw_value);
                    }
                }
                merged.insert(key, target_value);
            }
            for (key, raw_value) in raw_map {
                if !merged.contains_key(key) {
                    merged.insert(key.clone(), raw_value.clone());
                }
            }
            *target_map = merged;
        }
        (Value::Array(target), Value::Array(raw)) => {
            for (target_value, raw_value) in target.iter_mut().zip(raw) {
                merge_missing_unknown(target_value, raw_value);
            }
        }
        _ => {}
    }
}
