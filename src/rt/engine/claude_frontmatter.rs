//! Port of v1 `_update_knowledge_frontmatter` and the subset of PyYAML
//! frontmatter parsing/dumping used by Mode S PostToolUse hooks.
//!
//! v1 uses `core.memory.frontmatter.parse_frontmatter` (line-based fence scan
//! plus `yaml.safe_load`) and `yaml.dump(meta, default_flow_style=False,
//! allow_unicode=True)` (sorted keys). The Rust port has no YAML crate, so a
//! compact parser/dumper for the scalar/list/map metadata found in knowledge
//! frontmatter is implemented here.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
enum YamlValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    /// Unquoted `YYYY-MM-DD` resolved by PyYAML to `datetime.date`.
    Date(String),
    /// Unquoted date-time resolved by PyYAML to `datetime.datetime`; dumped
    /// with a space between date and time.
    Timestamp(String),
    Seq(Vec<YamlValue>),
    Map(BTreeMap<String, YamlValue>),
}

/// Update `updated_at` and increment `version` in a knowledge markdown file.
/// Returns true when the file was rewritten. Errors are swallowed like v1.
pub(crate) fn update_knowledge_frontmatter(path: &Path, now_iso: impl FnOnce() -> String) -> bool {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return false,
    };
    if !text.starts_with("---") {
        return false;
    }
    let (mut meta, body) = parse_frontmatter(&text);
    if meta.is_empty() {
        return false;
    }
    let version = match meta.get("version").cloned() {
        None => YamlValue::Int(1),
        Some(YamlValue::Int(v)) => match v.checked_add(1) {
            Some(v) => YamlValue::Int(v),
            None => return false,
        },
        Some(YamlValue::Float(v)) => YamlValue::Float(v + 1.0),
        Some(YamlValue::Bool(v)) => YamlValue::Int(if v { 2 } else { 1 }),
        Some(_) => return false,
    };
    meta.insert("updated_at".to_string(), YamlValue::Str(now_iso()));
    meta.insert("version".to_string(), version);
    let fm = dump_map(&meta, 0);
    let output = format!("---\n{fm}---\n\n{}", body.trim_start());
    crate::rt::state::atomic_write_text(path, &output, None, false).is_ok()
}

fn parse_frontmatter(text: &str) -> (BTreeMap<String, YamlValue>, String) {
    if !text.starts_with("---") {
        return (BTreeMap::new(), text.to_string());
    }
    let first_newline = text.find('\n').unwrap_or(text.len());
    let rest = if first_newline < text.len() {
        &text[first_newline + 1..]
    } else {
        ""
    };
    let mut pos = 0usize;
    let mut fence_end: Option<(usize, String)> = None;
    for line in rest.split_inclusive('\n') {
        let no_newline = line.strip_suffix('\n').unwrap_or(line);
        if let Some(after) = no_newline.strip_prefix("---")
            && after.trim().is_empty()
        {
            let yaml = &rest[..pos];
            let after_fence = &rest[pos + line.len()..];
            let body = if let Some(b) = after_fence.strip_prefix("\n\n") {
                b.to_string()
            } else if let Some(b) = after_fence.strip_prefix('\n') {
                b.to_string()
            } else {
                after_fence.to_string()
            };
            fence_end = Some((pos, body));
            let _ = yaml;
            break;
        }
        pos += line.len();
    }
    let Some((fence_pos, body)) = fence_end else {
        return (BTreeMap::new(), text.to_string());
    };
    let yaml = &rest[..fence_pos];
    if yaml.trim().is_empty() {
        return (BTreeMap::new(), body);
    }
    let map = parse_yaml_map(yaml);
    (map, body)
}

struct RawLine<'a> {
    indent: usize,
    text: &'a str,
}

fn raw_lines(yaml: &str) -> Vec<RawLine<'_>> {
    let mut out = Vec::new();
    for line in yaml.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ').count();
        out.push(RawLine {
            indent,
            text: line.trim_start(),
        });
    }
    out
}

fn parse_yaml_map(yaml: &str) -> BTreeMap<String, YamlValue> {
    let lines = raw_lines(yaml);
    if lines.is_empty() {
        return BTreeMap::new();
    }
    if lines[0].text.starts_with('-') || !lines[0].text.contains(':') {
        // `safe_load` returned a non-dict (or failed); parse_frontmatter maps
        // either to an empty dict.
        return BTreeMap::new();
    }
    let mut index = 0usize;
    let (map, _) = parse_map_block(&lines, &mut index, lines[0].indent);
    map
}

