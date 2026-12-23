//! Port of v1 procedure-to-skill promotion tooling: policy, quarantine drafts,
//! scanner metadata, interaction approvals and activation.
use crate::rt::config::load_config;
use crate::rt::mcp::ctx::ToolCtx;
use crate::rt::mcp::memory::skill_creator::utc_now_iso;
use crate::rt::mcp::memory::skill_guard::{SCANNER_VERSION, ScanResult, scan_skill};
use crate::rt::memory::frontmatter::{parse_frontmatter, yaml_dump_preserve_order};
use crate::rt::memory::ledger::{
    SkillChange, capture_skill_document, metadata_has_human_or_pinned, record_skill_change,
};
use crate::rt::memory::paths::resolve_path;
use crate::rt::memory::usage::{self, UsageEvent};
use crate::rt::memory::{ctx_now, ctx_now_iso};
use crate::rt::prompt_inputs::fsutil::{json_dumps_py, py_str, py_truthy};
use crate::rt::state::serialize_json;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub(crate) struct PromotionError {
    pub error_type: String,
    pub message: String,
    pub suggestion: String,
}

impl PromotionError {
    fn new(error_type: &str, message: impl Into<String>, suggestion: &str) -> Self {
        Self {
            error_type: error_type.to_string(),
            message: message.into(),
            suggestion: suggestion.to_string(),
        }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new("InvalidArguments", message, "")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PromotionPolicy {
    pub success_count_threshold: i64,
    pub confidence_threshold: f64,
    pub failure_count_max: i64,
    pub last_used_within_days: i64,
}

impl Default for PromotionPolicy {
    fn default() -> Self {
        Self {
            success_count_threshold: 3,
            confidence_threshold: 0.8,
            failure_count_max: 1,
            last_used_within_days: 180,
        }
    }
}

impl PromotionPolicy {
    pub(crate) fn from_config(data_dir: &Path) -> Self {
        let cfg = load_config(data_dir.join("config.json")).unwrap_or_default();
        let mut policy = Self::default();
        let Some(skills) = cfg.extra.get("skills").and_then(Value::as_object) else {
            return policy;
        };
        let Some(promotion) = skills.get("promotion").and_then(Value::as_object) else {
            return policy;
        };
        if let Some(v) = promotion.get("success_count_threshold") {
            policy.success_count_threshold = as_int(Some(v), policy.success_count_threshold);
        }
        if let Some(v) = promotion.get("confidence_threshold") {
            policy.confidence_threshold = as_float(Some(v), policy.confidence_threshold);
        }
        if let Some(v) = promotion.get("failure_count_max") {
            policy.failure_count_max = as_int(Some(v), policy.failure_count_max);
        }
        if let Some(v) = promotion.get("last_used_within_days") {
            policy.last_used_within_days = as_int(Some(v), policy.last_used_within_days);
        }
        policy
    }
}

fn nonempty_map<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key).filter(|v| py_truthy(v))
}

fn as_int(value: Option<&Value>, default: i64) -> i64 {
    let Some(value) = value else {
        return default;
    };
    match value {
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(default),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| {
                s.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|_| {
                        s.trim()
                            .chars()
                            .all(|c| c.is_ascii_digit() || "+-.".contains(c))
                    })
                    .map(|f| f.trunc() as i64)
            })
            .unwrap_or(default),
        _ => default,
    }
}

fn as_float(value: Option<&Value>, default: f64) -> f64 {
    let Some(value) = value else {
        return default;
    };
    match value {
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(n) => n.as_f64().unwrap_or(default),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(default),
        _ => default,
    }
}

fn as_optional_str(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    let text = py_str(value).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

fn as_list(value: Option<&Value>) -> Vec<String> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => {
            let t = s.trim().to_string();
            if t.is_empty() { Vec::new() } else { vec![t] }
        }
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for item in items {
                let t = py_str(item).trim().to_string();
                if !t.is_empty() {
                    out.push(t);
                }
            }
            out
        }
        Some(other) => {
            let t = py_str(other).trim().to_string();
            if t.is_empty() { Vec::new() } else { vec![t] }
        }
    }
}

