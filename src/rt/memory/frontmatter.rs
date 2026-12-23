use anyhow::{Context, Result};
use serde_json::{Map, Number, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::rt::state::now_iso;

/// Split text into raw YAML frontmatter and body, matching v1 line-based parsing.
pub(crate) fn split_frontmatter(text: &str) -> (String, String) {
    if !text.starts_with("---") {
        return (String::new(), text.to_string());
    }
    let first_newline = text.find('\n').unwrap_or(text.len());
    let rest = if first_newline < text.len() {
        &text[first_newline + 1..]
    } else {
        ""
    };
    let mut closing = None;
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let content = line.trim_end_matches('\n').trim_end_matches('\r');
        if content.trim_end() == "---" && content.starts_with("---") {
            closing = Some((offset, offset + line.trim_end_matches('\n').len()));
            break;
        }
        offset += line.len();
    }
    let Some((start, end)) = closing else {
        return (String::new(), text.to_string());
    };
    let yaml = rest[..start].to_string();
    let mut body = rest[end..].to_string();
    if body.starts_with("\n\n") {
        body = body[2..].to_string();
    } else if body.starts_with('\n') {
        body = body[1..].to_string();
    }
    (yaml, body)
}

pub(crate) fn parse_frontmatter(text: &str) -> (Map<String, Value>, String) {
    let (yaml, body) = split_frontmatter(text);
    if yaml.is_empty() {
        return (Map::new(), body);
    }
    let meta = match parse_yaml(&yaml) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    (meta, body)
}

pub(crate) fn strip_content_frontmatter(content: &str) -> String {
    if content.trim_start().starts_with("---") {
        let (_yaml, body) = split_frontmatter(content.trim_start());
        body
    } else {
        content.to_string()
    }
}

pub(crate) fn validate_and_complete_frontmatter(
    meta: &mut Map<String, Value>,
    path: Option<&Path>,
) {
    if !meta.contains_key("created_at") {
        let value = path.and_then(file_mtime_iso).unwrap_or_else(now_iso);
        meta.insert("created_at".to_string(), Value::String(value));
    }
    if !meta.contains_key("confidence") {
        meta.insert("confidence".to_string(), float_value(0.5));
    }
}

pub(crate) fn write_knowledge_with_meta(
    path: &Path,
    content: &str,
    metadata: &Map<String, Value>,
) -> Result<()> {
    let content = strip_content_frontmatter(content);
    let frontmatter = yaml_dump(metadata);
    let full = format!("---\n{frontmatter}---\n\n{content}");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::rt::state::atomic_write_text(path, &full, None, false)
}

pub(crate) fn write_procedure_with_meta(
    path: &Path,
    content: &str,
    metadata: &Map<String, Value>,
) -> Result<()> {
    let content = strip_content_frontmatter(content);
    let fm = yaml_dump(metadata);
    let fm = fm.trim_end();
    let full = format!("---\n{fm}\n---\n\n{content}");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::rt::state::atomic_write_text(path, &full, None, false)
}

pub(crate) fn rate_or_default(meta: &Map<String, Value>, key: &str, default: f64) -> f64 {
    match meta.get(key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(default),
        _ => default,
    }
}

pub(crate) fn increment_count(meta: &mut Map<String, Value>, key: &str) {
    let next = match meta.get(key) {
        Some(Value::Bool(b)) => {
            if *b {
                Number::from(2)
            } else {
                Number::from(1)
            }
        }
        Some(Value::Number(n)) => {
            if let Some(value) = n.as_i64() {
                Number::from(value.saturating_add(1))
            } else if let Some(value) = n.as_u64() {
                Number::from(value.saturating_add(1))
            } else if let Some(value) = n.as_f64() {
                Number::from_f64(value + 1.0).unwrap_or_else(|| Number::from(1))
            } else {
                Number::from(1)
            }
        }
        Some(Value::String(s)) => {
            if let Ok(value) = s.trim().parse::<i64>() {
                Number::from(value.saturating_add(1))
            } else if let Ok(value) = s.trim().parse::<f64>() {
                Number::from_f64(value + 1.0).unwrap_or_else(|| Number::from(1))
            } else {
                Number::from(1)
            }
        }
        _ => Number::from(1),
    };
    meta.insert(key.to_string(), Value::Number(next));
}

