//! Minimal skill activation context and tool summary inputs for group 4
//! (v1 `core/skills/activation.py`, `core/agent/executor_factory.py`).

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::rt::paths;
use crate::rt::prompt::config::Config;
use crate::rt::skills::index::{
    self, SkillIndex, SkillMetadata as SkillMeta, is_unloadable_lifecycle_state, pointer_for_meta,
};

const DEFAULT_MAX_SKILL_CHARS: usize = 6000;
const DEFAULT_MAX_TOTAL_CHARS: usize = 12000;

/// v1 `core/skills/policy.py` `SkillActivationPolicy`.
#[derive(Debug, Clone, Default)]
struct ActivationPolicy {
    use_mode: &'static str,
    injection: String,
    trust_weight: f64,
    render_section: &'static str,
    blocked: bool,
    reason: String,
}

impl ActivationPolicy {
    fn blocked(reason: String) -> Self {
        Self {
            use_mode: "candidate_hint",
            injection: "blocked".into(),
            trust_weight: 0.0,
            render_section: "blocked",
            blocked: true,
            reason,
        }
    }

    fn candidate(reason: &str, trust_weight: f64) -> Self {
        Self {
            use_mode: "candidate_hint",
            injection: "pointer_preferred".into(),
            trust_weight,
            render_section: "candidate",
            blocked: false,
            reason: reason.into(),
        }
    }

    /// pydantic `model_dump(mode="json")`, field order as declared in v1.
    fn dump(&self) -> Value {
        json!({
            "use_mode": self.use_mode,
            "injection": self.injection,
            "trust_weight": self.trust_weight,
            "render_section": self.render_section,
            "reason": self.reason,
            "blocked": self.blocked,
        })
    }
}

fn resolve_data_dir_for_anima(anima_dir: &Path) -> PathBuf {
    if anima_dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n == "animas")
        .unwrap_or(false)
        && let Some(data) = anima_dir.parent().and_then(|p| p.parent())
    {
        return data.to_path_buf();
    }
    paths::data_dir()
}

fn common_skills_dir_for_anima(anima_dir: &Path) -> PathBuf {
    paths::common_skills_dir_in(&resolve_data_dir_for_anima(anima_dir))
}

/// v1 `core/skills/policy.py` `policy_for_skill`.
fn policy_for_skill(meta: &SkillMeta) -> ActivationPolicy {
    if meta.security_verdict == "dangerous" {
        return ActivationPolicy::blocked("security_dangerous".into());
    }
    if is_unloadable_lifecycle_state(&meta.lifecycle_state) {
        return ActivationPolicy::blocked(format!("curator_{}", meta.lifecycle_state));
    }
    if matches!(meta.trust_level.as_str(), "blocked" | "quarantine") {
        return ActivationPolicy::blocked(format!("trust_level_{}", meta.trust_level));
    }
    if meta.injection == "blocked" {
        return ActivationPolicy::blocked("skill_policy_blocked".into());
    }
    let promotion = meta
        .promotion_status
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if promotion == "probation" || meta.use_mode == "candidate_hint" {
        return ActivationPolicy::candidate("probation_candidate", 0.55);
    }
    if promotion == "trusted"
        || matches!(
            meta.trust_level.as_str(),
            "builtin" | "official" | "trusted"
        )
    {
        return ActivationPolicy {
            use_mode: "primary_guidance",
            injection: "body_allowed".into(),
            trust_weight: 1.0,
            render_section: "trusted",
            blocked: false,
            reason: "trusted_guidance".into(),
        };
    }
    match meta.trust_level.as_str() {
        "community" => ActivationPolicy::candidate("community_candidate", 0.35),
        "untrusted" => ActivationPolicy::candidate("untrusted_candidate", 0.2),
        _ => ActivationPolicy::candidate("candidate_hint", 0.5),
    }
}