fn parse_map_block(
    lines: &[RawLine<'_>],
    index: &mut usize,
    indent: usize,
) -> (BTreeMap<String, YamlValue>, usize) {
    let mut map = BTreeMap::new();
    while *index < lines.len() {
        let line = &lines[*index];
        if line.indent < indent {
            break;
        }
        let Some(colon) = find_key_colon(line.text) else {
            *index += 1;
            continue;
        };
        let key_raw = line.text[..colon].trim();
        let key = parse_key(key_raw);
        let rest = line.text[colon + 1..].trim();
        *index += 1;
        if !rest.is_empty() {
            map.insert(key, parse_inline(rest));
            continue;
        }
        // Empty value: inspect following lines for a block sequence (same or
        // deeper indentation, as PyYAML dumps sequences at the key indent) or
        // a nested mapping deeper than the key.
        if *index < lines.len() {
            let next = &lines[*index];
            if next.text.starts_with('-') && next.indent >= indent {
                let mut seq = Vec::new();
                while *index < lines.len() {
                    let item = &lines[*index];
                    if !(item.text.starts_with('-') && item.indent >= indent) {
                        break;
                    }
                    let after = item.text[1..].trim();
                    seq.push(if after.is_empty() {
                        YamlValue::Null
                    } else {
                        parse_inline(after)
                    });
                    *index += 1;
                }
                map.insert(key, YamlValue::Seq(seq));
                continue;
            }
            if next.indent > indent {
                let (child, next_index) = parse_map_block(lines, index, next.indent);
                map.insert(key, YamlValue::Map(child));
                *index = next_index;
                continue;
            }
        }
        map.insert(key, YamlValue::Null);
    }
    (map, *index)
}

fn find_key_colon(text: &str) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    for (i, c) in text.char_indices() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ':' if !in_single && !in_double => {
                let rest = &text[i + 1..];
                if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_key(raw: &str) -> String {
    if raw.starts_with('\'') || raw.starts_with('"') || raw.starts_with('[') {
        match parse_inline(raw) {
            YamlValue::Str(s) => s,
            other => dump_scalar(&other),
        }
    } else {
        raw.to_string()
    }
}

fn parse_inline(raw: &str) -> YamlValue {
    let mut s = raw.trim();
    if s.is_empty() {
        return YamlValue::Null;
    }
    if let Some(rest) = s.strip_prefix('\'') {
        // Single-quoted scalar; `''` escapes a quote.
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    break;
                }
            } else {
                out.push(c);
            }
        }
        return YamlValue::Str(out);
    }
    if let Some(stripped) = s.strip_prefix('"') {
        // YAML double-quoted scalars are JSON-compatible for common escapes.
        if let Ok(value) = serde_json::from_str::<String>(s) {
            return YamlValue::Str(value);
        }
        // Trim a trailing comment and retry.
        if let Some(end) = s.rfind('"')
            && let Ok(value) = serde_json::from_str::<String>(&s[..=end])
        {
            return YamlValue::Str(value);
        }
        return YamlValue::Str(stripped.trim_end_matches('"').to_string());
    }
    if s.starts_with('[')
        && let Some(end) = s.rfind(']')
    {
        let inner = &s[1..end];
        if inner.trim().is_empty() {
            return YamlValue::Seq(Vec::new());
        }
        let items = split_flow(inner)
            .into_iter()
            .map(|part| parse_inline(part.trim()))
            .collect();
        return YamlValue::Seq(items);
    }
    if s.starts_with('{')
        && let Some(end) = s.rfind('}')
    {
        let inner = &s[1..end];
        let mut map = BTreeMap::new();
        if !inner.trim().is_empty() {
            for part in split_flow(inner) {
                if let Some(colon) = find_key_colon(part.trim()) {
                    let part = part.trim();
                    let key = parse_key(part[..colon].trim());
                    let value = parse_inline(part[colon + 1..].trim());
                    map.insert(key, value);
                }
            }
        }
        return YamlValue::Map(map);
    }
    // Strip an unquoted inline comment (` #...`).
    if let Some(pos) = find_comment_start(s) {
        s = s[..pos].trim_end();
    }
    let lower = s.to_ascii_lowercase();
    if matches!(lower.as_str(), "null" | "~") {
        return YamlValue::Null;
    }
    if matches!(lower.as_str(), "true" | "yes" | "on") {
        return YamlValue::Bool(true);
    }
    if matches!(lower.as_str(), "false" | "no" | "off") {
        return YamlValue::Bool(false);
    }
    if let Some(int) = parse_yaml_int(s) {
        return YamlValue::Int(int);
    }
    if let Some(float) = parse_yaml_float(s) {
        return YamlValue::Float(float);
    }
    if is_date_like(s) {
        return YamlValue::Date(s.to_string());
    }
    if is_timestamp_like(s) {
        let normalized = s.replacen(['T', 't'], " ", 1);
        return YamlValue::Timestamp(normalized);
    }
    YamlValue::Str(s.to_string())
}

