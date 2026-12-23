//! Port of v1 `core/skills/curator.py` and `reference_rewriter.py`.
use crate::rt::memory::frontmatter::parse_frontmatter;
use crate::rt::state::serialize_json;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const LIFECYCLE_STATES: [&str; 6] = [
    "active", "review", "stale", "archived", "blocked", "deleted",
];

#[derive(Debug, Clone)]
pub(crate) struct CuratorEvent {
    pub ts: String,
    pub event_type: String,
    pub skill_name: String,
    pub from_state: Option<String>,
    pub to_state: Option<String>,
    pub reason: String,
    pub actor: String,
    pub related_skill: Option<String>,
    pub absorbed_into: Option<String>,
    pub proposal_path: Option<String>,
}

impl CuratorEvent {
    /// Pydantic-style compact JSON (no spaces after separators, None fields kept).
    pub(crate) fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("ts".into(), Value::String(self.ts.clone()));
        map.insert("event_type".into(), Value::String(self.event_type.clone()));
        map.insert("skill_name".into(), Value::String(self.skill_name.clone()));
        map.insert(
            "from_state".into(),
            self.from_state
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "to_state".into(),
            self.to_state
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        map.insert("reason".into(), Value::String(self.reason.clone()));
        map.insert("actor".into(), Value::String(self.actor.clone()));
        map.insert(
            "related_skill".into(),
            self.related_skill
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "absorbed_into".into(),
            self.absorbed_into
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "proposal_path".into(),
            self.proposal_path
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        Value::Object(map)
    }
}

/// Serialize like pydantic `model_dump_json`: compact separators or indent with
/// `": "`? Pydantic v2 `model_dump_json(indent=2)` emits `"key": value` with a
/// space after the colon, mirrors Python `json.dumps(..., indent=2)` but no
/// trailing spaces. Use state's pretty printer with no sorting.
pub(crate) fn pydantic_json(value: &Value, indent: Option<usize>) -> String {
    match indent {
        None => pydantic_compact(value),
        Some(_) => serialize_json(value, indent, false),
    }
}

fn pydantic_compact(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(pydantic_compact).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()),
                        pydantic_compact(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Replay {
    pub events: Vec<CuratorEvent>,
    pub states: Vec<(String, String)>,
    pub absorbed: Vec<(String, Option<String>)>,
}

fn state_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join("state").join("skill_curator.jsonl")
}

pub(crate) fn replay_state(anima_dir: &Path) -> Replay {
    let mut replay = Replay::default();
    let Ok(text) = fs::read_to_string(state_path(anima_dir)) else {
        return replay;
    };
    for raw in text.lines() {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let event_type = obj
            .get("event_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let skill_name = obj
            .get("skill_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let from_state = obj
            .get("from_state")
            .and_then(Value::as_str)
            .map(str::to_string);
        let to_state = obj
            .get("to_state")
            .and_then(Value::as_str)
            .map(str::to_string);
        if (from_state.is_some()
            && !LIFECYCLE_STATES.contains(&from_state.as_deref().unwrap_or("")))
            || (to_state.is_some()
                && !LIFECYCLE_STATES.contains(&to_state.as_deref().unwrap_or("")))
        {
            continue;
        }
        let absorbed_into = obj
            .get("absorbed_into")
            .and_then(Value::as_str)
            .map(str::to_string);
        let event = CuratorEvent {
            ts: obj
                .get("ts")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            event_type: event_type.clone(),
            skill_name: skill_name.clone(),
            from_state,
            to_state: to_state.clone(),
            reason: obj
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            actor: obj
                .get("actor")
                .and_then(Value::as_str)
                .unwrap_or("curator")
                .to_string(),
            related_skill: obj
                .get("related_skill")
                .and_then(Value::as_str)
                .map(str::to_string),
            absorbed_into: absorbed_into.clone(),
            proposal_path: obj
                .get("proposal_path")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        if event_type == "state_changed"
            && let Some(ref state) = to_state
        {
            set_state(&mut replay, &skill_name, state);
            set_absorbed(&mut replay, &skill_name, absorbed_into);
        }
        replay.events.push(event);
    }
    replay
}

fn set_state(replay: &mut Replay, name: &str, state: &str) {
    if let Some(entry) = replay.states.iter_mut().find(|(n, _)| n == name) {
        entry.1 = state.to_string();
    } else {
        replay.states.push((name.to_string(), state.to_string()));
    }
}

fn set_absorbed(replay: &mut Replay, name: &str, value: Option<String>) {
    if let Some(entry) = replay.absorbed.iter_mut().find(|(n, _)| n == name) {
        entry.1 = value;
    } else {
        replay.absorbed.push((name.to_string(), value));
    }
}

pub(crate) fn state_for(replay: &Replay, name: &str) -> String {
    replay
        .states
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, s)| s.clone())
        .unwrap_or_else(|| "active".to_string())
}

pub(crate) fn append_event(anima_dir: &Path, event: &CuratorEvent) -> anyhow::Result<()> {
    let path = state_path(anima_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let line = pydantic_json(&event.to_value(), None);
    let mut existing = fs::read_to_string(&path).unwrap_or_default();
    if !existing.is_empty() && !existing.ends_with('\n') {
        existing.push('\n');
    }
    existing.push_str(&line);
    existing.push('\n');
    fs::write(&path, existing)?;
    Ok(())
}

pub(crate) struct StateChange<'a> {
    pub skill_name: &'a str,
    pub to_state: &'a str,
    pub reason: &'a str,
    pub actor: &'a str,
    pub absorbed_into: Option<String>,
}

pub(crate) fn change_state(
    anima_dir: &Path,
    common_skills_dir: &Path,
    ts: &str,
    change: StateChange<'_>,
) -> anyhow::Result<CuratorEvent> {
    let skill_name = change.skill_name;
    let to_state = change.to_state;
    if !LIFECYCLE_STATES.contains(&to_state) {
        return Err(anyhow::anyhow!(
            "'{to_state}' is not a valid SkillLifecycleState"
        ));
    }
    let replay = replay_state(anima_dir);
    let from_state = state_for(&replay, skill_name);
    if to_state == "active" {
        assert_can_restore(anima_dir, common_skills_dir, skill_name)?;
    }
    let mut proposal_path = None;
    if matches!(to_state, "archived" | "blocked" | "deleted")
        && let Some(path) = generate_reference_rewrite_proposal(
            anima_dir,
            skill_name,
            change.absorbed_into.clone(),
            change.actor,
            ts,
        )?
    {
        proposal_path = Some(
            path.strip_prefix(anima_dir)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/")),
        );
    }
    let event = CuratorEvent {
        ts: ts.to_string(),
        event_type: "state_changed".into(),
        skill_name: skill_name.to_string(),
        from_state: Some(from_state),
        to_state: Some(to_state.to_string()),
        reason: change.reason.to_string(),
        actor: change.actor.to_string(),
        related_skill: None,
        absorbed_into: change.absorbed_into,
        proposal_path,
    };
    append_event(anima_dir, &event)?;
    Ok(event)
}

pub(crate) fn propose_state_change(
    anima_dir: &Path,
    ts: &str,
    skill_name: &str,
    to_state: &str,
    reason: &str,
    actor: &str,
    absorbed_into: Option<String>,
) -> anyhow::Result<CuratorEvent> {
    if !LIFECYCLE_STATES.contains(&to_state) {
        return Err(anyhow::anyhow!(
            "'{to_state}' is not a valid SkillLifecycleState"
        ));
    }
    let replay = replay_state(anima_dir);
    let event = CuratorEvent {
        ts: ts.to_string(),
        event_type: "state_change_proposed".into(),
        skill_name: skill_name.to_string(),
        from_state: Some(state_for(&replay, skill_name)),
        to_state: Some(to_state.to_string()),
        reason: reason.to_string(),
        actor: actor.to_string(),
        related_skill: None,
        absorbed_into,
        proposal_path: None,
    };
    append_event(anima_dir, &event)?;
    Ok(event)
}

fn assert_can_restore(
    anima_dir: &Path,
    common_skills_dir: &Path,
    skill_name: &str,
) -> anyhow::Result<()> {
    let mut paths = Vec::new();
    let skills_dir = anima_dir.join("skills");
    if let Ok(entries) = fs::read_dir(&skills_dir) {
        for entry in entries.flatten() {
            let path = entry.path().join("SKILL.md");
            if path.is_file() {
                paths.push(path);
            }
        }
    }
    if let Ok(entries) = fs::read_dir(common_skills_dir) {
        for entry in entries.flatten() {
            let path = entry.path().join("SKILL.md");
            if path.is_file() {
                paths.push(path);
            }
            if entry.path().is_dir()
                && let Ok(sub) = fs::read_dir(entry.path())
            {
                for subentry in sub.flatten() {
                    let p = subentry.path().join("SKILL.md");
                    if p.is_file() {
                        paths.push(p);
                    }
                }
            }
        }
    }
    paths.sort();
    for path in paths {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let (meta, _) = parse_frontmatter(&text);
        let name = meta.get("name").and_then(Value::as_str).unwrap_or("");
        if name != skill_name {
            continue;
        }
        let trust = meta
            .get("trust_level")
            .and_then(Value::as_str)
            .unwrap_or("trusted");
        let security = meta.get("security").and_then(Value::as_object);
        let verdict = security
            .and_then(|s| s.get("verdict"))
            .and_then(Value::as_str)
            .unwrap_or("safe");
        if trust == "blocked" || verdict == "dangerous" {
            return Err(anyhow::anyhow!(
                "Blocked or dangerous skills cannot be restored to active"
            ));
        }
        break;
    }
    Ok(())
}

fn nonempty_str_value(values: Vec<Option<&Value>>) -> bool {
    for value in values {
        match value {
            Some(Value::String(s)) if s.trim().is_empty() => {}
            Some(Value::String(_)) => return true,
            Some(Value::Array(items)) => {
                for item in items {
                    if let Value::String(s) = item
                        && !s.trim().is_empty()
                    {
                        return true;
                    }
                }
            }
            Some(Value::Null) | None => {}
            Some(other) => {
                if !other.is_null() {
                    return true;
                }
            }
        }
    }
    false
}

fn field_values<'a>(meta: &'a Map<String, Value>, key: &str) -> Vec<Option<&'a Value>> {
    let mut out = vec![meta.get(key)];
    if let Some(routing) = meta.get("routing").and_then(Value::as_object) {
        out.push(routing.get(key));
    }
    if key == "domains/tags" {
        out.push(meta.get("domains"));
        out.push(meta.get("tags"));
        if let Some(routing) = meta.get("routing").and_then(Value::as_object) {
            out.push(routing.get("domains"));
        }
    }
    out
}