fn risk_reasons(meta: &SkillMeta) -> Vec<String> {
    let mut reasons = Vec::new();
    for (field, reason) in [
        ("destructive", "risk_destructive"),
        ("external_send", "risk_external_send"),
        ("handles_untrusted_data", "risk_handles_untrusted_data"),
        ("credential", "risk_credential"),
        ("production", "risk_production"),
        ("billing", "risk_billing"),
        ("private_data", "risk_private_data"),
        ("open_world", "risk_open_world"),
        ("requires_human_approval", "risk_requires_human_approval"),
    ] {
        let flag = meta.risk.get(field).copied().unwrap_or(false)
            || meta.routing_risk.get(field).copied().unwrap_or(false);
        if flag {
            reasons.push(reason.to_string());
        }
    }
    reasons
}

fn replay_curator_states(anima_dir: &Path) -> BTreeMap<String, String> {
    let path = anima_dir.join("state").join("skill_curator.jsonl");
    let mut states = BTreeMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return states;
    };
    for raw in text.lines() {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
            continue;
        };
        if value.get("event_type").and_then(|v| v.as_str()) == Some("state_changed")
            && let Some(skill_name) = value.get("skill_name").and_then(|v| v.as_str())
            && let Some(to_state) = value.get("to_state").and_then(|v| v.as_str())
        {
            states.insert(skill_name.to_string(), to_state.to_string());
        }
    }
    states
}

fn read_dir_sorted(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
    paths
}

fn active_access_decision(
    meta: &SkillMeta,
    anima_dir: &Path,
    confirm_risk: bool,
) -> (bool, String) {
    let policy = policy_for_skill(meta);
    if policy.blocked {
        return (false, policy.reason);
    }
    if matches!(meta.trust_level.as_str(), "blocked" | "quarantine") {
        return (false, format!("trust_level_{}", meta.trust_level));
    }
    if meta.security_verdict == "dangerous" {
        return (false, "security_dangerous".to_string());
    }
    let replay = replay_curator_states(anima_dir);
    let lifecycle = replay
        .get(&meta.name)
        .cloned()
        .unwrap_or_else(|| "active".to_string());
    if is_unloadable_lifecycle_state(&lifecycle) {
        return (false, format!("curator_{lifecycle}"));
    }
    if matches!(meta.security_verdict.as_str(), "warn" | "caution") && !confirm_risk {
        return (false, format!("security_{}", meta.security_verdict));
    }
    let reasons = risk_reasons(meta);
    if let Some(first) = reasons.first()
        && !confirm_risk
    {
        return (false, first.clone());
    }
    (true, "allowed".to_string())
}

fn get_active_skill_refs(anima_dir: &Path, thread_id: &str) -> Vec<String> {
    let value = if thread_id.trim().is_empty() {
        "default"
    } else {
        thread_id.trim()
    };
    // validate_thread_id: 1-36 alphanumeric/_/-
    if value.is_empty()
        || value.len() > 36
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Vec::new();
    }
    let path = anima_dir.join("state").join("active_skills.json");
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(value_json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let refs_value = value_json
        .get("threads")
        .and_then(|t| t.get(value))
        .and_then(|entry| {
            if entry.is_array() {
                Some(entry)
            } else {
                entry.get("refs")
            }
        });
    let Some(refs_value) = refs_value else {
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for item in refs_value.as_array().into_iter().flatten() {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            result.push(trimmed.to_string());
        }
    }
    result
}

/// v1 `ActiveSkillItem.from_metadata(ref, path, meta, active=...).to_dict()`.
fn active_skill_item(raw_ref: &str, pointer: &str, meta: &SkillMeta, active: bool) -> Value {
    json!({
        "ref": raw_ref,
        "name": meta.name,
        "path": pointer,
        "description": meta.description,
        "is_common": meta.is_common,
        "is_procedure": meta.is_procedure,
        "trust_level": meta.trust_level,
        "security_verdict": meta.security_verdict,
        "active": active,
        "activation_policy": policy_for_skill(meta).dump(),
    })
}

fn skill_index(anima_dir: &Path) -> (SkillIndex, PathBuf) {
    let data_dir = resolve_data_dir_for_anima(anima_dir);
    let external_roots = Config::load(&data_dir).skills_external_roots;
    (
        SkillIndex::for_anima(anima_dir, Some(&data_dir), Some(external_roots)),
        common_skills_dir_for_anima(anima_dir),
    )
}