pub(crate) fn confidence_value(success: f64, failure: f64) -> Value {
    float_value(success / (success + failure).max(1.0))
}

pub(crate) fn float_value(v: f64) -> Value {
    Value::Number(Number::from_f64(v).unwrap_or_else(|| Number::from(0)))
}

fn parse_yaml(text: &str) -> Option<Value> {
    let mut lines: Vec<(usize, String)> = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw.chars().take_while(|c| *c == ' ').count();
        lines.push((indent, trimmed.to_string()));
    }
    if lines.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    parse_block(&lines, &mut idx, lines[0].0)
}

fn is_sequence_line(content: &str) -> bool {
    content == "-" || content.starts_with("- ")
}

fn parse_block(lines: &[(usize, String)], idx: &mut usize, indent: usize) -> Option<Value> {
    if *idx >= lines.len() {
        return None;
    }
    if is_sequence_line(&lines[*idx].1) {
        parse_sequence(lines, idx, indent)
    } else {
        parse_mapping(lines, idx, indent)
    }
}

fn parse_mapping(lines: &[(usize, String)], idx: &mut usize, indent: usize) -> Option<Value> {
    let mut map = Map::new();
    parse_mapping_into(lines, idx, indent, &mut map)?;
    Some(Value::Object(map))
}

fn parse_mapping_into(
    lines: &[(usize, String)],
    idx: &mut usize,
    indent: usize,
    map: &mut Map<String, Value>,
) -> Option<()> {
    while *idx < lines.len() {
        let (ind, content) = &lines[*idx];
        if *ind < indent {
            break;
        }
        if *ind > indent {
            *idx += 1;
            continue;
        }
        if is_sequence_line(content) {
            break;
        }
        let (key, rest) = split_key(content)?;
        *idx += 1;
        if !rest.is_empty() {
            map.insert(key, parse_scalar(rest)?);
            continue;
        }
        let mut value = Value::String(String::new());
        if *idx < lines.len() {
            let (next_ind, next_content) = &lines[*idx];
            if *next_ind > indent {
                if let Some(nested) = parse_block(lines, idx, *next_ind) {
                    value = nested;
                }
            } else if *next_ind == indent
                && is_sequence_line(next_content)
                && let Some(nested) = parse_sequence(lines, idx, *next_ind)
            {
                value = nested;
            }
        }
        map.insert(key, value);
    }
    Some(())
}

fn parse_sequence(lines: &[(usize, String)], idx: &mut usize, indent: usize) -> Option<Value> {
    let mut items = Vec::new();
    while *idx < lines.len() {
        let (ind, content) = &lines[*idx];
        if *ind != indent || !is_sequence_line(content) {
            break;
        }
        let rest = if content == "-" {
            ""
        } else {
            content[2..].trim()
        };
        *idx += 1;
        if rest.is_empty() {
            if *idx < lines.len() && lines[*idx].0 > indent {
                let next_ind = lines[*idx].0;
                if let Some(nested) = parse_block(lines, idx, next_ind) {
                    items.push(nested);
                } else {
                    items.push(Value::String(String::new()));
                }
            } else {
                items.push(Value::String(String::new()));
            }
            continue;
        }
        if let Some((first_key, first_rest)) = split_key(rest) {
            let map_indent = indent + 2;
            let mut map = Map::new();
            if !first_rest.is_empty() {
                map.insert(first_key, parse_scalar(first_rest)?);
            } else {
                let mut value = Value::String(String::new());
                if *idx < lines.len() {
                    let (ni, nc) = &lines[*idx];
                    if *ni > indent
                        && (*ni > map_indent || (*ni == map_indent && is_sequence_line(nc)))
                        && let Some(nested) = parse_block(lines, idx, *ni)
                    {
                        value = nested;
                    }
                }
                map.insert(first_key, value);
            }
            parse_mapping_into(lines, idx, map_indent, &mut map)?;
            items.push(Value::Object(map));
        } else {
            items.push(parse_scalar(rest)?);
        }
    }
    Some(Value::Array(items))
}

fn split_key(line: &str) -> Option<(String, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = line.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ':' if !in_single && !in_double => {
                let next = chars.peek().map(|(_, c)| *c);
                if next.is_some() && !next.is_some_and(char::is_whitespace) {
                    continue;
                }
                let key = line[..i].trim();
                let rest = line[i + 1..].trim();
                if key.is_empty() {
                    return None;
                }
                return Some((unquote_key(key), rest));
            }
            _ => {}
        }
    }
    None
}