pub(crate) fn generate_report(
    anima_dir: &Path,
    skill_names: &[String],
    skill_paths: &[PathBuf],
) -> Value {
    let replay = replay_state(anima_dir);
    let mut latest: Vec<(String, CuratorEvent)> = Vec::new();
    for event in &replay.events {
        if event.event_type == "state_change_proposed" || event.event_type == "state_changed" {
            if let Some(entry) = latest.iter_mut().find(|(n, _)| *n == event.skill_name) {
                entry.1 = event.clone();
            } else {
                latest.push((event.skill_name.clone(), event.clone()));
            }
        }
    }
    let pending = latest
        .iter()
        .filter(|(_, e)| e.event_type == "state_change_proposed")
        .map(|(_, e)| e.to_value())
        .collect::<Vec<_>>();
    let mut states = Map::new();
    for (name, state) in &replay.states {
        states.insert(name.clone(), Value::String(state.clone()));
    }
    let mut gaps = Map::new();
    for (name, path) in skill_names.iter().zip(skill_paths.iter()) {
        let raw = fs::read_to_string(path).unwrap_or_default();
        let (meta, _) = parse_frontmatter(&raw);
        let mut missing = Vec::new();
        if !nonempty_str_value(field_values(&meta, "trigger_phrases")) {
            missing.push(Value::String("trigger_phrases".into()));
        }
        if !nonempty_str_value(field_values(&meta, "use_when")) {
            missing.push(Value::String("use_when".into()));
        }
        if !nonempty_str_value(field_values(&meta, "domains/tags")) {
            missing.push(Value::String("domains/tags".into()));
        }
        if !missing.is_empty() {
            gaps.insert(name.clone(), Value::Array(missing));
        }
    }
    let mut report = Map::new();
    report.insert("pending_proposals".into(), Value::Array(pending));
    report.insert("states".into(), Value::Object(states));
    report.insert("metadata_gaps".into(), Value::Object(gaps));
    Value::Object(report)
}