/// v1 `_resolve_refs(...)` as `ActiveSkillResolution.to_dict()` plus the accepted pointers.
fn resolve_refs(
    anima_dir: &Path,
    common_skills_dir: &Path,
    index: &mut SkillIndex,
    refs: &[String],
    confirm_risk: bool,
) -> (Value, Vec<String>) {
    let mut accepted = Vec::new();
    let mut pointers = Vec::new();
    let mut rejections = Vec::new();
    let mut warnings = Vec::new();
    let mut seen_paths = std::collections::BTreeSet::new();
    let mut seen_refs = std::collections::BTreeSet::new();
    for raw_ref in refs {
        let raw_ref = raw_ref.trim();
        if raw_ref.is_empty() || !seen_refs.insert(raw_ref.to_string()) {
            continue;
        }
        let Some(meta) = index.resolve_skill_reference(raw_ref) else {
            rejections.push(json!({"ref": raw_ref, "reason": "not_found"}));
            continue;
        };
        let (allowed, reason) = active_access_decision(&meta, anima_dir, confirm_risk);
        let pointer = pointer_for_meta(anima_dir, common_skills_dir, &meta);
        if !allowed {
            rejections.push(json!({"ref": raw_ref, "reason": reason}));
            continue;
        }
        if !seen_paths.insert(pointer.clone()) {
            continue;
        }
        accepted.push(active_skill_item(raw_ref, &pointer, &meta, true));
        if confirm_risk {
            if matches!(meta.security_verdict.as_str(), "warn" | "caution") {
                warnings.push(json!({
                    "ref": raw_ref,
                    "reason": format!("security_{}_allowed", meta.security_verdict),
                    "name": meta.name,
                    "path": pointer,
                }));
            }
            for reason in risk_reasons(&meta) {
                warnings.push(json!({
                    "ref": raw_ref,
                    "reason": format!("{reason}_allowed"),
                    "name": meta.name,
                    "path": pointer,
                }));
            }
        }
        pointers.push(pointer);
    }
    (
        json!({"accepted": accepted, "rejections": rejections, "warnings": warnings}),
        pointers,
    )
}

/// v1 `get_active_skill_state(anima_dir, thread_id=...).to_dict()` (`thread_id` already
/// validated by the route).
pub(crate) fn active_skill_state(anima_dir: &Path, thread_id: &str) -> Value {
    let refs = get_active_skill_refs(anima_dir, thread_id);
    if refs.is_empty() {
        return json!({"accepted": [], "rejections": [], "warnings": []});
    }
    let (mut index, common) = skill_index(anima_dir);
    resolve_refs(anima_dir, &common, &mut index, &refs, true).0
}

fn read_active_state_for_write(anima_dir: &Path) -> serde_json::Map<String, Value> {
    let path = anima_dir.join("state").join("active_skills.json");
    let mut data = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_else(|| {
            let mut map = serde_json::Map::new();
            map.insert("version".to_string(), json!(1));
            map.insert("threads".to_string(), json!({}));
            map
        });
    if !data
        .get("threads")
        .is_some_and(|threads| threads.is_object())
    {
        data.insert("threads".to_string(), json!({}));
    }
    data.insert("version".to_string(), json!(1));
    data
}

fn dedupe_skill_refs(refs: &[String]) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for raw in refs {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }
        out.push(trimmed.to_string());
    }
    out
}

fn write_thread_refs(
    anima_dir: &Path,
    thread_id: &str,
    refs: &[String],
    now_iso: &str,
) -> anyhow::Result<()> {
    let mut data = read_active_state_for_write(anima_dir);
    let threads = data
        .get_mut("threads")
        .and_then(|value| value.as_object_mut())
        .expect("threads object ensured");
    if refs.is_empty() {
        threads.remove(thread_id);
    } else {
        let deduped = dedupe_skill_refs(refs);
        let mut entry = serde_json::Map::new();
        entry.insert(
            "refs".to_string(),
            Value::Array(deduped.into_iter().map(Value::String).collect()),
        );
        entry.insert("updated_at".to_string(), Value::String(now_iso.to_string()));
        threads.insert(thread_id.to_string(), Value::Object(entry));
    }
    let path = anima_dir.join("state").join("active_skills.json");
    crate::rt::state::atomic_write_json(&path, &Value::Object(data))
}