fn unquote_key(key: &str) -> String {
    if key.len() >= 2
        && ((key.starts_with('\'') && key.ends_with('\''))
            || (key.starts_with('"') && key.ends_with('"')))
    {
        key[1..key.len() - 1].to_string()
    } else {
        key.to_string()
    }
}

fn split_flow_parts(inner: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0usize;
    for ch in inner.chars() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                current.push(ch);
            }
            '"' if !in_single => {
                in_double = !in_double;
                current.push(ch);
            }
            '[' | '{' if !in_single && !in_double => {
                depth += 1;
                current.push(ch);
            }
            ']' | '}' if !in_single && !in_double && depth > 0 => {
                depth -= 1;
                current.push(ch);
            }
            ',' if !in_single && !in_double && depth == 0 => {
                out.push(current.clone());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

fn parse_scalar(raw: &str) -> Option<Value> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Some(Value::String(String::new()));
    }
    if raw.starts_with('[') && raw.ends_with(']') {
        let inner = raw[1..raw.len() - 1].trim();
        let mut out = Vec::new();
        if !inner.is_empty() {
            let mut current = String::new();
            let mut in_single = false;
            let mut in_double = false;
            let mut depth = 0usize;
            for ch in inner.chars() {
                match ch {
                    '\'' if !in_double => {
                        in_single = !in_single;
                        current.push(ch);
                    }
                    '"' if !in_single => {
                        in_double = !in_double;
                        current.push(ch);
                    }
                    '[' if !in_single && !in_double => {
                        depth += 1;
                        current.push(ch);
                    }
                    ']' if !in_single && !in_double && depth > 0 => {
                        depth -= 1;
                        current.push(ch);
                    }
                    ',' if !in_single && !in_double && depth == 0 => {
                        out.push(parse_scalar(&current)?);
                        current.clear();
                    }
                    _ => current.push(ch),
                }
            }
            out.push(parse_scalar(&current)?);
        }
        return Some(Value::Array(out));
    }
    if raw.starts_with('{') && raw.ends_with('}') {
        let inner = raw[1..raw.len() - 1].trim();
        let mut map = Map::new();
        if !inner.is_empty() {
            for part in split_flow_parts(inner) {
                let (key, value) = split_key(part.trim())?;
                map.insert(key, parse_scalar(value)?);
            }
        }
        return Some(Value::Object(map));
    }
    if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
        return Some(Value::String(raw[1..raw.len() - 1].replace("''", "'")));
    }
    if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        if let Ok(value) = serde_json::from_str::<String>(raw) {
            return Some(Value::String(value));
        }
        return Some(Value::String(raw[1..raw.len() - 1].to_string()));
    }
    match raw.to_ascii_lowercase().as_str() {
        "null" | "~" => return Some(Value::Null),
        "true" | "yes" | "on" => return Some(Value::Bool(true)),
        "false" | "no" | "off" => return Some(Value::Bool(false)),
        _ => {}
    }
    if let Ok(v) = raw.parse::<i64>() {
        return Some(Value::Number(Number::from(v)));
    }
    if let Ok(v) = raw.parse::<f64>()
        && let Some(n) = Number::from_f64(v)
    {
        return Some(Value::Number(n));
    }
    Some(Value::String(raw.to_string()))
}

/// Serialize a metadata map like PyYAML `yaml.dump(..., sort_keys=False)`.
/// Preserves `Map` insertion order recursively and emits block-style nested
/// mappings/arrays (including mappings inside arrays, as used for scan findings).
pub(crate) fn yaml_dump_preserve_order(meta: &Map<String, Value>) -> String {
    if meta.is_empty() {
        return "{}\n".to_string();
    }
    let mut out = String::new();
    dump_ordered_map(meta, 0, None, &mut out);
    out
}

fn dump_ordered_map(
    map: &Map<String, Value>,
    indent: usize,
    first_prefix: Option<&str>,
    out: &mut String,
) {
    let pad = " ".repeat(indent);
    for (index, (key, value)) in map.iter().enumerate() {
        if index == 0 {
            if let Some(prefix) = first_prefix {
                out.push_str(prefix);
            } else {
                out.push_str(&pad);
            }
        } else {
            out.push_str(&pad);
        }
        out.push_str(&format_key(key));
        out.push(':');
        dump_ordered_value(value, indent, out);
    }
}