fn first_non_empty(values: &[Option<&Value>]) -> String {
    for v in values.iter().flatten() {
        if v.is_null() {
            continue;
        }
        let text = py_str(v).trim().to_string();
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

pub(crate) fn safe_skill_name(raw: Option<&Value>) -> Result<String, PromotionError> {
    let raw_text = raw.map(py_str).unwrap_or_default();
    let base = if raw.map(py_truthy).unwrap_or(false) {
        raw_text.as_str()
    } else {
        ""
    };
    let mut name = base.trim().to_lowercase();
    let ws = regex::Regex::new(r"\s+").expect("regex");
    name = ws.replace_all(&name, "-").to_string();
    let non = regex::Regex::new(r"[^a-z0-9_.-]+").expect("regex");
    name = non.replace_all(&name, "-").to_string();
    name = name
        .trim_matches(|c| c == '-' || c == '.' || c == '_')
        .to_string();
    if name.is_empty() {
        return Err(PromotionError::invalid(
            "skill_name must contain at least one ASCII letter or digit",
        ));
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(PromotionError::invalid(format!(
            "Invalid skill name: {raw_text}"
        )));
    }
    Ok(name)
}

fn py_title(text: &str) -> String {
    let mut out = String::new();
    let mut prev_alpha = false;
    for ch in text.chars() {
        if ch.is_alphabetic() {
            if prev_alpha {
                for lower in ch.to_lowercase() {
                    out.push(lower);
                }
            } else {
                for upper in ch.to_uppercase() {
                    out.push(upper);
                }
            }
            prev_alpha = true;
        } else {
            out.push(ch);
            prev_alpha = false;
        }
    }
    out
}

fn py_bool(value: &Value) -> bool {
    py_truthy(value)
}

fn normalise_risk(raw: Option<&Value>) -> Map<String, Value> {
    let raw_map = raw.and_then(Value::as_object);
    let get = |key: &str| -> bool {
        raw_map
            .and_then(|m| m.get(key))
            .map(py_bool)
            .unwrap_or(false)
    };
    let any = |keys: &[&str]| keys.iter().any(|k| get(k));
    let credential = any(&[
        "credential",
        "credentials",
        "uses_credentials",
        "secret",
        "secrets",
    ]);
    let production = any(&["production", "production_system", "prod"]);
    let billing = any(&["billing", "payment", "payments", "cost_bearing"]);
    let private_data = any(&[
        "private_data",
        "private-data",
        "personal_data",
        "pii",
        "sensitive_data",
    ]);
    let destructive = get("destructive");
    let external_send = get("external_send");
    let handles_untrusted_data = get("handles_untrusted_data");
    let open_world = get("open_world");
    let mut requires_human = get("requires_human_approval");
    if destructive
        || external_send
        || handles_untrusted_data
        || open_world
        || credential
        || production
        || billing
        || private_data
    {
        requires_human = true;
    }
    let mut out = Map::new();
    for (key, val) in [
        ("read_only", get("read_only")),
        ("destructive", destructive),
        ("external_send", external_send),
        ("handles_untrusted_data", handles_untrusted_data),
        ("open_world", open_world),
        ("credential", credential),
        ("production", production),
        ("billing", billing),
        ("private_data", private_data),
        ("requires_human_approval", requires_human),
    ] {
        out.insert(key.to_string(), Value::Bool(val));
    }
    out
}

fn runtime_approval_required(risk: &Map<String, Value>, scan: &ScanResult) -> bool {
    let flagged = [
        "requires_human_approval",
        "destructive",
        "external_send",
        "handles_untrusted_data",
        "open_world",
        "credential",
        "production",
        "billing",
        "private_data",
    ];
    flagged
        .iter()
        .any(|k| risk.get(*k).map(py_bool).unwrap_or(false))
        || matches!(scan.verdict.as_str(), "caution" | "warn")
}

fn scan_security_metadata(ctx: &ToolCtx, scan: &ScanResult) -> Value {
    let mut security = Map::new();
    security.insert("verdict".into(), Value::String(scan.verdict.clone()));
    security.insert("scan_status".into(), Value::String("scanned".into()));
    security.insert("findings".into(), Value::Array(scan.findings_values()));
    security.insert("scanned_at".into(), Value::String(utc_now_iso(ctx)));
    security.insert(
        "scanner_version".into(),
        Value::String(SCANNER_VERSION.to_string()),
    );
    Value::Object(security)
}

fn within_days(ctx: &ToolCtx, value: Option<&str>, days: i64) -> bool {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return false;
    };
    let normalized = value.replace('Z', "+00:00");
    let parsed = match DateTime::parse_from_rfc3339(&normalized) {
        Ok(dt) => dt.with_timezone(&Utc),
        Err(_) => {
            let naive = chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f");
            match naive {
                Ok(naive) => naive.and_utc(),
                Err(_) => return false,
            }
        }
    };
    let now = ctx_now(ctx).with_timezone(&Utc);
    let cutoff = now - chrono::Duration::days(days);
    parsed >= cutoff
}

fn rel_posix(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

fn resolve_procedure_path(anima_dir: &Path, raw: &str) -> Result<PathBuf, PromotionError> {
    let raw_path = Path::new(raw);
    let target = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        anima_dir.join(raw_path)
    };
    let resolved = resolve_path(&target);
    let procedures_root = resolve_path(&anima_dir.join("procedures"));
    if !resolved.starts_with(&procedures_root)
        || resolved
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_lowercase())
            != Some("md".into())
    {
        return Err(PromotionError::invalid(
            "Procedure path must point to a .md file under procedures/",
        ));
    }
    Ok(resolved)
}

#[derive(Debug, Clone)]
struct Candidate {
    name: String,
    eligible: bool,
    reasons: Vec<String>,
}