/// v1 `set_active_skill_refs(anima_dir, refs, thread_id=..., confirm_risk=...)` returning
/// `ActiveSkillResolution.to_dict()` plus writing the accepted pointers to state.
pub(crate) fn set_active_skill_refs(
    anima_dir: &Path,
    refs: &[String],
    thread_id: &str,
    confirm_risk: bool,
    now_iso: &str,
) -> anyhow::Result<Value> {
    let requested = dedupe_skill_refs(refs);
    if requested.is_empty() {
        write_thread_refs(anima_dir, thread_id, &[], now_iso)?;
        return Ok(json!({"accepted": [], "rejections": [], "warnings": []}));
    }
    let (mut index, common) = skill_index(anima_dir);
    let (resolution, pointers) =
        resolve_refs(anima_dir, &common, &mut index, &requested, confirm_risk);
    write_thread_refs(anima_dir, thread_id, &pointers, now_iso)?;
    Ok(resolution)
}

/// v1 `list_skill_catalog(anima_dir, thread_id=...)`.
pub(crate) fn skill_catalog(anima_dir: &Path, thread_id: &str) -> Value {
    let (mut index, common) = skill_index(anima_dir);
    let refs = get_active_skill_refs(anima_dir, thread_id);
    let active: std::collections::BTreeSet<String> = if refs.is_empty() {
        Default::default()
    } else {
        resolve_refs(anima_dir, &common, &mut index, &refs, true)
            .1
            .into_iter()
            .collect()
    };
    let items: Vec<Value> = index
        .all_skills()
        .into_iter()
        .map(|meta| {
            let pointer = pointer_for_meta(anima_dir, &common, &meta);
            let is_active = active.contains(&pointer);
            active_skill_item(&pointer, &pointer, &meta, is_active)
        })
        .collect();
    Value::Array(items)
}

#[derive(Debug, Clone)]
struct Attachment {
    name: String,
    path: String,
    body: String,
    description: String,
    injection: String,
    truncated: bool,
    truncation_reason: Option<String>,
}

fn render_active_skill_context(attachments: &[Attachment]) -> String {
    if attachments.is_empty() {
        return String::new();
    }
    let mut sections: Vec<String> = Vec::new();
    let trusted: Vec<&Attachment> = attachments
        .iter()
        .filter(|a| a.injection == "body_allowed")
        .collect();
    let candidates: Vec<&Attachment> = attachments
        .iter()
        .filter(|a| a.injection == "pointer_preferred")
        .collect();
    if !trusted.is_empty() {
        sections.push("## Trusted Skills".to_string());
        for item in trusted {
            sections.push(format!("### {}", item.name));
            sections.push(format!("path: {}", item.path));
            if item.truncated {
                sections.push("body: omitted".to_string());
                sections.push(format!(
                    "reason: {}",
                    item.truncation_reason.as_deref().unwrap_or("truncated")
                ));
                sections.push(String::new());
            } else {
                sections.push(String::new());
                sections.push(item.body.trim().to_string());
                sections.push(String::new());
            }
        }
    }
    if !candidates.is_empty() {
        if !sections.is_empty() {
            sections.push(String::new());
        }
        sections.push("## Candidate Skill Hints".to_string());
        for item in candidates {
            sections.push(format!("- {}", item.name));
            sections.push(format!("  path: {}", item.path));
            let summary = if item.description.trim().is_empty() {
                "(no description)".to_string()
            } else {
                item.description.trim().to_string()
            };
            sections.push(format!("  summary: {summary}"));
            sections.push(
                "  policy: Candidate hint only. Verify against the current task before relying on it."
                    .to_string(),
            );
        }
    }
    sections.join("\n").trim().to_string()
}

fn rendered_chars(attachments: &[Attachment]) -> usize {
    render_active_skill_context(attachments).chars().count()
}