fn dump_ordered_value(value: &Value, indent: usize, out: &mut String) {
    match value {
        Value::Object(nested) if !nested.is_empty() => {
            out.push('\n');
            dump_ordered_map(nested, indent + 2, None, out);
        }
        Value::Array(items) if !items.is_empty() => {
            out.push('\n');
            let pad = " ".repeat(indent);
            for item in items {
                match item {
                    Value::Object(map) if !map.is_empty() => {
                        dump_ordered_map(map, indent + 2, Some(&format!("{pad}- ")), out);
                    }
                    Value::Array(inner) if !inner.is_empty() => {
                        out.push_str(&pad);
                        out.push_str("- ");
                        let parts: Vec<String> = inner
                            .iter()
                            .map(|v| ordered_scalar_inline(v, indent + 2))
                            .collect();
                        out.push('[');
                        out.push_str(&parts.join(", "));
                        out.push_str("]\n");
                    }
                    _ => {
                        out.push_str(&pad);
                        out.push_str("- ");
                        out.push_str(&ordered_scalar_inline(item, indent));
                        out.push('\n');
                    }
                }
            }
        }
        _ => {
            out.push(' ');
            out.push_str(&ordered_scalar_inline(value, indent));
            out.push('\n');
        }
    }
}

fn ordered_scalar_inline(value: &Value, indent: usize) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => pyyaml_scalar(s, indent),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|v| ordered_scalar_inline(v, indent + 2))
                .collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            if map.is_empty() {
                "{}".to_string()
            } else {
                let parts: Vec<String> = map
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}: {}",
                            format_key(k),
                            ordered_scalar_inline(v, indent + 2)
                        )
                    })
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
        }
    }
}

fn pyyaml_scalar(s: &str, indent: usize) -> String {
    if s.contains('\n') {
        let doubled = s.replace('\n', &format!("\n\n{}", " ".repeat(indent + 2)));
        return format!("'{}'", doubled.replace('\'', "''"));
    }
    format_scalar_string(s)
}

/// Serialize a metadata map like `yaml.dump(meta, default_flow_style=False, allow_unicode=True)`.
pub(crate) fn yaml_dump(meta: &Map<String, Value>) -> String {
    if meta.is_empty() {
        return "{}\n".to_string();
    }
    let sorted: BTreeMap<&str, &Value> = meta.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let mut out = String::new();
    dump_map(&sorted, 0, &mut out);
    out
}

fn dump_map(map: &BTreeMap<&str, &Value>, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    for (key, value) in map {
        out.push_str(&pad);
        out.push_str(&format_key(key));
        out.push(':');
        match value {
            Value::Object(nested) if !nested.is_empty() => {
                out.push('\n');
                let sorted: BTreeMap<&str, &Value> =
                    nested.iter().map(|(k, v)| (k.as_str(), v)).collect();
                dump_map(&sorted, indent + 2, out);
            }
            Value::Array(items) if !items.is_empty() => {
                out.push('\n');
                for item in items {
                    out.push_str(&pad);
                    out.push_str("- ");
                    out.push_str(&format_value(item, indent + 2));
                    out.push('\n');
                }
            }
            _ => {
                out.push(' ');
                out.push_str(&format_value(value, indent));
                out.push('\n');
            }
        }
    }
}

fn format_key(key: &str) -> String {
    format_scalar_string(key)
}