fn candidate_from_path(
    ctx: &ToolCtx,
    anima_dir: &Path,
    procedure_path: &Path,
    policy: &PromotionPolicy,
) -> Option<Candidate> {
    if !procedure_path.exists() {
        return None;
    }
    let text = fs::read_to_string(procedure_path).ok()?;
    let (meta, _) = parse_frontmatter(&text);
    let raw_name = first_non_empty(&[
        meta.get("name"),
        Some(&Value::String(
            procedure_path.file_stem()?.to_string_lossy().to_string(),
        )),
    ]);
    let name = safe_skill_name(Some(&Value::String(raw_name.clone()))).ok()?;
    let mut success_count = 0i64;
    let mut failure_count = 0i64;
    let mut confidence = 0.0f64;
    let mut last_used_at: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    for n in [raw_name.clone(), name.clone()] {
        let n = n.trim().to_string();
        if n.is_empty() || seen.contains(&n) {
            continue;
        }
        seen.push(n.clone());
        let detail = usage::stats_detail(anima_dir, &n);
        if detail.success != 0 || detail.failure != 0 {
            success_count = detail.success;
            failure_count = detail.failure;
            confidence = success_count as f64 / (success_count + failure_count).max(1) as f64;
            last_used_at = detail.last_used_at;
            break;
        }
    }
    if success_count == 0 && failure_count == 0 {
        success_count = as_int(meta.get("success_count"), 0);
        failure_count = as_int(meta.get("failure_count"), 0);
        confidence = as_float(meta.get("confidence"), 0.0);
        last_used_at = as_optional_str(
            nonempty_map(&meta, "last_used").or_else(|| nonempty_map(&meta, "last_used_at")),
        );
    }
    let mut reasons = Vec::new();
    if success_count < policy.success_count_threshold {
        reasons.push("success_count_below_threshold".to_string());
    }
    if confidence < policy.confidence_threshold {
        reasons.push("confidence_below_threshold".to_string());
    }
    if failure_count > policy.failure_count_max {
        reasons.push("failure_count_above_threshold".to_string());
    }
    if !within_days(ctx, last_used_at.as_deref(), policy.last_used_within_days) {
        reasons.push("last_used_outside_window".to_string());
    }
    Some(Candidate {
        name,
        eligible: reasons.is_empty(),
        reasons,
    })
}

fn build_skill_metadata(
    owner_anima: &str,
    skill_name: &str,
    procedure_path: &Path,
    anima_dir: &Path,
    proc_meta: &Map<String, Value>,
    overrides: &Map<String, Value>,
) -> Map<String, Value> {
    let description = first_non_empty(&[
        overrides.get("description"),
        proc_meta.get("description"),
        proc_meta.get("title"),
        Some(&Value::String(format!(
            "Promoted procedure skill for {skill_name}"
        ))),
    ]);
    let use_when = {
        let raw = nonempty_map(overrides, "use_when")
            .or_else(|| nonempty_map(proc_meta, "use_when"))
            .cloned()
            .unwrap_or_else(|| Value::String(description.clone()));
        as_list(Some(&raw))
    };
    let trigger_phrases = {
        let raw = nonempty_map(overrides, "trigger_phrases")
            .or_else(|| nonempty_map(proc_meta, "trigger_phrases"))
            .cloned()
            .unwrap_or_else(|| Value::String(skill_name.replace('-', " ")));
        as_list(Some(&raw))
    };
    let negative_phrases = {
        let raw = nonempty_map(overrides, "negative_phrases")
            .or_else(|| nonempty_map(proc_meta, "negative_phrases"))
            .or_else(|| nonempty_map(proc_meta, "do_not_use_when"))
            .cloned();
        as_list(raw.as_ref())
    };
    let mut domains = {
        let raw = nonempty_map(overrides, "domains")
            .or_else(|| nonempty_map(proc_meta, "domains"))
            .or_else(|| nonempty_map(proc_meta, "tags"))
            .cloned();
        as_list(raw.as_ref())
    };
    if domains.is_empty() {
        domains = vec!["general".to_string()];
    }
    let routing_examples = {
        let raw = nonempty_map(overrides, "routing_examples")
            .or_else(|| nonempty_map(proc_meta, "routing_examples"))
            .cloned();
        as_list(raw.as_ref())
    };
    let tags = {
        let raw = nonempty_map(overrides, "tags")
            .or_else(|| nonempty_map(proc_meta, "tags"))
            .cloned();
        as_list(raw.as_ref())
    };
    let routing_risk = proc_meta
        .get("routing")
        .and_then(Value::as_object)
        .and_then(|routing| routing.get("risk"))
        .and_then(Value::as_object);
    let proc_risk = proc_meta.get("risk").and_then(Value::as_object);
    let override_risk = overrides.get("risk").and_then(Value::as_object);
    let mut merged_risk = Map::new();
    for source in [routing_risk, proc_risk, override_risk]
        .into_iter()
        .flatten()
    {
        for (k, v) in source {
            merged_risk.insert(k.clone(), v.clone());
        }
    }
    let risk = normalise_risk(Some(&Value::Object(merged_risk)));

    let mut out = Map::new();
    out.insert("name".into(), Value::String(skill_name.to_string()));
    out.insert("description".into(), Value::String(description));
    out.insert("version".into(), Value::from(1));
    out.insert("trust_level".into(), Value::String("quarantine".into()));
    out.insert("promotion_status".into(), Value::String("review".into()));
    let mut source = Map::new();
    source.insert("type".into(), Value::String("anima".into()));
    source.insert("owner_anima".into(), Value::String(owner_anima.to_string()));
    source.insert("origin".into(), Value::String("procedure_promotion".into()));
    source.insert(
        "identifier".into(),
        Value::String(rel_posix(procedure_path, anima_dir)),
    );
    out.insert("source".into(), Value::Object(source));
    for (key, vals) in [
        ("use_when", use_when),
        ("trigger_phrases", trigger_phrases),
        ("negative_phrases", negative_phrases),
        ("domains", domains),
        ("routing_examples", routing_examples),
        ("tags", tags),
    ] {
        out.insert(
            key.into(),
            Value::Array(vals.into_iter().map(Value::String).collect()),
        );
    }
    out.insert("risk".into(), Value::Object(risk));
    out
}