/// v1 `build_active_skill_context(...).render()`.
pub fn active_skill_context(anima_dir: &Path, thread_id: &str) -> String {
    let refs = get_active_skill_refs(anima_dir, thread_id);
    if refs.is_empty() {
        return String::new();
    }
    let common_skills_dir = common_skills_dir_for_anima(anima_dir);
    let data_dir = resolve_data_dir_for_anima(anima_dir);
    let external_roots = Config::load(&data_dir).skills_external_roots;
    let mut index = SkillIndex::for_anima(anima_dir, Some(&data_dir), Some(external_roots));

    let mut accepted: Vec<(String, SkillMeta, String)> = Vec::new();
    let mut seen_paths: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for raw_ref in &refs {
        let Some(meta) = index.resolve_skill_reference(raw_ref) else {
            continue;
        };
        let pointer = pointer_for_meta(anima_dir, &common_skills_dir, &meta);
        let allowed = active_access_decision(&meta, anima_dir, true).0;
        if !allowed {
            continue;
        }
        if !seen_paths.insert(pointer.clone()) {
            continue;
        }
        accepted.push((raw_ref.clone(), meta, pointer));
    }

    let mut attachments: Vec<Attachment> = Vec::new();
    for (_ref, _item_meta, pointer) in accepted {
        let Some(meta) = index.resolve_skill_reference(&pointer) else {
            continue;
        };
        let policy = policy_for_skill(&meta);
        if policy.blocked {
            continue;
        }
        if policy.injection == "pointer_preferred" {
            attachments.push(Attachment {
                name: meta.name.clone(),
                path: pointer,
                body: String::new(),
                description: meta.description.clone(),
                injection: policy.injection,
                truncated: false,
                truncation_reason: None,
            });
            continue;
        }
        let Ok(body) = index::load_skill_body(&meta.path) else {
            continue;
        };
        let body_chars = body.trim().chars().count();
        let full_attachment = Attachment {
            name: meta.name.clone(),
            path: pointer.clone(),
            body: body.clone(),
            description: meta.description.clone(),
            injection: policy.injection.clone(),
            truncated: false,
            truncation_reason: None,
        };
        let mut reason: Option<&str> = None;
        if body_chars > DEFAULT_MAX_SKILL_CHARS {
            reason = Some("max_skill_chars_exceeded");
        } else {
            let mut probe = attachments.clone();
            probe.push(full_attachment.clone());
            if rendered_chars(&probe) > DEFAULT_MAX_TOTAL_CHARS {
                reason = Some("max_total_chars_exceeded");
            }
        }
        if let Some(reason) = reason {
            attachments.push(Attachment {
                name: meta.name.clone(),
                path: pointer,
                body: String::new(),
                description: meta.description.clone(),
                injection: policy.injection,
                truncated: true,
                truncation_reason: Some(reason.to_string()),
            });
        } else {
            attachments.push(full_attachment);
        }
    }
    render_active_skill_context(&attachments)
}

const CORE_TOOL_NAMES: &[&str] = &[
    "aws_collector",
    "call_human",
    "chatwork",
    "discord",
    "enclave",
    "github",
    "gmail",
    "google_calendar",
    "google_sheets",
    "google_tasks",
    "image_gen",
    "local_llm",
    "meeting",
    "notion",
    "slack",
    "transcribe",
    "web_search",
    "x_search",
];

const ENCLAVE_ONLY_TOOL_NAMES: &[&str] = &[
    "enclave_records",
    "enclave_sql",
    "enclave_aws",
    "enclave_progress",
];

struct ToolConfigState {
    enclave_enabled: bool,
    disabled_services: Vec<String>,
}

fn read_tool_config_state(data_dir: &Path) -> ToolConfigState {
    let path = data_dir.join("config.json");
    let Ok(text) = fs::read_to_string(&path) else {
        // Missing config: schema defaults (enclave false, slack/chatwork disabled).
        return ToolConfigState {
            enclave_enabled: false,
            disabled_services: vec!["slack".to_string(), "chatwork".to_string()],
        };
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        // v1 catches load_config failures and leaves the disabled set empty.
        return ToolConfigState {
            enclave_enabled: false,
            disabled_services: Vec::new(),
        };
    };
    let Some(root) = value.as_object() else {
        return ToolConfigState {
            enclave_enabled: false,
            disabled_services: Vec::new(),
        };
    };
    let enabled_for = |section: &str| -> bool {
        root.get("external_messaging")
            .and_then(|em| em.get(section))
            .and_then(|s| s.get("enabled"))
            .and_then(|e| e.as_bool())
            .unwrap_or(false)
    };
    let mut disabled = Vec::new();
    if !enabled_for("slack") {
        disabled.push("slack".to_string());
    }
    if !enabled_for("chatwork") {
        disabled.push("chatwork".to_string());
    }
    let enclave_enabled = root
        .get("enclave")
        .and_then(|e| e.get("enabled"))
        .and_then(|e| e.as_bool())
        .unwrap_or(false);
    ToolConfigState {
        enclave_enabled,
        disabled_services: disabled,
    }
}