fn format_value(value: &Value, _indent: usize) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format_scalar_string(s),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(|v| format_value(v, 0)).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            let parts: Vec<String> = sorted
                .iter()
                .map(|(k, v)| format!("{}: {}", format_key(k), format_value(v, 0)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn format_scalar_string(s: &str) -> String {
    if needs_quotes(s) {
        format!("'{}'", s.replace('\'', "''"))
    } else {
        s.to_string()
    }
}

fn needs_quotes(s: &str) -> bool {
    if s.is_empty() || s.trim() != s {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "null" | "~" | "true" | "false" | "yes" | "no" | "on" | "off" | "y" | "n"
    ) {
        return true;
    }
    if s.parse::<i64>().is_ok() || s.parse::<f64>().is_ok() {
        return true;
    }
    if s.starts_with('-') && (s.len() == 1 || s.as_bytes()[1] == b' ') {
        return true;
    }
    if s.starts_with("?:,[]{}#&*!|>'\"%@`") {
        return true;
    }
    if s.contains(": ") || s.contains(" #") || s.ends_with(':') {
        return true;
    }
    if s.chars().any(|c| c == '\n' || c == '\r' || c == '\t') {
        return true;
    }
    if s.contains("---") || s.contains("...") {
        return true;
    }
    // YAML timestamp/date resolver: ISO-like dates must be quoted to stay strings.
    if looks_like_date_or_timestamp(s) {
        return true;
    }
    false
}

fn looks_like_date_or_timestamp(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 10 {
        return false;
    }
    bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn file_mtime_iso(path: &Path) -> Option<String> {
    crate::rt::state::py_mtime_iso(path)
}

fn md_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("md") && path.is_file() {
            files.push(path);
        }
    }
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    Ok(files)
}

/// v1 `FrontmatterService._extract_description`: first `# ` heading, else the
/// file stem with `_` and `-` replaced by spaces.
pub(crate) fn extract_description(text: &str, fallback_name: &str) -> String {
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.starts_with("# ") {
            return stripped.trim_start_matches(['#', ' ']).trim().to_string();
        }
    }
    fallback_name.replace(['_', '-'], " ")
}

/// v1 `repair_double_frontmatter` (`core/memory/frontmatter.py:119-170`).
fn repair_double_frontmatter(path: &Path) -> Result<bool> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(false),
    };
    let text = String::from_utf8(bytes)
        .with_context(|| format!("frontmatter: invalid UTF-8 in {}", path.display()))?;
    if !text.starts_with("---") {
        return Ok(false);
    }
    let (yaml_str, body) = split_frontmatter(&text);
    if yaml_str.is_empty() {
        return Ok(false);
    }
    let stripped_body = body.trim_start_matches('\n');
    if !stripped_body.starts_with("---") {
        return Ok(false);
    }
    let (inner_yaml_str, real_body) = split_frontmatter(stripped_body);
    if inner_yaml_str.is_empty() {
        return Ok(false);
    }
    let outer_meta = match parse_yaml(&yaml_str) {
        Some(Value::Object(map)) => map,
        Some(Value::Null) | None => Map::new(),
        Some(_) => return Ok(false),
    };
    let inner_meta = match parse_yaml(&inner_yaml_str) {
        Some(Value::Object(map)) => map,
        Some(Value::Null) | None => Map::new(),
        Some(_) => return Ok(false),
    };
    let mut merged = inner_meta;
    for (key, value) in outer_meta {
        merged.insert(key, value);
    }
    let fm_str = yaml_dump(&merged);
    let full = format!("---\n{fm_str}---\n\n{}", real_body.trim_start());
    crate::rt::state::atomic_write_text(path, &full, None, false)?;
    Ok(true)
}

/// v1 `FrontmatterService.ensure_procedure_frontmatter` (282-316).
pub(crate) fn ensure_procedure_frontmatter(anima_dir: &Path) -> Result<usize> {
    let procedures_dir = anima_dir.join("procedures");
    let files = md_files(&procedures_dir)?;
    let mut migrated = 0usize;
    for f in files {
        let text =
            fs::read_to_string(&f).with_context(|| format!("frontmatter: read {}", f.display()))?;
        if text.trim_start().starts_with("---") {
            continue;
        }
        let stem = f.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let desc = extract_description(&text, stem);
        let mut metadata = Map::new();
        metadata.insert("description".into(), Value::String(desc));
        metadata.insert("success_count".into(), Value::from(0));
        metadata.insert("failure_count".into(), Value::from(0));
        metadata.insert("confidence".into(), Value::from(0.5));
        write_procedure_with_meta(&f, &text, &metadata)?;
        migrated += 1;
    }
    Ok(migrated)
}