fn build_skill_body(skill_name: &str, proc_meta: &Map<String, Value>, proc_body: &str) -> String {
    let title = first_non_empty(&[
        proc_meta.get("title"),
        Some(&Value::String(py_title(&skill_name.replace('-', " ")))),
    ]);
    let mut body = proc_body.trim().to_string();
    if body.is_empty() {
        body = format!("# {title}\n\nFollow the promoted procedure for {skill_name}.");
    }
    if !body.contains("## Pitfalls") {
        body += "\n\n## Pitfalls\n\n- Review the original procedure assumptions before applying this skill.";
    }
    if !body.contains("## Verification") {
        body += "\n\n## Verification\n\n- Confirm the task result and report the skill outcome.";
    }
    format!("{}\n", body.trim_end())
}

fn automatic_edit_allowed(path: &Path) -> bool {
    if !path.is_file() {
        return true;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let (meta, _) = parse_frontmatter(&text);
    !metadata_has_human_or_pinned(&meta)
}

#[allow(clippy::too_many_arguments)]
fn write_skill_file(
    ctx: &ToolCtx,
    path: &Path,
    meta: &Map<String, Value>,
    body: &str,
    actor: &str,
    automatic: bool,
    reason: &str,
) -> anyhow::Result<bool> {
    if automatic && path.exists() && !automatic_edit_allowed(path) {
        return Ok(false);
    }
    let capture = capture_skill_document(path, &ctx.anima_dir, &ctx.data_dir);
    let frontmatter = yaml_dump_preserve_order(meta).trim().to_string();
    let after = format!("---\n{frontmatter}\n---\n\n{}\n", body.trim_end());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, after.as_bytes())?;
    if let Some(capture) = capture {
        record_skill_change(SkillChange {
            capture: &capture,
            anima_dir: &ctx.anima_dir,
            data_dir: &ctx.data_dir,
            after_text: Some(&after),
            after_exists: true,
            actor,
            route: "promotion.write_skill_file",
            reason,
        })?;
    }
    Ok(true)
}

fn append_audit(ctx: &ToolCtx, event: Map<String, Value>) -> anyhow::Result<()> {
    let path = ctx.anima_dir.join("state").join("skill_promotion.jsonl");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut combined = Map::new();
    combined.insert("ts".into(), Value::String(ctx_now_iso(ctx)));
    for (k, v) in event {
        combined.insert(k, v);
    }
    let line = json_dumps_py(&Value::Object(combined));
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(file, "{line}")?;
    Ok(())
}

fn interaction_map_path(data_dir: &Path) -> PathBuf {
    data_dir.join("run").join("interaction_map.json")
}

/// Read the whole map under the shared lock v1 `InteractionRouter` takes (other top-level
/// keys are kept, like v1 `data.setdefault("entries", {})`).
fn read_interaction_root(data_dir: &Path) -> Map<String, Value> {
    crate::rt::comms::interaction_store::read_map_text(&interaction_map_path(data_dir))
        .filter(|text| !text.trim().is_empty())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Object(obj) => Some(obj),
            _ => None,
        })
        .unwrap_or_default()
}

/// Write under the exclusive lock, truncating in place like v1 `_write_all_entries`.
fn write_interaction_map(data_dir: &Path, root: &Map<String, Value>) -> anyhow::Result<()> {
    let text = serialize_json(&Value::Object(root.clone()), Some(2), false);
    crate::rt::comms::interaction_store::write_map_text(&interaction_map_path(data_dir), &text)?;
    Ok(())
}

fn create_interaction_request(
    ctx: &ToolCtx,
    anima_name: &str,
    metadata: Map<String, Value>,
) -> anyhow::Result<String> {
    let mut root = read_interaction_root(&ctx.data_dir);
    let mut entries = root
        .get("entries")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let callback_id = if ctx.fixed_now.is_some() {
        let mut n = entries.len() + 1;
        loop {
            let candidate = format!("golden-callback-{n}");
            if !entries.contains_key(&candidate) {
                break candidate;
            }
            n += 1;
        }
    } else {
        // v1 `secrets.token_urlsafe(16)`.
        let mut candidate = crate::rt::comms::interactive::token_urlsafe_16();
        while entries.contains_key(&candidate) {
            candidate = crate::rt::comms::interactive::token_urlsafe_16();
        }
        candidate
    };
    // Pydantic ``model_dump(mode="json")`` serializes UTC datetimes with a Z suffix.
    let created_at = {
        let dt = ctx_now(ctx).with_timezone(&chrono::Utc);
        let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
        let micros = dt.timestamp_subsec_micros();
        if micros == 0 {
            format!("{base}Z")
        } else {
            format!("{base}.{micros:06}Z")
        }
    };
    let token = crate::rt::comms::interactive::compute_approval_token(&ctx.data_dir, &callback_id);
    let mut request = Map::new();
    request.insert("callback_id".into(), Value::String(callback_id.clone()));
    request.insert("anima_name".into(), Value::String(anima_name.to_string()));
    request.insert("category".into(), Value::String("skill_promotion".into()));
    request.insert(
        "options".into(),
        Value::Array(vec![
            Value::String("approve".into()),
            Value::String("reject".into()),
            Value::String("comment".into()),
        ]),
    );
    request.insert("allowed_users".into(), Value::Object(Map::new()));
    request.insert("metadata".into(), Value::Object(metadata));
    request.insert("created_at".into(), Value::String(created_at));
    request.insert("approval_token".into(), Value::String(token));
    request.insert("message_ts".into(), Value::Object(Map::new()));
    let mut entry = Map::new();
    entry.insert("resolved".into(), Value::Bool(false));
    entry.insert("request".into(), Value::Object(request));
    entry.insert("result".into(), Value::Null);
    entries.insert(callback_id.clone(), Value::Object(entry));
    root.insert("entries".into(), Value::Object(entries));
    write_interaction_map(&ctx.data_dir, &root)?;
    Ok(callback_id)
}

