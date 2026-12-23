//! Chat reply normalization, emotion tags, and image artifact resolution, ported from v1
//! `core/anima/response_normalize.py`, `emotion_tag.py`, and `image_artifacts.py`.

use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// ── Response normalization ──────────────────────────────────────────────────

fn extract_json_candidate(raw_text: &str) -> Option<String> {
    let text = raw_text.trim();
    if text.is_empty() {
        return None;
    }
    if text.starts_with("```") && text.ends_with("```") {
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() < 3 || lines.last().map(|l| l.trim()) != Some("```") {
            return None;
        }
        let body_lines = &lines[1..lines.len() - 1];
        if body_lines
            .iter()
            .any(|line| line.trim_start().starts_with("```"))
        {
            return None;
        }
        let body = body_lines.join("\n").trim().to_string();
        if body.starts_with('{') && body.ends_with('}') {
            return Some(body);
        }
        return None;
    }
    if text.starts_with('{') && text.ends_with('}') {
        return Some(text.to_string());
    }
    None
}

fn load_json_object(raw_text: &str) -> Option<Map<String, Value>> {
    let candidate = extract_json_candidate(raw_text)?;
    match serde_json::from_str::<Value>(&candidate) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn coerce_mapping(value: Option<&Value>) -> Option<Map<String, Value>> {
    match value? {
        Value::Object(map) => Some(map.clone()),
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => Some(map),
            _ => None,
        },
        _ => None,
    }
}

fn extract_tool_call_text(payload: &Map<String, Value>) -> Option<String> {
    if let Some(function) = payload.get("function")
        && let Some(nested) = coerce_mapping(Some(function))
        && let Some(text) = extract_tool_call_text(&nested)
    {
        return Some(text);
    }
    let name = payload
        .get("name")
        .map(|v| value_to_python_str(v).trim().to_string())
        .unwrap_or_default();
    let args = coerce_mapping(payload.get("arguments")).unwrap_or_default();
    if name == "post_channel"
        && let Some(text) = args.get("text").and_then(value_truthy_string)
    {
        return Some(text.trim().to_string());
    }
    if name == "send_message"
        && let Some(text) = args.get("content").and_then(value_truthy_string)
    {
        return Some(text.trim().to_string());
    }
    None
}

fn value_truthy_string(value: &Value) -> Option<String> {
    let text = value_to_python_str(value);
    if text.is_empty() { None } else { Some(text) }
}

fn value_to_python_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn format_status(status: &str) -> &str {
    match status {
        "idle" => "待機中",
        "busy" => "処理中",
        "running" => "実行中",
        "ok" => "正常",
        other => other,
    }
}