/// v1 `FrontmatterService.ensure_knowledge_frontmatter` (393-430).
pub(crate) fn ensure_knowledge_frontmatter(anima_dir: &Path) -> Result<usize> {
    let knowledge_dir = anima_dir.join("knowledge");
    let files = md_files(&knowledge_dir)?;
    let mut migrated = 0usize;
    for f in files {
        let text =
            fs::read_to_string(&f).with_context(|| format!("frontmatter: read {}", f.display()))?;
        if text.trim_start().starts_with("---") {
            continue;
        }
        let ts = file_mtime_iso(&f).unwrap_or_else(now_iso);
        let mut metadata = Map::new();
        metadata.insert("confidence".into(), Value::from(0.5));
        metadata.insert("created_at".into(), Value::String(ts.clone()));
        metadata.insert("updated_at".into(), Value::String(ts));
        metadata.insert("source_episodes".into(), Value::from(0));
        metadata.insert("auto_consolidated".into(), Value::Bool(false));
        metadata.insert("version".into(), Value::from(1));
        write_knowledge_with_meta(&f, &text, &metadata)?;
        migrated += 1;
    }
    Ok(migrated)
}

/// v1 `FrontmatterService.repair_knowledge_frontmatter` (318-360).
pub(crate) fn repair_knowledge_frontmatter(
    anima_dir: &Path,
    clock_now_iso: impl Fn() -> String,
) -> Result<usize> {
    let knowledge_dir = anima_dir.join("knowledge");
    let files = md_files(&knowledge_dir)?;
    let mut repaired = 0usize;
    for f in files {
        let mut changed = false;
        if repair_double_frontmatter(&f)? {
            changed = true;
        }
        let text =
            fs::read_to_string(&f).with_context(|| format!("frontmatter: read {}", f.display()))?;
        let (mut meta, body) = parse_frontmatter(&text);
        if !meta.is_empty() {
            let before = meta.clone();
            validate_and_complete_frontmatter(&mut meta, Some(&f));
            if meta != before {
                write_knowledge_with_meta(&f, body.trim(), &meta)?;
                changed = true;
            }
        } else if text.trim_start().starts_with("---") {
            let clean_body = strip_content_frontmatter(text.trim_start());
            let mut fallback_meta = Map::new();
            fallback_meta.insert("confidence".into(), Value::from(0.5));
            fallback_meta.insert("source_episodes".into(), Value::from(0));
            fallback_meta.insert("auto_consolidated".into(), Value::Bool(false));
            fallback_meta.insert("version".into(), Value::from(1));
            validate_and_complete_frontmatter(&mut fallback_meta, Some(&f));
            // v1 evaluates `now_iso()` eagerly as the `dict.get` default.
            let fallback_now = clock_now_iso();
            let created = fallback_meta
                .get("created_at")
                .cloned()
                .unwrap_or_else(|| Value::String(fallback_now));
            let updated = fallback_meta.get("updated_at").cloned().unwrap_or(created);
            fallback_meta.insert("updated_at".into(), updated);
            write_knowledge_with_meta(&f, clean_body.trim(), &fallback_meta)?;
            changed = true;
        }
        if changed {
            repaired += 1;
        }
    }
    Ok(repaired)
}