fn read_resolved_approval(ctx: &ToolCtx, callback_id: &str) -> Option<(Value, Value)> {
    let root = read_interaction_root(&ctx.data_dir);
    let entry = root.get("entries")?.get(callback_id)?;
    if !entry
        .get("resolved")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let request = entry.get("request")?.clone();
    let result = entry.get("result")?.clone();
    if !request.is_object() || !result.is_object() {
        return None;
    }
    Some((request, result))
}

fn verify_approval(
    ctx: &ToolCtx,
    callback_id: &str,
    owner_anima: &str,
    skill_name: &str,
) -> Result<(String, String), PromotionError> {
    if callback_id.is_empty() {
        return Err(PromotionError::new(
            "ApprovalRequired",
            "approval_callback_id is required",
            "Wait for the interactive approval to be resolved, then retry with approval_callback_id",
        ));
    }
    let Some((req, result)) = read_resolved_approval(ctx, callback_id) else {
        return Err(PromotionError::new(
            "ApprovalRequired",
            "Human approval has not been resolved for this skill promotion",
            "Wait for the interactive approval to be resolved, then retry with approval_callback_id",
        ));
    };
    let category = req.get("category").and_then(Value::as_str).unwrap_or("");
    let req_anima = req.get("anima_name").and_then(Value::as_str).unwrap_or("");
    let expected_name = req
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("skill_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if category != "skill_promotion" || req_anima != owner_anima || expected_name != skill_name {
        return Err(PromotionError::new(
            "ApprovalMismatch",
            "approval_callback_id does not match this skill promotion",
            "",
        ));
    }
    let decision = result.get("decision").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        decision.to_lowercase().as_str(),
        "approve" | "approved" | "yes"
    ) {
        return Err(PromotionError::new(
            "ApprovalRejected",
            format!("Skill promotion was not approved: {decision}"),
            "",
        ));
    }
    let actor = result
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let source = result
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((actor, source))
}

struct PromotionResultFields<'a> {
    procedure_path: Option<&'a str>,
    quarantine_path: Option<&'a str>,
    active_path: Option<&'a str>,
    approval_callback_id: Option<&'a str>,
    scan_verdict: &'a str,
    requires_human_approval: bool,
    message: &'a str,
    findings: Vec<Value>,
    size_violations: &'a [String],
}

fn result_value(status: &str, skill_name: &str, fields: PromotionResultFields<'_>) -> Value {
    let PromotionResultFields {
        procedure_path,
        quarantine_path,
        active_path,
        approval_callback_id,
        scan_verdict,
        requires_human_approval,
        message,
        findings,
        size_violations,
    } = fields;
    let mut map = Map::new();
    map.insert("status".into(), Value::String(status.to_string()));
    map.insert("skill_name".into(), Value::String(skill_name.to_string()));
    map.insert(
        "procedure_path".into(),
        procedure_path
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "quarantine_path".into(),
        quarantine_path
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "active_path".into(),
        active_path
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "approval_callback_id".into(),
        approval_callback_id
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "scan_verdict".into(),
        Value::String(scan_verdict.to_string()),
    );
    map.insert(
        "requires_human_approval".into(),
        Value::Bool(requires_human_approval),
    );
    map.insert("message".into(), Value::String(message.to_string()));
    map.insert("findings".into(), Value::Array(findings));
    map.insert(
        "size_violations".into(),
        Value::Array(size_violations.iter().cloned().map(Value::String).collect()),
    );
    Value::Object(map)
}