// ── reference rewriter ─────────────────────────────────────

fn skill_ref_matches(value: &str, skill_name: &str) -> bool {
    if value == skill_name {
        return true;
    }
    let path = Path::new(value);
    let parts: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    if parts.iter().any(|p| p == "..") {
        return false;
    }
    if parts.len() == 2
        && (parts[0] == "skills" || parts[0] == "common_skills")
        && path.file_name().and_then(|s| s.to_str()) == Some(&format!("{skill_name}.md"))
    {
        return true;
    }
    if path.file_name().and_then(|s| s.to_str()) != Some("SKILL.md") {
        return false;
    }
    path.parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        == Some(skill_name)
}

fn rewrite_skill_list(values: &[String], skill_name: &str, absorbed: Option<&str>) -> Vec<String> {
    let mut result = Vec::new();
    for value in values {
        if skill_ref_matches(value, skill_name) {
            if let Some(target) = absorbed
                && !result.iter().any(|v| v == target)
            {
                result.push(target.to_string());
            }
            continue;
        }
        if !result.iter().any(|v| v == value) {
            result.push(value.clone());
        }
    }
    result
}

fn rewrite_json_value(value: &Value, skill_name: &str, absorbed: Option<&str>) -> (bool, Value) {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            let mut result = Map::new();
            for (key, item) in map {
                if matches!(key.as_str(), "skill" | "skill_name" | "skill_pointer")
                    && let Value::String(s) = item
                    && skill_ref_matches(s, skill_name)
                {
                    changed = true;
                    if let Some(target) = absorbed {
                        result.insert(key.clone(), Value::String(target.to_string()));
                    }
                    continue;
                }
                if key == "skills"
                    && let Value::Array(items) = item
                {
                    let original: Vec<String> = items
                        .iter()
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .collect();
                    let rewritten = rewrite_skill_list(&original, skill_name, absorbed);
                    if rewritten != original {
                        changed = true;
                    }
                    if !rewritten.is_empty() {
                        result.insert(
                            key.clone(),
                            Value::Array(rewritten.into_iter().map(Value::String).collect()),
                        );
                    }
                    continue;
                }
                let (child_changed, new_item) = rewrite_json_value(item, skill_name, absorbed);
                changed |= child_changed;
                result.insert(key.clone(), new_item);
            }
            (changed, Value::Object(result))
        }
        Value::Array(items) => {
            let mut changed = false;
            let mut result = Vec::new();
            for item in items {
                let (child_changed, new_item) = rewrite_json_value(item, skill_name, absorbed);
                changed |= child_changed;
                result.push(new_item);
            }
            (changed, Value::Array(result))
        }
        other => (false, other.clone()),
    }
}