/// v1 `FrontmatterService.repair_procedure_frontmatter` (362-391).
pub(crate) fn repair_procedure_frontmatter(anima_dir: &Path) -> Result<usize> {
    let procedures_dir = anima_dir.join("procedures");
    let files = md_files(&procedures_dir)?;
    let mut repaired = 0usize;
    for f in files {
        let mut changed = false;
        if repair_double_frontmatter(&f)? {
            changed = true;
        }
        let text =
            fs::read_to_string(&f).with_context(|| format!("frontmatter: read {}", f.display()))?;
        let (mut meta, body) = parse_frontmatter(&text);
        if !meta.is_empty() {
            let before = meta.clone();
            validate_and_complete_frontmatter(&mut meta, Some(&f));
            if meta != before {
                write_procedure_with_meta(&f, body.trim(), &meta)?;
                changed = true;
            }
        }
        if changed {
            repaired += 1;
        }
    }
    Ok(repaired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn split_parse_and_strip_frontmatter() {
        let text = "---\nname: demo\npinned: true\nconfidence: 0.5\nsource:\n  origin: human\n---\n\nBody\n";
        let (yaml, body) = split_frontmatter(text);
        assert!(yaml.contains("name: demo"));
        assert_eq!(body, "Body\n");
        let (meta, parsed_body) = parse_frontmatter(text);
        assert_eq!(meta.get("name"), Some(&Value::String("demo".into())));
        assert_eq!(meta.get("pinned"), Some(&Value::Bool(true)));
        assert_eq!(meta.get("confidence"), Some(&Value::from(0.5)));
        assert_eq!(meta.get("source"), Some(&json!({"origin": "human"})));
        assert_eq!(parsed_body, "Body\n");
        assert_eq!(split_frontmatter("plain"), (String::new(), "plain".into()));
        assert_eq!(
            split_frontmatter("---\nunclosed"),
            (String::new(), "---\nunclosed".into())
        );
        assert_eq!(
            strip_content_frontmatter("  ---\na: 1\n---\n\ncontent"),
            "content"
        );
        assert_eq!(strip_content_frontmatter("content"), "content");
    }

    #[test]
    fn yaml_dump_matches_pyyaml_key_order_and_scalars() {
        let mut meta = Map::new();
        meta.insert("name".into(), Value::String("日本語".into()));
        meta.insert("empty".into(), Value::String(String::new()));
        meta.insert("flag".into(), Value::Bool(false));
        meta.insert("count".into(), Value::from(2.5));
        meta.insert(
            "created_at".into(),
            Value::String("2026-01-02T03:04:05+09:00".into()),
        );
        meta.insert("numeric".into(), Value::String("007".into()));
        let dumped = yaml_dump(&meta);
        assert_eq!(
            dumped,
            "count: 2.5\ncreated_at: '2026-01-02T03:04:05+09:00'\nempty: ''\nflag: false\nname: 日本語\nnumeric: '007'\n"
        );
        assert_eq!(yaml_dump(&Map::new()), "{}\n");
    }

    #[test]
    fn write_helpers_strip_old_frontmatter_and_write_metadata() {
        let dir = tempdir().unwrap();
        let knowledge = dir.path().join("knowledge").join("item.md");
        let mut meta = Map::new();
        meta.insert("name".into(), Value::String("item".into()));
        write_knowledge_with_meta(&knowledge, "---\nold: true\n---\n\nKnowledge body", &meta)
            .unwrap();
        let text = fs::read_to_string(&knowledge).unwrap();
        let (parsed, body) = parse_frontmatter(&text);
        assert_eq!(parsed.get("name"), Some(&Value::String("item".into())));
        assert!(!parsed.contains_key("old"));
        assert_eq!(body.trim(), "Knowledge body");

        let procedure = dir.path().join("procedures").join("step.md");
        let mut pmeta = Map::new();
        pmeta.insert("success_count".into(), Value::from(1));
        write_procedure_with_meta(&procedure, "Step body", &pmeta).unwrap();
        let ptext = fs::read_to_string(&procedure).unwrap();
        let (pmeta_read, pbody) = parse_frontmatter(&ptext);
        assert_eq!(pmeta_read.get("success_count"), Some(&Value::from(1)));
        assert_eq!(pbody.trim(), "Step body");
    }

    #[test]
    fn metadata_validation_and_numeric_helpers() {
        let mut meta = Map::new();
        meta.insert("confidence".into(), float_value(0.25));
        validate_and_complete_frontmatter(&mut meta, None);
        assert!(meta.get("created_at").and_then(Value::as_str).is_some());
        assert_eq!(meta.get("confidence"), Some(&float_value(0.25)));

        let mut missing = Map::new();
        validate_and_complete_frontmatter(&mut missing, None);
        assert_eq!(missing.get("confidence"), Some(&float_value(0.5)));

        assert_eq!(rate_or_default(&meta, "confidence", 0.0), 0.25);
        let mut string_meta = Map::new();
        string_meta.insert("confidence".into(), Value::String("0.75".into()));
        assert_eq!(rate_or_default(&string_meta, "confidence", 0.0), 0.75);
        assert_eq!(rate_or_default(&Map::new(), "confidence", 0.4), 0.4);

        let mut counts = Map::new();
        increment_count(&mut counts, "success_count");
        assert_eq!(counts.get("success_count"), Some(&Value::from(1)));
        counts.insert("success_count".into(), Value::from(1.5));
        increment_count(&mut counts, "success_count");
        assert_eq!(counts.get("success_count"), Some(&Value::from(2.5)));
        counts.insert("success_count".into(), Value::Bool(true));
        increment_count(&mut counts, "success_count");
        assert_eq!(counts.get("success_count"), Some(&Value::from(2)));
        counts.insert("success_count".into(), Value::String("3".into()));
        increment_count(&mut counts, "success_count");
        assert_eq!(counts.get("success_count"), Some(&Value::from(4)));
        counts.insert("success_count".into(), Value::String("bad".into()));
        increment_count(&mut counts, "success_count");
        assert_eq!(counts.get("success_count"), Some(&Value::from(1)));

        assert_eq!(confidence_value(3.0, 1.0), float_value(0.75));
        assert_eq!(confidence_value(0.0, 0.0), float_value(0.0));
        assert_eq!(float_value(f64::NAN), Value::from(0));
    }

    fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let from = entry.path();
            let to = dst.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_dir(&from, &to)?;
            } else {
                fs::copy(&from, &to)?;
            }
        }
        Ok(())
    }

    fn collect_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        if !root.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(root)? {
            let path = entry?.path();
            if path.is_dir() {
                collect_files(&path, out)?;
            } else {
                out.push(path);
            }
        }
        out.sort();
        Ok(())
    }

    fn freeze_mtimes(root: &Path) -> Result<()> {
        // Same sub-second mtime as the generator (`FIXED_MTIME_NS`): v1 keeps the rounded
        // microseconds of the float `st_mtime`.
        const FIXED_MTIME_SECS: u64 = 1767290645;
        const FIXED_MTIME_NANOS: u32 = 123456789;
        let mut files = Vec::new();
        collect_files(root, &mut files)?;
        for path in files {
            std::fs::File::open(&path)?.set_modified(
                std::time::UNIX_EPOCH
                    + std::time::Duration::new(FIXED_MTIME_SECS, FIXED_MTIME_NANOS),
            )?;
        }
        Ok(())
    }

    #[test]
    fn frontmatter_startup_golden() -> Result<()> {
        const FIXED_NOW_ISO: &str = "2026-01-02T04:05:06+09:00";
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/frontmatter_startup");
        let tmp = tempdir()?;
        copy_dir(&fixture.join("seed"), tmp.path())?;
        let anima_dir = tmp.path().join("animas/alice");
        freeze_mtimes(&anima_dir)?;

        let ensure_procedure = ensure_procedure_frontmatter(&anima_dir)?;
        freeze_mtimes(&anima_dir)?;
        let ensure_knowledge = ensure_knowledge_frontmatter(&anima_dir)?;
        freeze_mtimes(&anima_dir)?;
        let repair_knowledge =
            repair_knowledge_frontmatter(&anima_dir, || FIXED_NOW_ISO.to_string())?;
        freeze_mtimes(&anima_dir)?;
        let repair_procedure = repair_procedure_frontmatter(&anima_dir)?;

        let expected_counts: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(fixture.join("expected/counts.json"))?)?;
        for (key, actual) in [
            ("ensure_procedure", ensure_procedure),
            ("ensure_knowledge", ensure_knowledge),
            ("repair_knowledge", repair_knowledge),
            ("repair_procedure", repair_procedure),
        ] {
            assert_eq!(
                expected_counts.get(key).and_then(Value::as_u64),
                Some(actual as u64),
                "count mismatch for {key}"
            );
        }

        let mut actual_files = Vec::new();
        collect_files(&anima_dir, &mut actual_files)?;
        let mut actual_rel: Vec<PathBuf> = actual_files
            .iter()
            .map(|path| path.strip_prefix(&anima_dir).map(Path::to_path_buf))
            .collect::<std::result::Result<_, _>>()?;
        actual_rel.sort();
        let mut expected_files = Vec::new();
        collect_files(&fixture.join("expected/files"), &mut expected_files)?;
        let expected_rel: Vec<PathBuf> = expected_files
            .iter()
            .map(|path| {
                path.strip_prefix(fixture.join("expected/files"))
                    .map(Path::to_path_buf)
            })
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(actual_rel, expected_rel, "file set mismatch");
        for rel in &expected_rel {
            let actual = fs::read(anima_dir.join(rel))?;
            let expected = fs::read(fixture.join("expected/files").join(rel))?;
            assert_eq!(
                actual,
                expected,
                "file {} differs:\nactual={:?}\nexpected={:?}",
                rel.display(),
                String::from_utf8_lossy(&actual),
                String::from_utf8_lossy(&expected)
            );
        }
        Ok(())
    }
}