fn extract_status_summary(payload: &Map<String, Value>) -> Option<String> {
    let status_keys = [
        "status",
        "file_access_verified",
        "paths_verified",
        "access_method",
        "last_verified_file",
        "note",
    ];
    if !status_keys.iter().any(|key| payload.contains_key(*key)) {
        return None;
    }
    let mut lines = Vec::new();
    if let Some(Value::String(status)) = payload.get("status") {
        let trimmed = status.trim();
        if !trimmed.is_empty() {
            lines.push(format!("状態: {}", format_status(trimmed)));
        }
    }
    if let Some(Value::Bool(verified)) = payload.get("file_access_verified") {
        lines.push(format!(
            "ファイルアクセス確認: {}",
            if *verified { "可能" } else { "未確認" }
        ));
    }
    if let Some(Value::String(method)) = payload.get("access_method") {
        let trimmed = method.trim();
        if !trimmed.is_empty() {
            lines.push(format!("確認方法: {trimmed}"));
        }
    }
    if let Some(Value::String(last)) = payload.get("last_verified_file") {
        let trimmed = last.trim();
        if !trimmed.is_empty() {
            lines.push(format!("最終確認ファイル: {trimmed}"));
        }
    }
    if let Some(Value::Array(paths)) = payload.get("paths_verified")
        && !paths.is_empty()
    {
        lines.push("確認済みパス:".to_string());
        for path in paths {
            if let Value::String(text) = path
                && !text.trim().is_empty()
            {
                lines.push(format!("- {text}"));
            }
        }
    }
    if let Some(Value::String(note)) = payload.get("note") {
        let trimmed = note.trim();
        if !trimmed.is_empty() {
            lines.push(format!("補足: {trimmed}"));
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn extract_error_summary(payload: &Map<String, Value>) -> Option<String> {
    let status = payload.get("status");
    let status_is_error = matches!(status, Some(Value::String(s)) if s == "error");
    let error_type = payload.get("error_type");
    let message = payload.get("message");
    let has_error_type = error_type.map(truthy_value).unwrap_or(false);
    let has_message = message.map(truthy_value).unwrap_or(false);
    if !status_is_error && !has_error_type && !has_message {
        return None;
    }
    let mut lines = Vec::new();
    if has_error_type {
        let value = error_type.map(value_to_python_str).unwrap_or_default();
        lines.push(format!("エラー種別: {value}"));
    }
    if let Some(Value::String(msg)) = message {
        let trimmed = msg.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_string());
        }
    } else if status_is_error {
        lines.push("エラーが発生しました。".to_string());
    }
    if let Some(Value::String(suggestion)) = payload.get("suggestion") {
        let trimmed = suggestion.trim();
        if !trimmed.is_empty() {
            lines.push(format!("対処候補: {trimmed}"));
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn truthy_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// v1 `normalize_user_facing_response_text`.
pub fn normalize_user_facing_response_text(raw_text: &str) -> String {
    let Some(payload) = load_json_object(raw_text) else {
        return raw_text.to_string();
    };
    if payload.is_empty() {
        return raw_text.to_string();
    }
    if let Some(tool_text) = extract_tool_call_text(&payload)
        && !tool_text.is_empty()
    {
        return tool_text;
    }
    if let Some(error_summary) = extract_error_summary(&payload) {
        return error_summary;
    }
    if let Some(status_summary) = extract_status_summary(&payload) {
        return status_summary;
    }
    raw_text.to_string()
}

// ── Emotion tag ─────────────────────────────────────────────────────────────

const VALID_EMOTIONS: [&str; 7] = [
    "neutral",
    "smile",
    "laugh",
    "troubled",
    "surprised",
    "thinking",
    "embarrassed",
];

fn emotion_pattern() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::RegexBuilder::new(r"<!--\s*emotion:\s*(\{.*?\})\s*(?:-->)?")
            .dot_matches_new_line(true)
            .build()
            .expect("valid emotion regex")
    })
}

fn parse_emotion(raw: &str) -> String {
    let mut emotion = String::new();
    if let Ok(Value::Object(meta)) = serde_json::from_str::<Value>(raw) {
        if let Some(Value::String(value)) = meta.get("emotion") {
            emotion = value.clone();
        } else if let Some(Value::String(value)) = meta.get("emotion") {
            emotion = value.clone();
        }
    }
    if emotion.is_empty() {
        static FALLBACK: OnceLock<regex::Regex> = OnceLock::new();
        let re = FALLBACK.get_or_init(|| {
            regex::Regex::new(r#""emotion"\s*:\s*"([^"]+)""#).expect("valid fallback emotion regex")
        });
        if let Some(captures) = re.captures(raw)
            && let Some(value) = captures.get(1)
        {
            emotion = value.as_str().to_string();
        }
    }
    if VALID_EMOTIONS.contains(&emotion.as_str()) {
        emotion
    } else {
        "neutral".to_string()
    }
}

/// v1 `extract_emotion`: returns `(clean_text, emotion)`.
pub fn extract_emotion(response_text: &str) -> (String, String) {
    if response_text.is_empty() {
        return (response_text.to_string(), "neutral".to_string());
    }
    let re = emotion_pattern();
    let Some(captures) = re.captures(response_text) else {
        return (response_text.to_string(), "neutral".to_string());
    };
    let raw = captures.get(1).map(|m| m.as_str()).unwrap_or("");
    let emotion = parse_emotion(raw);
    let clean = re.replace_all(response_text, "").trim_end().to_string();
    (clean, emotion)
}

// ── Image artifacts ─────────────────────────────────────────────────────────

const MAX_ARTIFACTS_PER_RESPONSE: usize = 5;
const MAX_LOCAL_IMAGE_SIZE: u64 = 50 * 1024 * 1024;

fn image_path_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::RegexBuilder::new(
            r"(?:assets|attachments)/[A-Za-z0-9._/\-]+\.(?:png|jpe?g|gif|webp)",
        )
        .case_insensitive(true)
        .build()
        .expect("valid image path regex")
    })
}

fn image_ext_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::RegexBuilder::new(r"\.(?:png|jpe?g|gif|webp)(?:$|\?)")
            .case_insensitive(true)
            .build()
            .expect("valid image ext regex")
    })
}

fn md_image_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"!\[([^\]]*)\]\(((?:file://)?/[^)\s]+)\)").expect("valid md image regex")
    })
}

type ArtifactInput = (String, String, String); // tool_name, path, url