fn strip_quotes(value: &str) -> String {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        if bytes[0] == bytes[value.len() - 1] && (bytes[0] == b'\'' || bytes[0] == b'"') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

fn is_inline_skills_line(stripped: &str) -> bool {
    stripped.starts_with("skills:") && stripped.contains('[') && stripped.contains(']')
}
fn is_scalar_skills_line(stripped: &str) -> bool {
    stripped.starts_with("skills:") && !stripped.contains('[') && stripped != "skills:"
}
fn is_scalar_skill_line(stripped: &str) -> bool {
    stripped.starts_with("skill:")
        || stripped.starts_with("skill_name:")
        || stripped.starts_with("skill_pointer:")
}

fn rewrite_inline_skills_line(line: &str, skill_name: &str, absorbed: Option<&str>) -> String {
    let (prefix, rest) = line.split_once(':').unwrap_or((line, ""));
    let (before, after_open) = rest.split_once('[').unwrap_or((rest, ""));
    let (inner, suffix) = after_open.split_once(']').unwrap_or((after_open, ""));
    let values: Vec<String> = inner
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(strip_quotes)
        .collect();
    let rewritten = rewrite_skill_list(&values, skill_name, absorbed);
    if rewritten.is_empty() {
        return String::new();
    }
    let joined = rewritten
        .iter()
        .map(|v| format!("\"{v}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{prefix}:{before}[{joined}]{suffix}")
}

fn rewrite_scalar_skill_line(line: &str, skill_name: &str, absorbed: Option<&str>) -> String {
    let (prefix, value) = line.split_once(':').unwrap_or((line, ""));
    let current = strip_quotes(value.trim());
    if !skill_ref_matches(&current, skill_name) {
        return line.to_string();
    }
    match absorbed {
        Some(target) if !target.is_empty() => format!("{prefix}: {target}"),
        _ => String::new(),
    }
}

fn rewrite_scalar_skills_line(line: &str, skill_name: &str, absorbed: Option<&str>) -> String {
    let (prefix, value) = line.split_once(':').unwrap_or((line, ""));
    let raw = value.trim();
    let values: Vec<String> = if raw.contains(',') {
        raw.split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(strip_quotes)
            .collect()
    } else {
        vec![strip_quotes(raw)]
    };
    let rewritten = rewrite_skill_list(&values, skill_name, absorbed);
    if rewritten == values {
        return line.to_string();
    }
    if rewritten.is_empty() {
        return String::new();
    }
    format!("{prefix}: {}", rewritten.join(", "))
}

fn rewrite_skills_block(block: &[String], skill_name: &str, absorbed: Option<&str>) -> Vec<String> {
    let header = &block[0];
    let indent: String = header.chars().take_while(|c| c.is_whitespace()).collect();
    let items: Vec<String> = block[1..]
        .iter()
        .filter(|line| line.trim().starts_with("- "))
        .map(|line| strip_quotes(line.trim()[2..].trim()))
        .collect();
    let rewritten = rewrite_skill_list(&items, skill_name, absorbed);
    if rewritten.is_empty() {
        return Vec::new();
    }
    let mut out = vec![header.clone()];
    for item in rewritten {
        out.push(format!("{indent}  - {item}"));
    }
    out
}

fn rewrite_yamlish_text(text: &str, skill_name: &str, absorbed: Option<&str>) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut changed = false;
    let block_re = Regex::new(r"^\s*skills:\s*$").unwrap();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let stripped = line.trim();
        if is_inline_skills_line(stripped) {
            let new_line = rewrite_inline_skills_line(line, skill_name, absorbed);
            changed |= new_line != line;
            if !new_line.is_empty() {
                out.push(new_line);
            }
            i += 1;
            continue;
        }
        if is_scalar_skills_line(stripped) {
            let new_line = rewrite_scalar_skills_line(line, skill_name, absorbed);
            changed |= new_line != line;
            if !new_line.is_empty() {
                out.push(new_line);
            }
            i += 1;
            continue;
        }
        if block_re.is_match(line) {
            let mut block = vec![line.to_string()];
            let mut j = i + 1;
            while j < lines.len() {
                let s = lines[j].trim();
                if s.starts_with("- ") || s.is_empty() {
                    block.push(lines[j].to_string());
                    j += 1;
                } else {
                    break;
                }
            }
            let new_block = rewrite_skills_block(&block, skill_name, absorbed);
            changed |= new_block != block;
            out.extend(new_block);
            i = j;
            continue;
        }
        if is_scalar_skill_line(stripped) {
            let new_line = rewrite_scalar_skill_line(line, skill_name, absorbed);
            changed |= new_line != line;
            if !new_line.is_empty() {
                out.push(new_line);
            }
            i += 1;
            continue;
        }
        out.push(line.to_string());
        i += 1;
    }
    if !changed {
        return text.to_string();
    }
    let suffix = if text.ends_with('\n') { "\n" } else { "" };
    format!("{}{}", out.join("\n"), suffix)
}