fn current_core_tool_names(enclave_enabled: bool) -> Vec<String> {
    let mut names: Vec<String> = CORE_TOOL_NAMES.iter().map(|s| s.to_string()).collect();
    if enclave_enabled {
        names.extend(ENCLAVE_ONLY_TOOL_NAMES.iter().map(|s| s.to_string()));
    }
    names
}

struct PermissionsView {
    allow_all: bool,
    allow: Vec<String>,
    deny: Vec<String>,
}

fn load_permissions_view(anima_dir: &Path) -> Option<PermissionsView> {
    let path = anima_dir.join("permissions.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Some(PermissionsView {
                allow_all: true,
                allow: Vec::new(),
                deny: Vec::new(),
            });
        }
        Err(_) => return None,
    };
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let root = value.as_object()?;
    if let Some(version) = root.get("version")
        && version.as_i64().is_none()
    {
        return None;
    }
    let external = match root.get("external_tools") {
        Some(value) => Some(value.as_object()?),
        None => None,
    };
    if let Some(external) = external {
        if let Some(value) = external.get("allow_all")
            && !matches!(value, serde_json::Value::Bool(_))
        {
            return None;
        }
        for key in ["allow", "deny"] {
            if let Some(value) = external.get(key) {
                let items = value.as_array()?;
                if items.iter().any(|item| !item.is_string()) {
                    return None;
                }
            }
        }
    }
    let allow_all = external
        .and_then(|e| e.get("allow_all"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let read_list = |key: &str| -> Vec<String> {
        external
            .and_then(|e| e.get(key))
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    Some(PermissionsView {
        allow_all,
        allow: read_list("allow"),
        deny: read_list("deny"),
    })
}

fn list_py_tool_files(dir: &Path) -> Vec<(String, PathBuf)> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut files: Vec<PathBuf> = read_dir_sorted(dir)
        .into_iter()
        .filter(|path| path.is_file() && path.extension().map(|e| e == "py").unwrap_or(false))
        .collect();
    files.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
    files
        .into_iter()
        .filter_map(|path| {
            let name = path.file_stem()?.to_string_lossy().to_string();
            if name.starts_with('_') {
                None
            } else {
                Some((name, path))
            }
        })
        .collect()
}

fn discover_tools(
    anima_dir: &Path,
    core_names: &[String],
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let data_dir = resolve_data_dir_for_anima(anima_dir);
    let core_set: std::collections::BTreeSet<&str> =
        core_names.iter().map(|s| s.as_str()).collect();
    let mut common = BTreeMap::new();
    for (name, path) in list_py_tool_files(&data_dir.join("common_tools")) {
        if core_set.contains(name.as_str()) {
            continue;
        }
        common.insert(name, path.to_string_lossy().to_string());
    }
    let mut personal = BTreeMap::new();
    for (name, path) in list_py_tool_files(&anima_dir.join("tools")) {
        if core_set.contains(name.as_str()) {
            continue;
        }
        personal.insert(name, path.to_string_lossy().to_string());
    }
    (common, personal)
}

/// Derived `(tool_registry, personal_tools)` for prompt group 4.
pub fn tool_inputs(anima_dir: &Path) -> (Vec<String>, BTreeMap<String, String>) {
    let data_dir = resolve_data_dir_for_anima(anima_dir);
    let state = read_tool_config_state(&data_dir);
    let all_tools = current_core_tool_names(state.enclave_enabled);
    let tool_registry = match load_permissions_view(anima_dir) {
        None => Vec::new(),
        Some(perms) => {
            let deny: std::collections::BTreeSet<String> = perms.deny.into_iter().collect();
            let allow: std::collections::BTreeSet<String> = perms.allow.into_iter().collect();
            let all_set: std::collections::BTreeSet<String> = all_tools.iter().cloned().collect();
            let disabled: std::collections::BTreeSet<String> =
                state.disabled_services.into_iter().collect();
            let permitted: std::collections::BTreeSet<String> = if perms.allow_all {
                let mut base: std::collections::BTreeSet<String> = all_set
                    .iter()
                    .filter(|name| !disabled.contains(*name) && !deny.contains(*name))
                    .cloned()
                    .collect();
                for name in allow {
                    if !all_set.contains(&name) && !deny.contains(&name) {
                        base.insert(name);
                    }
                }
                base
            } else if !allow.is_empty() {
                allow
                    .iter()
                    .filter(|name| !deny.contains(*name))
                    .cloned()
                    .collect()
            } else {
                all_set
                    .iter()
                    .filter(|name| !disabled.contains(*name) && !deny.contains(*name))
                    .cloned()
                    .collect()
            };
            permitted.into_iter().collect()
        }
    };
    let (common, personal) = discover_tools(anima_dir, &all_tools);
    // Personal overrides common (higher priority).
    let mut merged = common;
    for (name, path) in personal {
        merged.insert(name, path);
    }
    (tool_registry, merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_scalars_and_nested_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("demo").join("SKILL.md");
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(
            &path,
            "---\nname: demo\ndescription: \"A demo\"\nskill_policy:\n  use_mode: candidate_hint\n  injection: pointer_preferred\nsecurity:\n  verdict: safe\nrouting:\n  risk:\n    destructive: true\n---\nbody\n",
        )
        .expect("write");
        let meta = index::load_skill_metadata(&path).expect("metadata");
        assert_eq!(meta.name, "demo");
        assert_eq!(meta.description, "A demo");
        assert_eq!(meta.use_mode, "candidate_hint");
        assert_eq!(meta.injection, "pointer_preferred");
        assert_eq!(meta.security_verdict, "safe");
        assert!(meta.risk_flag("destructive"));
    }

    #[test]
    fn policy_matches_v1_trust_tiers() {
        let trusted = SkillMeta {
            trust_level: "trusted".into(),
            use_mode: "primary_guidance".into(),
            injection: "body_allowed".into(),
            ..SkillMeta::default()
        };
        assert_eq!(policy_for_skill(&trusted).injection, "body_allowed");
        let community = SkillMeta {
            trust_level: "community".into(),
            use_mode: "primary_guidance".into(),
            injection: "body_allowed".into(),
            ..SkillMeta::default()
        };
        assert_eq!(policy_for_skill(&community).injection, "pointer_preferred");
    }

    #[test]
    fn tool_inputs_respect_permissions_and_tool_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = dir.path().join("data");
        let anima = data.join("animas").join("alice");
        fs::create_dir_all(anima.join("tools")).expect("mkdir");
        fs::create_dir_all(data.join("common_tools")).expect("mkdir");
        fs::write(anima.join("tools").join("mine.py"), "x").expect("write");
        fs::write(data.join("common_tools").join("shared.py"), "x").expect("write");
        fs::write(
            anima.join("permissions.json"),
            r#"{"external_tools":{"allow_all":false,"allow":["gmail","shared"],"deny":["gmail"]}}"#,
        )
        .expect("write");
        let (registry, personal) = tool_inputs(&anima);
        assert_eq!(registry, vec!["shared".to_string()]);
        assert!(personal.contains_key("mine"));
        assert!(personal.contains_key("shared"));
    }

    #[test]
    fn tool_inputs_fail_closed_on_invalid_permissions_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = dir.path().join("data");
        let anima = data.join("animas").join("alice");
        fs::create_dir_all(&anima).expect("mkdir");
        fs::write(
            anima.join("permissions.json"),
            r#"{"external_tools":{"allow_all":"false"}}"#,
        )
        .expect("write");
        let (registry, personal) = tool_inputs(&anima);
        assert!(registry.is_empty());
        assert!(personal.is_empty());
    }
}