fn create_quarantine_skill(
    ctx: &ToolCtx,
    rel_path: &str,
    skill_name_arg: Option<&Value>,
    overrides: &Map<String, Value>,
    policy: &PromotionPolicy,
) -> Result<Value, PromotionError> {
    let owner_anima = ctx
        .anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let source_path = resolve_procedure_path(&ctx.anima_dir, rel_path)?;
    if !source_path.exists() {
        return Err(PromotionError::new(
            "FileNotFound",
            format!("Procedure not found: {}", source_path.display()),
            "",
        ));
    }
    let text = fs::read_to_string(&source_path)
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    let (proc_meta, proc_body) = parse_frontmatter(&text);
    let stem = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let proc_name_val = nonempty_map(&proc_meta, "name").cloned();
    let fallback_val = Some(Value::String(stem));
    let final_skill_name = if let Some(v) = skill_name_arg.filter(|v| py_truthy(v)) {
        safe_skill_name(Some(v))?
    } else if let Some(v) = proc_name_val.as_ref().filter(|v| py_truthy(v)) {
        safe_skill_name(Some(v))?
    } else {
        safe_skill_name(fallback_val.as_ref())?
    };
    let skills_dir = ctx.anima_dir.join("skills");
    let quarantine_dir = skills_dir.join("quarantine");
    let active_skill_dir = skills_dir.join(&final_skill_name);
    if active_skill_dir.exists() {
        return Err(PromotionError::new(
            "FileExists",
            format!(
                "Active skill already exists: {}",
                active_skill_dir.display()
            ),
            "",
        ));
    }
    let quarantine_skill_dir = quarantine_dir.join(&final_skill_name);
    if quarantine_skill_dir.exists() {
        return Err(PromotionError::new(
            "FileExists",
            format!(
                "Quarantine skill already exists: {}",
                quarantine_skill_dir.display()
            ),
            "",
        ));
    }
    let candidate = candidate_from_path(ctx, &ctx.anima_dir, &source_path, policy)
        .ok_or_else(|| PromotionError::new("PromotionFailed", "candidate unavailable", ""))?;
    if !candidate.eligible {
        return Err(PromotionError::invalid(format!(
            "Procedure is not eligible for skill promotion: {}",
            candidate.reasons.join(", ")
        )));
    }
    let meta = build_skill_metadata(
        &owner_anima,
        &final_skill_name,
        &source_path,
        &ctx.anima_dir,
        &proc_meta,
        overrides,
    );
    let body = build_skill_body(&final_skill_name, &proc_meta, &proc_body);
    fs::create_dir_all(&quarantine_skill_dir)
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    let skill_md = quarantine_skill_dir.join("SKILL.md");
    let meta_ref = meta.clone();
    write_skill_file(
        ctx,
        &skill_md,
        &meta_ref,
        &body,
        "promotion",
        true,
        "create quarantine promotion draft",
    )
    .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;

    let scan = scan_skill(&quarantine_skill_dir);
    let mut meta2 = meta;
    meta2.insert("security".into(), scan_security_metadata(ctx, &scan));
    let mut risk = meta2
        .get("risk")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let runtime_flag = runtime_approval_required(&risk, &scan);
    risk.insert("requires_human_approval".into(), Value::Bool(runtime_flag));
    meta2.insert("risk".into(), Value::Object(risk));
    let meta2_ref = meta2.clone();
    write_skill_file(
        ctx,
        &skill_md,
        &meta2_ref,
        &body,
        "promotion",
        true,
        "persist promotion scan metadata",
    )
    .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;

    let rel_procedure = rel_posix(&source_path, &ctx.anima_dir);
    let findings = scan.findings_values();
    if scan.verdict == "dangerous" || !scan.size_violations.is_empty() {
        let capture = capture_skill_document(&skill_md, &ctx.anima_dir, &ctx.data_dir);
        let _ = fs::remove_dir_all(&quarantine_skill_dir);
        if let Some(capture) = capture {
            record_skill_change(SkillChange {
                capture: &capture,
                anima_dir: &ctx.anima_dir,
                data_dir: &ctx.data_dir,
                after_text: None,
                after_exists: false,
                actor: "promotion",
                route: "promotion.remove_blocked_draft",
                reason: "scanner rejected draft",
            })
            .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
        }
        let mut audit = Map::new();
        audit.insert(
            "event_type".into(),
            Value::String("promotion_draft_blocked".into()),
        );
        audit.insert(
            "procedure_path".into(),
            Value::String(rel_procedure.clone()),
        );
        audit.insert("skill_name".into(), Value::String(final_skill_name.clone()));
        audit.insert("scan_verdict".into(), Value::String(scan.verdict.clone()));
        audit.insert(
            "size_violations".into(),
            Value::Array(
                scan.size_violations
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        append_audit(ctx, audit)
            .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
        return Ok(result_value(
            "blocked",
            &final_skill_name,
            PromotionResultFields {
                procedure_path: Some(&rel_procedure),
                quarantine_path: None,
                active_path: None,
                approval_callback_id: None,
                scan_verdict: &scan.verdict,
                requires_human_approval: true,
                message: "Dangerous or oversized promoted skill draft was blocked before quarantine.",
                findings,
                size_violations: &scan.size_violations,
            },
        ));
    }

    let rel_quarantine = rel_posix(&skill_md, &ctx.anima_dir);
    let mut audit = Map::new();
    audit.insert(
        "event_type".into(),
        Value::String("promotion_draft_created".into()),
    );
    audit.insert(
        "procedure_path".into(),
        Value::String(rel_procedure.clone()),
    );
    audit.insert("skill_name".into(), Value::String(final_skill_name.clone()));
    audit.insert("target_path".into(), Value::String(rel_quarantine.clone()));
    audit.insert("scan_verdict".into(), Value::String(scan.verdict.clone()));
    audit.insert("requires_human_approval".into(), Value::Bool(true));
    append_audit(ctx, audit)
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;

    let mut metadata = Map::new();
    metadata.insert("kind".into(), Value::String("skill_promotion".into()));
    metadata.insert("skill_name".into(), Value::String(final_skill_name.clone()));
    metadata.insert(
        "procedure_path".into(),
        Value::String(rel_procedure.clone()),
    );
    metadata.insert(
        "quarantine_path".into(),
        Value::String(rel_quarantine.clone()),
    );
    metadata.insert("scan_verdict".into(), Value::String(scan.verdict.clone()));
    let callback_id = create_interaction_request(ctx, &owner_anima, metadata)
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    register_approval_request(ctx, &final_skill_name, &callback_id)
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    Ok(result_value(
        "review",
        &final_skill_name,
        PromotionResultFields {
            procedure_path: Some(&rel_procedure),
            quarantine_path: Some(&rel_quarantine),
            active_path: None,
            approval_callback_id: Some(&callback_id),
            scan_verdict: &scan.verdict,
            requires_human_approval: true,
            message: "Quarantine skill draft created. Human approval is required before activation.",
            findings,
            size_violations: &scan.size_violations,
        },
    ))
}

fn register_approval_request(
    ctx: &ToolCtx,
    skill_name: &str,
    callback_id: &str,
) -> anyhow::Result<()> {
    let final_skill_name = safe_skill_name(Some(&Value::String(skill_name.to_string())))
        .map_err(|e| anyhow::anyhow!(e.message))?;
    let skill_md = ctx
        .anima_dir
        .join("skills")
        .join("quarantine")
        .join(&final_skill_name)
        .join("SKILL.md");
    if !skill_md.exists() {
        return Err(anyhow::anyhow!(
            "Quarantine skill not found: {}",
            skill_md.display()
        ));
    }
    let text = fs::read_to_string(&skill_md)?;
    let (mut meta, body) = parse_frontmatter(&text);
    meta.insert(
        "approval_callback_id".into(),
        Value::String(callback_id.to_string()),
    );
    let meta_ref = meta.clone();
    write_skill_file(
        ctx,
        &skill_md,
        &meta_ref,
        &body,
        "promotion",
        true,
        "register human approval request",
    )?;
    Ok(())
}

fn approve_skill(
    ctx: &ToolCtx,
    skill_name_arg: &str,
    approval_callback_id: &str,
    approved_by: Option<&str>,
) -> Result<Value, PromotionError> {
    let owner_anima = ctx
        .anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let final_skill_name = safe_skill_name(Some(&Value::String(skill_name_arg.to_string())))?;
    let skills_dir = ctx.anima_dir.join("skills");
    let quarantine_skill_dir = skills_dir.join("quarantine").join(&final_skill_name);
    let quarantine_skill_md = quarantine_skill_dir.join("SKILL.md");
    if !quarantine_skill_md.exists() {
        return Err(PromotionError::new(
            "FileNotFound",
            format!(
                "Quarantine skill not found: {}",
                quarantine_skill_md.display()
            ),
            "",
        ));
    }
    let active_skill_dir = skills_dir.join(&final_skill_name);
    if active_skill_dir.exists() {
        return Err(PromotionError::new(
            "FileExists",
            format!(
                "Active skill already exists: {}",
                active_skill_dir.display()
            ),
            "",
        ));
    }
    let text = fs::read_to_string(&quarantine_skill_md)
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    let (mut meta, body) = parse_frontmatter(&text);
    let stored_callback_id = as_optional_str(meta.get("approval_callback_id"));
    if approval_callback_id.is_empty() {
        return Err(PromotionError::new(
            "ApprovalRequired",
            "approval_callback_id is required",
            "Wait for the interactive approval to be resolved, then retry with approval_callback_id",
        ));
    }
    let Some(stored_callback_id) = stored_callback_id else {
        return Err(PromotionError::new(
            "ApprovalRequired",
            "Quarantine skill has no registered approval_callback_id",
            "Wait for the interactive approval to be resolved, then retry with approval_callback_id",
        ));
    };
    if stored_callback_id != approval_callback_id {
        return Err(PromotionError::new(
            "ApprovalMismatch",
            "approval_callback_id does not match quarantine skill metadata",
            "",
        ));
    }
    let (actor, _source) =
        verify_approval(ctx, approval_callback_id, &owner_anima, &final_skill_name)?;
    if let Some(given) = approved_by
        && given != actor
    {
        return Err(PromotionError::new(
            "ApprovalMismatch",
            "approved_by does not match approval actor",
            "",
        ));
    }
    let approved_by = actor;
    let scan = scan_skill(&quarantine_skill_dir);
    if scan.verdict == "dangerous" || !scan.size_violations.is_empty() {
        return Err(PromotionError::invalid(
            "Dangerous or oversized quarantine skill cannot be approved",
        ));
    }
    meta.insert("security".into(), scan_security_metadata(ctx, &scan));
    meta.insert("trust_level".into(), Value::String("trusted".into()));
    meta.insert("promotion_status".into(), Value::String("active".into()));
    meta.insert("approved_by".into(), Value::String(approved_by.clone()));
    meta.insert("approved_at".into(), Value::String(ctx_now_iso(ctx)));
    let mut risk = meta
        .get("risk")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(Map::new);
    let runtime_flag = runtime_approval_required(&risk, &scan);
    risk.insert("requires_human_approval".into(), Value::Bool(runtime_flag));
    meta.insert("risk".into(), Value::Object(risk.clone()));
    let meta_ref = meta.clone();
    write_skill_file(
        ctx,
        &quarantine_skill_md,
        &meta_ref,
        &body,
        &approved_by,
        true,
        "human approved promotion",
    )
    .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    if let Some(parent) = active_skill_dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    }
    let active_capture = capture_skill_document(
        &active_skill_dir.join("SKILL.md"),
        &ctx.anima_dir,
        &ctx.data_dir,
    );
    let quarantine_capture =
        capture_skill_document(&quarantine_skill_md, &ctx.anima_dir, &ctx.data_dir);
    let approved_text = fs::read_to_string(&quarantine_skill_md)
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    fs::rename(&quarantine_skill_dir, &active_skill_dir)
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    if let Some(capture) = active_capture {
        record_skill_change(SkillChange {
            capture: &capture,
            anima_dir: &ctx.anima_dir,
            data_dir: &ctx.data_dir,
            after_text: Some(&approved_text),
            after_exists: true,
            actor: &approved_by,
            route: "promotion.approve_move_in",
            reason: "move approved skill into active catalog",
        })
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    }
    if let Some(capture) = quarantine_capture {
        record_skill_change(SkillChange {
            capture: &capture,
            anima_dir: &ctx.anima_dir,
            data_dir: &ctx.data_dir,
            after_text: None,
            after_exists: false,
            actor: &approved_by,
            route: "promotion.approve_move_out",
            reason: "move approved skill into active catalog",
        })
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    }
    let source_origin = meta
        .get("source")
        .and_then(Value::as_object)
        .and_then(|s| s.get("origin"))
        .map(py_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "manual".to_string());
    let rel_active = format!("skills/{final_skill_name}/SKILL.md");
    let now_iso = ctx_now_iso(ctx);
    let _ = usage::record_event(
        &ctx.anima_dir,
        UsageEvent {
            ts: &now_iso,
            skill_name: &final_skill_name,
            event_type: "create",
            is_common: false,
            is_procedure: false,
            reference: Some(&rel_active),
            notes: Some("procedure_promotion_approved"),
            source_origin: Some(&source_origin),
        },
    );
    let callback_stored = meta
        .get("approval_callback_id")
        .and_then(Value::as_str)
        .unwrap_or(approval_callback_id);
    let mut audit = Map::new();
    audit.insert(
        "event_type".into(),
        Value::String("promotion_approved".into()),
    );
    audit.insert("skill_name".into(), Value::String(final_skill_name.clone()));
    audit.insert("target_path".into(), Value::String(rel_active.clone()));
    audit.insert("approved_by".into(), Value::String(approved_by.clone()));
    audit.insert(
        "approval_callback_id".into(),
        Value::String(callback_stored.to_string()),
    );
    audit.insert("scan_verdict".into(), Value::String(scan.verdict.clone()));
    append_audit(ctx, audit)
        .map_err(|e| PromotionError::new("PromotionFailed", e.to_string(), ""))?;
    let requires = risk
        .get("requires_human_approval")
        .map(py_bool)
        .unwrap_or(false);
    Ok(result_value(
        "active",
        &final_skill_name,
        PromotionResultFields {
            procedure_path: None,
            quarantine_path: None,
            active_path: Some(&rel_active),
            approval_callback_id: Some(callback_stored),
            scan_verdict: &scan.verdict,
            requires_human_approval: requires,
            message: "Skill approved and activated.",
            findings: scan.findings_values(),
            size_violations: &scan.size_violations,
        },
    ))
}

fn promote_error_result(err: PromotionError) -> String {
    crate::rt::mcp::memory::error_result(&err.error_type, &err.message, &err.suggestion)
}

pub(crate) fn handle_promote_procedure_to_skill(
    ctx: &mut ToolCtx,
    args: &Value,
) -> anyhow::Result<String> {
    let action_value = args
        .get("action")
        .cloned()
        .unwrap_or_else(|| Value::String("draft".into()));
    let action = py_str(&action_value);
    let policy = PromotionPolicy::from_config(&ctx.data_dir);
    if action == "draft" {
        let rel_path_val = args
            .get("path")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        let rel_path = py_str(&rel_path_val);
        if !py_truthy(&rel_path_val) || rel_path.is_empty() {
            return Ok(promote_error_result(PromotionError::invalid(
                "path is required for action=draft",
            )));
        }
        let mut overrides = Map::new();
        for key in [
            "description",
            "use_when",
            "trigger_phrases",
            "negative_phrases",
            "domains",
            "tags",
            "risk",
        ] {
            if let Some(v) = args.get(key) {
                overrides.insert(key.to_string(), v.clone());
            }
        }
        let result = match create_quarantine_skill(
            ctx,
            &rel_path,
            args.get("skill_name"),
            &overrides,
            &policy,
        ) {
            Ok(v) => v,
            Err(err) => return Ok(promote_error_result(err)),
        };
        return Ok(serialize_json(&result, Some(2), false));
    }
    if action == "approve" {
        let skill_name = args.get("skill_name").map(py_str).unwrap_or_default();
        if skill_name.is_empty() {
            return Ok(promote_error_result(PromotionError::new(
                "InvalidArguments",
                "skill_name is required for action=approve",
                "",
            )));
        }
        let callback_id = args
            .get("approval_callback_id")
            .map(py_str)
            .unwrap_or_default();
        if callback_id.is_empty() {
            return Ok(promote_error_result(PromotionError::new(
                "InvalidArguments",
                "approval_callback_id is required for action=approve",
                "",
            )));
        }
        if let Err(err) = verify_approval(ctx, &callback_id, &ctx.anima, &skill_name) {
            return Ok(promote_error_result(err));
        }
        // `_approve_skill` derives `approved_by` from the verified approval actor.
        let result = match approve_skill(ctx, &skill_name, &callback_id, None) {
            Ok(v) => v,
            Err(err) => return Ok(promote_error_result(err)),
        };
        return Ok(serialize_json(&result, Some(2), false));
    }
    Ok(promote_error_result(PromotionError::new(
        "InvalidArguments",
        format!("Unsupported action: {action}"),
        "Use action='draft' or action='approve'",
    )))
}