fn looks_jsonl(text: &str) -> bool {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    !lines.is_empty() && lines.iter().all(|l| l.starts_with('{') && l.ends_with('}'))
}

pub(crate) fn rewrite_skill_references_in_text(
    text: &str,
    skill_name: &str,
    absorbed_into: Option<&str>,
) -> String {
    let stripped = text.trim_start();
    if stripped.starts_with('{') || stripped.starts_with('[') {
        let Ok(data) = serde_json::from_str::<Value>(text) else {
            return rewrite_yamlish_text(text, skill_name, absorbed_into);
        };
        let (changed, rewritten) = rewrite_json_value(&data, skill_name, absorbed_into);
        if changed {
            return format!("{}\n", serialize_json(&rewritten, Some(2), false));
        }
        return text.to_string();
    }
    if looks_jsonl(text) {
        let mut out = Vec::new();
        let mut changed = false;
        for line in text.lines() {
            if line.trim().is_empty() {
                out.push(line.to_string());
                continue;
            }
            let Ok(data) = serde_json::from_str::<Value>(line) else {
                out.push(line.to_string());
                continue;
            };
            let (line_changed, rewritten) = rewrite_json_value(&data, skill_name, absorbed_into);
            changed |= line_changed;
            if line_changed {
                out.push(serialize_json(&rewritten, None, false));
            } else {
                out.push(line.to_string());
            }
        }
        if changed {
            let suffix = if text.ends_with('\n') { "\n" } else { "" };
            return format!("{}{}", out.join("\n"), suffix);
        }
        return text.to_string();
    }
    rewrite_yamlish_text(text, skill_name, absorbed_into)
}