fn is_allowed_searched_url(value: &str) -> bool {
    if !value.starts_with("https://") || !image_ext_re().is_match(value) {
        return false;
    }
    let rest = &value["https://".len()..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port
        .split(':')
        .next()
        .unwrap_or(host_port)
        .to_lowercase();
    if host.is_empty() {
        return false;
    }
    const ALLOWED: [&str; 4] = [
        "cdn.search.brave.com",
        "images.unsplash.com",
        "images.pexels.com",
        "upload.wikimedia.org",
    ];
    ALLOWED
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn append_artifact(
    artifacts: &mut Vec<Value>,
    seen: &mut HashSet<(String, String, String)>,
    tool_name: &str,
    path: &str,
    url: &str,
    source: &str,
) {
    if artifacts.len() >= MAX_ARTIFACTS_PER_RESPONSE {
        return;
    }
    let clean_path = path.trim().to_string();
    let clean_url = url.trim().to_string();
    if clean_path.is_empty() && clean_url.is_empty() {
        return;
    }
    let key = (source.to_string(), clean_path.clone(), clean_url.clone());
    if !seen.insert(key) {
        return;
    }
    let trust = if source == "generated" {
        "trusted"
    } else {
        "untrusted"
    };
    let mut item = Map::new();
    item.insert("type".into(), Value::String("image".into()));
    item.insert("source".into(), Value::String(source.to_string()));
    item.insert("trust".into(), Value::String(trust.to_string()));
    item.insert(
        "provider".into(),
        Value::String(if tool_name.is_empty() {
            "unknown".to_string()
        } else {
            tool_name.to_string()
        }),
    );
    if !clean_path.is_empty() {
        item.insert("path".into(), Value::String(clean_path));
    }
    if !clean_url.is_empty() {
        item.insert("url".into(), Value::String(clean_url));
    }
    artifacts.push(Value::Object(item));
}

fn walk_image_value(
    value: &Value,
    tool_name: &str,
    artifacts: &mut Vec<Value>,
    seen: &mut HashSet<(String, String, String)>,
) {
    if artifacts.len() >= MAX_ARTIFACTS_PER_RESPONSE {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                let key_l = key.to_lowercase();
                if let Value::String(text) = val {
                    if ["path", "file", "filepath", "asset_path"].contains(&key_l.as_str()) {
                        if image_path_re().is_match(text) {
                            append_artifact(artifacts, seen, tool_name, text, "", "generated");
                        }
                    } else if ["url", "image_url", "thumbnail", "src"].contains(&key_l.as_str())
                        && is_allowed_searched_url(text)
                    {
                        append_artifact(artifacts, seen, tool_name, "", text, "searched");
                    }
                } else {
                    walk_image_value(val, tool_name, artifacts, seen);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                walk_image_value(item, tool_name, artifacts, seen);
            }
        }
        Value::String(text) => {
            let stripped = text.trim();
            if (stripped.starts_with('{') || stripped.starts_with('['))
                && let Ok(parsed) = serde_json::from_str::<Value>(stripped)
            {
                walk_image_value(&parsed, tool_name, artifacts, seen);
            }
        }
        _ => {}
    }
}

/// v1 `extract_image_artifacts_from_tool_records`.
pub fn extract_image_artifacts_from_tool_records(tool_call_records: &[Value]) -> Vec<Value> {
    if tool_call_records.is_empty() {
        return Vec::new();
    }
    let mut artifacts: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    for record in tool_call_records {
        let tool_name = record
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let result_summary = record.get("result_summary").cloned().unwrap_or(Value::Null);
        walk_image_value(&result_summary, &tool_name, &mut artifacts, &mut seen);
        if tool_name == "image_gen" {
            let summary_text = match &result_summary {
                Value::String(s) => s.clone(),
                other => value_to_python_str(other),
            };
            for m in image_path_re().find_iter(&summary_text) {
                append_artifact(
                    &mut artifacts,
                    &mut seen,
                    &tool_name,
                    m.as_str(),
                    "",
                    "generated",
                );
            }
        }
    }
    artifacts
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            out.push(value);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_local_path(raw: &str) -> Option<PathBuf> {
    let mut s = raw.trim().to_string();
    if let Some(rest) = s.strip_prefix("file://") {
        s = percent_decode(rest);
    }
    let path = PathBuf::from(&s);
    if !path.is_absolute() {
        return None;
    }
    let suffix = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_lowercase()))
        .unwrap_or_default();
    if ![".png", ".jpg", ".jpeg", ".gif", ".webp"].contains(&suffix.as_str()) {
        return None;
    }
    if path.is_symlink() {
        return None;
    }
    Some(path)
}