fn find_comment_start(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    (0..bytes.len()).find(|&i| bytes[i] == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()))
}

fn split_flow(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0i32;
    for (i, c) in s.char_indices() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '[' | '{' if !in_single && !in_double => depth += 1,
            ']' | '}' if !in_single && !in_double => depth -= 1,
            ',' if !in_single && !in_double && depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn parse_yaml_int(s: &str) -> Option<i64> {
    let mut text = s.replace('_', "");
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text.strip_prefix('+') {
        text = rest.to_string();
    }
    if text == "-" || text == "+" {
        return None;
    }
    // Only decimal integers; reject floats/exponents and leading/trailing junk.
    if !text
        .strip_prefix('-')
        .unwrap_or(&text)
        .chars()
        .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    text.parse::<i64>().ok()
}

fn parse_yaml_float(s: &str) -> Option<f64> {
    let text = s.replace('_', "");
    if text.is_empty() {
        return None;
    }
    if !text
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'))
    {
        return None;
    }
    if !text.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    if !text.contains('.') && !text.contains('e') && !text.contains('E') {
        return None;
    }
    let value = text.parse::<f64>().ok()?;
    if value.is_finite() { Some(value) } else { None }
}

fn is_date_like(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn is_timestamp_like(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 19
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && matches!(b[10], b'T' | b't' | b' ')
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[13] == b':'
        && b[14..16].iter().all(u8::is_ascii_digit)
        && b[16] == b':'
}

fn dump_map(map: &BTreeMap<String, YamlValue>, indent: usize) -> String {
    let mut out = String::new();
    for (key, value) in map {
        out.push_str(&" ".repeat(indent));
        out.push_str(&format_string(key));
        out.push(':');
        match value {
            YamlValue::Map(child) if !child.is_empty() => {
                out.push('\n');
                out.push_str(&dump_map(child, indent + 2));
            }
            YamlValue::Seq(items) if !items.is_empty() => {
                out.push('\n');
                out.push_str(&dump_seq(items, indent));
            }
            other => {
                out.push(' ');
                out.push_str(&dump_scalar(other));
                out.push('\n');
            }
        }
    }
    out
}

fn dump_seq(items: &[YamlValue], indent: usize) -> String {
    let mut out = String::new();
    for item in items {
        out.push_str(&" ".repeat(indent));
        out.push_str("- ");
        match item {
            YamlValue::Map(map) if !map.is_empty() => {
                let mut first = true;
                for (key, value) in map {
                    if !first {
                        out.push_str(&" ".repeat(indent + 2));
                    }
                    first = false;
                    out.push_str(&format_string(key));
                    out.push(':');
                    match value {
                        YamlValue::Map(child) if !child.is_empty() => {
                            out.push('\n');
                            out.push_str(&dump_map(child, indent + 4));
                            out.push_str(&" ".repeat(indent + 2));
                        }
                        YamlValue::Seq(seq) if !seq.is_empty() => {
                            out.push('\n');
                            out.push_str(&dump_seq(seq, indent + 2));
                            out.push_str(&" ".repeat(indent + 2));
                        }
                        other => {
                            out.push(' ');
                            out.push_str(&dump_scalar(other));
                            out.push('\n');
                            out.push_str(&" ".repeat(indent + 2));
                        }
                    }
                }
                // Remove the trailing spaces added after the last key.
                while out.ends_with(' ') {
                    out.pop();
                }
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            other => {
                out.push_str(&dump_scalar(other));
                out.push('\n');
            }
        }
    }
    out
}

fn dump_scalar(value: &YamlValue) -> String {
    match value {
        YamlValue::Null => "null".to_string(),
        YamlValue::Bool(true) => "true".to_string(),
        YamlValue::Bool(false) => "false".to_string(),
        YamlValue::Int(v) => v.to_string(),
        YamlValue::Float(v) => format_python_float(*v),
        YamlValue::Str(s) => format_string(s),
        YamlValue::Date(s) | YamlValue::Timestamp(s) => s.clone(),
        YamlValue::Seq(items) if items.is_empty() => "[]".to_string(),
        YamlValue::Map(map) if map.is_empty() => "{}".to_string(),
        YamlValue::Seq(items) => format!(
            "[{}]",
            items.iter().map(dump_scalar).collect::<Vec<_>>().join(", ")
        ),
        YamlValue::Map(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", format_string(k), dump_scalar(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn format_python_float(v: f64) -> String {
    let text = format!("{v}");
    if text.contains('.') || text.contains('e') || text.contains('E') {
        text
    } else {
        format!("{text}.0")
    }
}

fn format_string(s: &str) -> String {
    if needs_quote(s) {
        format!("'{}'", s.replace('\'', "''"))
    } else {
        s.to_string()
    }
}

fn needs_quote(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace) {
        return true;
    }
    if s.contains('\n') || s.contains('\r') {
        return true;
    }
    let first = s.chars().next().unwrap_or(' ');
    if matches!(
        first,
        '-' | '?'
            | ':'
            | ','
            | '['
            | ']'
            | '{'
            | '}'
            | '#'
            | '&'
            | '*'
            | '!'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '@'
            | '`'
    ) {
        return true;
    }
    if s.contains(": ") || s.contains(" #") || s.ends_with(':') {
        return true;
    }
    if is_implicit_scalar(s) {
        return true;
    }
    false
}

fn is_implicit_scalar(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "null" | "~" | "true" | "false" | "yes" | "no" | "on" | "off"
    ) {
        return true;
    }
    if parse_yaml_int(s).is_some() || parse_yaml_float(s).is_some() {
        return true;
    }
    is_date_like(s) || is_timestamp_like(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_typical_frontmatter_sorted_like_pyyaml() {
        let tmp = tempfile::tempdir().expect("temp");
        let path = tmp.path().join("note.md");
        fs::write(
            &path,
            "---\nversion: 1\nconfidence: 0.7\nauto_consolidated: false\ncreated_at: '2026-03-02T12:00:00+09:00'\n---\n\n# Title\n\nBody",
        )
        .unwrap();
        assert!(update_knowledge_frontmatter(&path, || {
            "2026-04-05T06:07:08+09:00".to_string()
        }));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "---\nauto_consolidated: false\nconfidence: 0.7\ncreated_at: '2026-03-02T12:00:00+09:00'\nupdated_at: '2026-04-05T06:07:08+09:00'\nversion: 2\n---\n\n# Title\n\nBody"
        );
    }

    #[test]
    fn handles_tags_and_missing_version() {
        let tmp = tempfile::tempdir().expect("temp");
        let path = tmp.path().join("note.md");
        fs::write(
            &path,
            "---\ncreated_at: '2026-03-01'\ntags:\n- alpha\n- beta\n---\n\n# Content",
        )
        .unwrap();
        assert!(update_knowledge_frontmatter(&path, || {
            "2026-04-05T06:07:08+09:00".to_string()
        }));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "---\ncreated_at: '2026-03-01'\ntags:\n- alpha\n- beta\nupdated_at: '2026-04-05T06:07:08+09:00'\nversion: 1\n---\n\n# Content"
        );
    }

    #[test]
    fn ignores_empty_or_missing_frontmatter() {
        let tmp = tempfile::tempdir().expect("temp");
        for (name, text) in [
            ("none.md", "# Body"),
            ("empty.md", "---\n---\n\n# Body"),
            ("scalar.md", "---\nnot a map\n---\n\n# Body"),
        ] {
            let path = tmp.path().join(name);
            fs::write(&path, text).unwrap();
            assert!(!update_knowledge_frontmatter(&path, || "now".to_string()));
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }
}