fn safe_stamp(ts: &str) -> String {
    ts.replace(':', "")
        .replace('+', "_")
        .replace(['-', '.'], "")
}

fn safe_name(value: &str) -> String {
    let re = Regex::new(r"[^a-zA-Z0-9_.-]+").unwrap();
    let safe = re
        .replace_all(value, "-")
        .trim_matches(|c| c == '-' || c == '.' || c == '_')
        .to_string();
    if safe.is_empty() {
        "skill".to_string()
    } else {
        safe
    }
}

fn candidate_files(anima_dir: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![anima_dir.join("cron.md")];
    let goals_dir = anima_dir.join("goals");
    if goals_dir.is_dir() {
        let mut stack = vec![goals_dir];
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else if let Some(ext) = path.extension().and_then(|s| s.to_str())
                        && matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "md" | "json" | "jsonl" | "yaml" | "yml"
                        )
                    {
                        candidates.push(path);
                    }
                }
            }
        }
    }
    let state_dir = anima_dir.join("state");
    for name in [
        "goal_state.jsonl",
        "taskboard.json",
        "taskboard.jsonl",
        "taskboard.yaml",
        "taskboard.yml",
        "active_skills.json",
    ] {
        let path = state_dir.join(name);
        if path.is_file() {
            candidates.push(path);
        }
    }
    let mut set = BTreeSet::new();
    for path in candidates {
        set.insert(path);
    }
    set.into_iter().collect()
}

fn collect_reference_changes(
    anima_dir: &Path,
    skill_name: &str,
    absorbed_into: Option<&str>,
) -> Vec<(String, String, String)> {
    let mut changes = Vec::new();
    // Task store reference records are read through the board's SQLite store.
    // Sort task IDs to match v1 `ORDER BY task_id` determinism.
    if let Ok(board) = crate::rt::board::store::Board::open_anima_with(anima_dir, true)
        && let Ok(records) =
            board.reference_records(anima_dir.file_name().and_then(|s| s.to_str()).unwrap_or(""))
    {
        let mut ids: Vec<String> = records.keys().cloned().collect();
        ids.sort();
        for task_id in ids {
            if let Some(record) = records.get(&task_id) {
                let before = serialize_json(record, Some(2), false);
                let after = rewrite_skill_references_in_text(&before, skill_name, absorbed_into);
                if serde_json::from_str::<Value>(&after).ok().as_ref() != Some(record) {
                    changes.push((format!("task_store/{task_id}"), before, after));
                }
            }
        }
    }
    for path in candidate_files(anima_dir) {
        if !path.is_file() {
            continue;
        }
        let Ok(before) = fs::read_to_string(&path) else {
            continue;
        };
        let after = rewrite_skill_references_in_text(&before, skill_name, absorbed_into);
        if after != before {
            let relative = path
                .strip_prefix(anima_dir)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"));
            changes.push((relative, before, after));
        }
    }
    changes
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffTag {
    Equal,
    Replace,
    Delete,
    Insert,
}

#[derive(Clone)]
struct DiffOp {
    tag: DiffTag,
    i1: usize,
    i2: usize,
    j1: usize,
    j2: usize,
}

fn find_longest_match(
    a: &[&str],
    b: &[&str],
    alo: usize,
    ahi: usize,
    blo: usize,
    bhi: usize,
) -> (usize, usize, usize) {
    let n = b.len();
    let autojunk = n >= 200;
    let mut b2j: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
    for (j, elt) in b.iter().enumerate() {
        b2j.entry(*elt).or_default().push(j);
    }
    if autojunk {
        let ntest = n / 100 + 1;
        let popular: Vec<&str> = b2j
            .iter()
            .filter(|(_, indices)| indices.len() > ntest)
            .map(|(elt, _)| *elt)
            .collect();
        for elt in popular {
            b2j.remove(elt);
        }
    }
    let mut besti = alo;
    let mut bestj = blo;
    let mut bestsize = 0usize;
    let mut j2len: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for (i, a_elt) in a.iter().enumerate().take(ahi).skip(alo) {
        let mut newj2len: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::new();
        if let Some(indices) = b2j.get(*a_elt) {
            for &j in indices {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j2len.get(&j.wrapping_sub(1)).copied().unwrap_or(0) + 1;
                newj2len.insert(j, k);
                if k > bestsize {
                    besti = i + 1 - k;
                    bestj = j + 1 - k;
                    bestsize = k;
                }
            }
        }
        j2len = newj2len;
    }
    while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
        besti -= 1;
        bestj -= 1;
        bestsize += 1;
    }
    while besti + bestsize < ahi
        && bestj + bestsize < bhi
        && a[besti + bestsize] == b[bestj + bestsize]
    {
        bestsize += 1;
    }
    (besti, bestj, bestsize)
}