fn safe_attachment_name(dest_dir: &Path, original_name: &str) -> String {
    let original_path = Path::new(original_name);
    let stem = original_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(original_name);
    let suffix = original_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    let mut candidate = original_name.to_string();
    let mut counter = 1;
    while dest_dir.join(&candidate).exists() {
        candidate = format!("{stem}_{counter}{suffix}");
        counter += 1;
    }
    candidate
}

/// v1 `resolve_local_image_paths`. Returns `(rewritten_text, new_artifacts)`.
pub fn resolve_local_image_paths(text: &str, anima_dir: &Path) -> (String, Vec<Value>) {
    if !text.contains("![") {
        return (text.to_string(), Vec::new());
    }
    let attachments_dir = anima_dir.join("attachments");
    let mut artifacts: Vec<Value> = Vec::new();
    let mut copied: HashMap<String, String> = HashMap::new();
    let re = md_image_re();
    let rewritten = re.replace_all(text, |captures: &regex::Captures<'_>| {
        if artifacts.len() >= MAX_ARTIFACTS_PER_RESPONSE {
            return captures
                .get(0)
                .map(|m| m.as_str())
                .unwrap_or("")
                .to_string();
        }
        let alt = captures.get(1).map(|m| m.as_str()).unwrap_or("");
        let raw_src = captures.get(2).map(|m| m.as_str()).unwrap_or("");
        let Some(local_path) = extract_local_path(raw_src) else {
            return captures
                .get(0)
                .map(|m| m.as_str())
                .unwrap_or("")
                .to_string();
        };
        if !local_path.is_file() {
            return captures
                .get(0)
                .map(|m| m.as_str())
                .unwrap_or("")
                .to_string();
        }
        match fs::metadata(&local_path) {
            Ok(meta) if meta.len() <= MAX_LOCAL_IMAGE_SIZE => {}
            _ => {
                return captures
                    .get(0)
                    .map(|m| m.as_str())
                    .unwrap_or("")
                    .to_string();
            }
        }
        let cache_key = local_path.to_string_lossy().into_owned();
        let rel = if let Some(existing) = copied.get(&cache_key) {
            existing.clone()
        } else {
            if fs::create_dir_all(&attachments_dir).is_err() {
                return captures
                    .get(0)
                    .map(|m| m.as_str())
                    .unwrap_or("")
                    .to_string();
            }
            let original_name = local_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("image");
            let dest_name = safe_attachment_name(&attachments_dir, original_name);
            let dest = attachments_dir.join(&dest_name);
            if fs::copy(&local_path, &dest).is_err() {
                return captures
                    .get(0)
                    .map(|m| m.as_str())
                    .unwrap_or("")
                    .to_string();
            }
            let rel = format!("attachments/{dest_name}");
            copied.insert(cache_key, rel.clone());
            let mut item = Map::new();
            item.insert("type".into(), Value::String("image".into()));
            item.insert("source".into(), Value::String("local_file".into()));
            item.insert("trust".into(), Value::String("trusted".into()));
            item.insert("provider".into(), Value::String("filesystem".into()));
            item.insert("path".into(), Value::String(rel.clone()));
            artifacts.push(Value::Object(item));
            rel
        };
        format!("![{alt}]({rel})")
    });
    (rewritten.into_owned(), artifacts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_tool_and_error_payloads() {
        assert_eq!(
            normalize_user_facing_response_text(
                r#"{"function":{"name":"send_message","arguments":{"content":"  hi  "}}}"#
            ),
            "hi"
        );
        assert_eq!(
            normalize_user_facing_response_text(
                r#"{"status":"error","error_type":"E","suggestion":"try"}"#
            ),
            "エラー種別: E\nエラーが発生しました。\n対処候補: try"
        );
        assert_eq!(
            normalize_user_facing_response_text(r#"{"status":"ok","file_access_verified":true}"#),
            "状態: 正常\nファイルアクセス確認: 可能"
        );
        assert_eq!(
            normalize_user_facing_response_text("plain text"),
            "plain text"
        );
    }

    #[test]
    fn emotion_tag_is_stripped_and_validated() {
        assert_eq!(
            extract_emotion("hello\n<!-- emotion: {\"emotion\": \"smile\"} -->"),
            ("hello".to_string(), "smile".to_string())
        );
        assert_eq!(
            extract_emotion("hello"),
            ("hello".to_string(), "neutral".to_string())
        );
    }
}