fn get_matching_blocks(a: &[&str], b: &[&str]) -> Vec<(usize, usize, usize)> {
    let mut queue = vec![(0usize, a.len(), 0usize, b.len())];
    let mut blocks: Vec<(usize, usize, usize)> = Vec::new();
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(a, b, alo, ahi, blo, bhi);
        if k > 0 {
            blocks.push((i, j, k));
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    blocks.sort();
    let mut non_adjacent: Vec<(usize, usize, usize)> = Vec::new();
    let mut i1 = 0usize;
    let mut j1 = 0usize;
    let mut k1 = 0usize;
    for (i2, j2, k2) in blocks {
        if i1 + k1 == i2 && j1 + k1 == j2 {
            k1 += k2;
        } else {
            if k1 > 0 {
                non_adjacent.push((i1, j1, k1));
            }
            i1 = i2;
            j1 = j2;
            k1 = k2;
        }
    }
    if k1 > 0 {
        non_adjacent.push((i1, j1, k1));
    }
    non_adjacent.push((a.len(), b.len(), 0));
    non_adjacent
}

fn get_opcodes(a: &[&str], b: &[&str]) -> Vec<DiffOp> {
    let mut answer = Vec::new();
    let mut i = 0usize;
    let mut j = 0usize;
    for (ai, bj, size) in get_matching_blocks(a, b) {
        let tag = if i < ai && j < bj {
            Some((DiffTag::Replace, i, ai, j, bj))
        } else if i < ai {
            Some((DiffTag::Delete, i, ai, j, bj))
        } else if j < bj {
            Some((DiffTag::Insert, i, ai, j, bj))
        } else {
            None
        };
        if let Some((tag, i1, i2, j1, j2)) = tag {
            answer.push(DiffOp {
                tag,
                i1,
                i2,
                j1,
                j2,
            });
        }
        i = ai + size;
        j = bj + size;
        if size > 0 {
            answer.push(DiffOp {
                tag: DiffTag::Equal,
                i1: ai,
                i2: i,
                j1: bj,
                j2: j,
            });
        }
    }
    answer
}

fn grouped_opcodes(codes: Vec<DiffOp>, n: usize) -> Vec<Vec<DiffOp>> {
    let mut codes = codes;
    if let Some(first) = codes.first_mut()
        && first.tag == DiffTag::Equal
    {
        first.i1 = first.i2.saturating_sub(n).max(first.i1);
        first.j1 = first.j2.saturating_sub(n).max(first.j1);
    }
    if let Some(last) = codes.last_mut()
        && last.tag == DiffTag::Equal
    {
        last.i2 = (last.i1 + n).min(last.i2);
        last.j2 = (last.j1 + n).min(last.j2);
    }
    let nn = n + n;
    let mut groups: Vec<Vec<DiffOp>> = Vec::new();
    let mut group: Vec<DiffOp> = Vec::new();
    for mut op in codes {
        if op.tag == DiffTag::Equal && op.i2 - op.i1 > nn {
            group.push(DiffOp {
                tag: op.tag,
                i1: op.i1,
                i2: op.i1 + n,
                j1: op.j1,
                j2: op.j1 + n,
            });
            groups.push(std::mem::take(&mut group));
            op.i1 = (op.i2 - n).max(op.i1);
            op.j1 = (op.j2 - n).max(op.j1);
        }
        group.push(op);
    }
    if !group.is_empty() && !(group.len() == 1 && group[0].tag == DiffTag::Equal) {
        groups.push(group);
    }
    groups
}

fn format_range_unified(start: usize, stop: usize) -> String {
    let beginning = start + 1;
    let length = stop - start;
    if length == 1 {
        return beginning.to_string();
    }
    if length == 0 {
        return format!("{},0", beginning - 1);
    }
    format!("{beginning},{length}")
}

fn unified_diff(path: &str, before: &str, after: &str) -> Vec<String> {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    let codes = get_opcodes(&a, &b);
    let groups = grouped_opcodes(codes, 3);
    let mut out: Vec<String> = Vec::new();
    for (idx, group) in groups.iter().enumerate() {
        if idx == 0 {
            out.push(format!("--- a/{path}"));
            out.push(format!("+++ b/{path}"));
        }
        let first = &group[0];
        let last = &group[group.len() - 1];
        out.push(format!(
            "@@ -{} +{} @@",
            format_range_unified(first.i1, last.i2),
            format_range_unified(first.j1, last.j2)
        ));
        for op in group {
            if op.tag == DiffTag::Equal {
                for line in &a[op.i1..op.i2] {
                    out.push(format!(" {line}"));
                }
            }
            if op.tag == DiffTag::Replace || op.tag == DiffTag::Delete {
                for line in &a[op.i1..op.i2] {
                    out.push(format!("-{line}"));
                }
            }
            if op.tag == DiffTag::Replace || op.tag == DiffTag::Insert {
                for line in &b[op.j1..op.j2] {
                    out.push(format!("+{line}"));
                }
            }
        }
    }
    out
}

fn render_proposal(
    old_skill: &str,
    absorbed_into: Option<&str>,
    actor: &str,
    ts: &str,
    changes: &[(String, String, String)],
) -> String {
    let mut lines = vec![
        format!("# Skill Reference Rewrite Proposal: {old_skill}"),
        String::new(),
        format!("- old_skill: {old_skill}"),
        format!("- absorbed_into: {}", absorbed_into.unwrap_or("null")),
        format!("- actor: {actor}"),
        format!("- generated_at: {ts}"),
        String::new(),
    ];
    if changes.is_empty() {
        lines.push("No references were found.".to_string());
        return format!("{}\n", lines.join("\n"));
    }
    for (path, before, after) in changes {
        lines.push(format!("## {path}"));
        lines.push(String::new());
        lines.push("```diff".to_string());
        lines.extend(unified_diff(path, before, after));
        lines.push("```".to_string());
        lines.push(String::new());
    }
    lines.join("\n")
}

pub(crate) fn generate_reference_rewrite_proposal(
    anima_dir: &Path,
    skill_name: &str,
    absorbed_into: Option<String>,
    actor: &str,
    ts: &str,
) -> anyhow::Result<Option<PathBuf>> {
    let changes = collect_reference_changes(anima_dir, skill_name, absorbed_into.as_deref());
    let proposal_dir = anima_dir
        .join("state")
        .join("skill_curator")
        .join("reference_rewrites");
    fs::create_dir_all(&proposal_dir)?;
    let filename = format!("{}_{}.md", safe_stamp(ts), safe_name(skill_name));
    let proposal_path = proposal_dir.join(filename);
    let text = render_proposal(skill_name, absorbed_into.as_deref(), actor, ts, &changes);
    fs::write(&proposal_path, text)?;
    Ok(Some(proposal_path))
}
