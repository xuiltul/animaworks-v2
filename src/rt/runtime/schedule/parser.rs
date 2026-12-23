//! Pure ports of the v1 cron/HEARTBEAT markdown parsers.

use std::sync::LazyLock;

use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use super::trigger::CronTrigger;

/// Every field of v1 `core.schemas.CronTask`. Missing fields take v1's defaults when read
/// from JSON (`type` "llm", `trigger_heartbeat` true). The command cron uses this type too.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CronTask {
    pub name: String,
    pub schedule: String,
    #[serde(rename = "type")]
    pub r#type: String,
    pub description: String,
    pub command: Option<String>,
    pub tool: Option<String>,
    pub args: Option<Map<String, Value>>,
    pub skills: Vec<String>,
    pub skip_pattern: Option<String>,
    pub trigger_heartbeat: bool,
}

impl Default for CronTask {
    fn default() -> Self {
        Self {
            name: String::new(),
            schedule: String::new(),
            r#type: "llm".to_string(),
            description: String::new(),
            command: None,
            tool: None,
            args: None,
            skills: Vec::new(),
            skip_pattern: None,
            trigger_heartbeat: true,
        }
    }
}

static CRON_EXPR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\d*/,\-]+(\s+[\d*/,\-]+){4}$").unwrap());
static HTML_COMMENT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
static FENCED_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)```.*?```").unwrap());
static INLINE_COMMENT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+#.*$").unwrap());
static ACTIVE_TIME_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"(?<![\d#])(\d{1,2}):\d{0,2}\s*-\s*(\d{1,2})(?::\d{0,2})?(?!\d)").unwrap()
});

const ACTIVE_HOUR_HEADINGS: [&str; 5] = [
    "活動時間",
    "稼働時間",
    "active hours",
    "활동 시간",
    "활동시간",
];

fn strip_html_comments(content: &str) -> String {
    HTML_COMMENT_RE.replace_all(content, "").into_owned()
}

pub fn strip_cron_documentation(content: &str) -> String {
    let without_html = HTML_COMMENT_RE.replace_all(content, "");
    FENCED_BLOCK_RE.replace_all(&without_html, "").into_owned()
}

fn normalize_heading_text(line: &str) -> String {
    let mut text = line.trim();
    let bytes = text.as_bytes();
    let mut hashes = 0;
    while hashes < 6 && hashes < bytes.len() && bytes[hashes] == b'#' {
        hashes += 1;
    }
    if hashes > 0 {
        text = &text[hashes..];
        text = text.trim_start();
    }
    text.trim().to_lowercase()
}

fn is_markdown_heading_line(line: &str) -> bool {
    let text = line.trim();
    let bytes = text.as_bytes();
    let mut hashes = 0;
    while hashes < 6 && hashes < bytes.len() && bytes[hashes] == b'#' {
        hashes += 1;
    }
    if hashes == 0 {
        return false;
    }
    let rest = &text[hashes..];
    let mut chars = rest.chars();
    match chars.next() {
        Some(c) if c.is_whitespace() => chars.any(|c| !c.is_whitespace()),
        _ => false,
    }
}

fn extract_active_hours_section(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let start = lines
        .iter()
        .position(|line| ACTIVE_HOUR_HEADINGS.contains(&normalize_heading_text(line).as_str()));
    let Some(start) = start else {
        return String::new();
    };
    let mut section_lines = Vec::new();
    for line in lines.iter().skip(start + 1) {
        let stripped = line.trim();
        if is_markdown_heading_line(stripped) {
            break;
        }
        section_lines.push((*line).to_string());
    }
    section_lines.join("\n")
}

fn inline_active_hours_lines(content: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for line in content.lines() {
        let heading = normalize_heading_text(line);
        let mut matched = false;
        for label in ACTIVE_HOUR_HEADINGS {
            let colon = format!("{label}:");
            let fullwidth = format!("{label}：");
            if heading.starts_with(&colon) || heading.starts_with(&fullwidth) {
                matched = true;
                break;
            }
        }
        if matched {
            let colon_pos = line.find(':');
            let fullwidth_pos = line.find('：');
            let split_pos = match (colon_pos, fullwidth_pos) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if let Some(pos) = split_pos {
                let after = &line[pos + line[pos..].chars().next().map_or(0, |c| c.len_utf8())..];
                targets.push(after.to_string());
            }
        }
    }
    targets
}

fn find_active_hours_in_target(target: &str) -> (Option<i64>, Option<i64>) {
    let Ok(Some(captures)) = ACTIVE_TIME_RE.captures(target) else {
        return (None, None);
    };
    let Some(start_match) = captures.get(1) else {
        return (None, None);
    };
    let Some(end_match) = captures.get(2) else {
        return (None, None);
    };
    let start = start_match.as_str().parse::<i64>().ok();
    let end = end_match.as_str().parse::<i64>().ok();
    match (start, end) {
        (Some(s), Some(e)) if (0..=23).contains(&s) && (0..=24).contains(&e) => (Some(s), Some(e)),
        _ => (None, None),
    }
}

/// Port of `parse_heartbeat_config` (v1 schedule_parser.py 86-121).
pub fn parse_heartbeat_config(content: &str) -> (Option<i64>, Option<i64>) {
    let section = extract_active_hours_section(content);
    let mut targets = Vec::new();
    if !section.is_empty() {
        targets.push(section);
    }
    targets.extend(inline_active_hours_lines(content));
    for target in targets {
        let found = find_active_hours_in_target(&target);
        if found != (None, None) {
            return found;
        }
    }
    (None, None)
}

fn strip_outer_quotes(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let first = trimmed.chars().next();
        let last = trimmed.chars().last();
        if (first == Some('"') && last == Some('"')) || (first == Some('\'') && last == Some('\''))
        {
            let quote = first.unwrap();
            let inner = &trimmed[1..trimmed.len() - 1];
            if !inner.contains(quote) {
                return inner.to_string();
            }
        }
    }
    trimmed.to_string()
}

fn strip_inline_comment(value: &str) -> String {
    INLINE_COMMENT_RE.replace(value, "").into_owned()
}

fn pyyaml_error(yaml_text: &str, err: &str) -> String {
    if err == "unterminated YAML flow sequence" {
        let lines: Vec<&str> = yaml_text.split('\n').collect();
        if let Some((line_idx, line)) = lines
            .iter()
            .enumerate()
            .rev()
            .find(|(_, line)| line.contains('['))
        {
            let col = line.chars().take_while(|c| *c != '[').count() + 1;
            let end_line = lines.len();
            let end_col = lines.last().map(|l| l.chars().count() + 1).unwrap_or(1);
            let spaces = " ".repeat(col + 3);
            let end_spaces = " ".repeat(end_col + 3);
            return format!(
                "while parsing a flow sequence\n  in \"<unicode string>\", line {line_no}, column {col}:\n    {line}\n{spaces}^\nexpected ',' or ']', but got '<stream end>'\n  in \"<unicode string>\", line {end_line}, column {end_col}:\n    {last}\n{end_spaces}^",
                line_no = line_idx + 1,
                last = lines.last().copied().unwrap_or(""),
            );
        }
    }
    err.to_string()
}

fn python_regex_error(pattern: &str, err: &fancy_regex::Error) -> String {
    let display = err.to_string();
    if display.contains("Invalid character class")
        && let Some(pos) = pattern.find('[')
    {
        return format!("unterminated character set at position {pos}");
    }
    display
}

fn normalize_skill_refs(value: &Value) -> Vec<String> {
    match value {
        Value::String(s) => {
            let parts: Vec<&str> = if s.contains(',') {
                s.split(',').collect()
            } else {
                vec![s.as_str()]
            };
            parts
                .into_iter()
                .map(|p| p.trim())
                .filter(|p| !p.is_empty())
                .map(|p| p.to_string())
                .collect()
        }
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                out.extend(normalize_skill_refs(item));
            }
            out
        }
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Small PyYAML-compatible subset used for `args:` / `skills:`.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct YLine {
    indent: usize,
    content: String,
}

impl CronTask {
    fn apply_yaml_args(&mut self, yaml_text: &str) -> Result<(), String> {
        let parsed = yaml_safe_load(yaml_text)?;
        if let Value::Object(map) = parsed
            && let Some(value) = map.get("args")
        {
            self.args = match value {
                Value::Object(obj) => Some(obj.clone()),
                Value::Null => None,
                _ => None,
            };
        }
        Ok(())
    }

    fn apply_yaml_skills(&mut self, yaml_text: &str) -> Result<(), String> {
        let parsed = yaml_safe_load(yaml_text)?;
        if let Value::Object(map) = parsed
            && let Some(value) = map.get("skills")
        {
            self.skills = normalize_skill_refs(value);
        }
        Ok(())
    }
}

fn yaml_safe_load(text: &str) -> Result<Value, String> {
    let mut lines = Vec::new();
    for raw_line in text.lines() {
        let raw = raw_line.trim_end_matches('\r');
        if raw.trim().is_empty() {
            continue;
        }
        let indent = raw.chars().take_while(|c| *c == ' ').count();
        let rest = &raw[indent..];
        let without_comment = strip_yaml_comment(rest);
        let trimmed = without_comment.trim_end_matches([' ', '\t']);
        if trimmed.trim().is_empty() {
            continue;
        }
        lines.push(YLine {
            indent,
            content: trimmed.to_string(),
        });
    }
    if lines.is_empty() {
        return Ok(Value::Null);
    }
    let mut idx = 0;
    let first_indent = lines[0].indent;
    let value = parse_yaml_block(&lines, &mut idx, first_indent)?;
    if idx < lines.len() {
        return Err("unexpected trailing YAML content".to_string());
    }
    Ok(value)
}

fn strip_yaml_comment(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut out = String::new();
    for (i, c) in chars.iter().enumerate() {
        if in_double {
            out.push(*c);
            if escaped {
                escaped = false;
            } else if *c == '\\' {
                escaped = true;
            } else if *c == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            out.push(*c);
            if *c == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    // handled by simply keeping both; the next quote will not close
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        match c {
            '"' => {
                in_double = true;
                out.push(*c);
            }
            '\'' => {
                in_single = true;
                out.push(*c);
            }
            '#' => {
                let preceded_by_space = i == 0 || chars[i - 1] == ' ' || chars[i - 1] == '\t';
                if preceded_by_space {
                    break;
                }
                out.push(*c);
            }
            _ => out.push(*c),
        }
    }
    out
}

fn starts_with_dash(content: &str) -> bool {
    content == "-" || content.starts_with("- ")
}

fn parse_yaml_block(lines: &[YLine], idx: &mut usize, indent: usize) -> Result<Value, String> {
    if *idx >= lines.len() {
        return Ok(Value::Null);
    }
    if starts_with_dash(&lines[*idx].content) {
        parse_yaml_sequence(lines, idx, indent)
    } else {
        parse_yaml_mapping(lines, idx, indent)
    }
}

fn parse_yaml_mapping(lines: &[YLine], idx: &mut usize, indent: usize) -> Result<Value, String> {
    let mut map = Map::new();
    while *idx < lines.len() {
        let line = &lines[*idx];
        if line.indent < indent {
            break;
        }
        if line.indent > indent {
            return Err("unexpected indentation in YAML mapping".to_string());
        }
        if starts_with_dash(&line.content) {
            break;
        }
        let (key, rest) = split_yaml_key(&line.content)?;
        *idx += 1;
        let rest_trimmed = rest.trim();
        let value = if rest_trimmed.is_empty() {
            if *idx < lines.len() && lines[*idx].indent > indent {
                let child_indent = lines[*idx].indent;
                parse_yaml_block(lines, idx, child_indent)?
            } else {
                Value::Null
            }
        } else if rest_trimmed.starts_with('|') || rest_trimmed.starts_with('>') {
            parse_block_scalar(lines, idx, indent, rest_trimmed.starts_with('>'))
        } else {
            parse_inline_value(rest_trimmed)?
        };
        map.insert(key, value);
    }
    Ok(Value::Object(map))
}

fn parse_yaml_sequence(lines: &[YLine], idx: &mut usize, indent: usize) -> Result<Value, String> {
    let mut array = Vec::new();
    while *idx < lines.len() {
        let line = &lines[*idx];
        if line.indent < indent {
            break;
        }
        if line.indent > indent {
            return Err("unexpected indentation in YAML sequence".to_string());
        }
        if !starts_with_dash(&line.content) {
            break;
        }
        let rest = if line.content == "-" {
            ""
        } else {
            line.content[2..].trim()
        };
        *idx += 1;
        if rest.is_empty() {
            if *idx < lines.len() && lines[*idx].indent > indent {
                let child_indent = lines[*idx].indent;
                array.push(parse_yaml_block(lines, idx, child_indent)?);
            } else {
                array.push(Value::Null);
            }
        } else if !starts_with_flow_or_quote(rest) && find_yaml_key_colon(rest).is_some() {
            let (key, value_rest) = split_yaml_key(rest)?;
            let mut map = Map::new();
            let value_trimmed = value_rest.trim();
            let value = if value_trimmed.is_empty() {
                if *idx < lines.len() && lines[*idx].indent > indent {
                    let child_indent = lines[*idx].indent;
                    parse_yaml_block(lines, idx, child_indent)?
                } else {
                    Value::Null
                }
            } else {
                parse_inline_value(value_trimmed)?
            };
            map.insert(key, value);
            if *idx < lines.len() && lines[*idx].indent > indent {
                let item_indent = lines[*idx].indent;
                let more = parse_yaml_block(lines, idx, item_indent)?;
                if let Value::Object(more_map) = more {
                    for (k, v) in more_map {
                        map.insert(k, v);
                    }
                } else {
                    return Err("expected mapping item in YAML sequence".to_string());
                }
            }
            array.push(Value::Object(map));
        } else {
            array.push(parse_inline_value(rest)?);
        }
    }
    Ok(Value::Array(array))
}

fn parse_block_scalar(
    lines: &[YLine],
    idx: &mut usize,
    parent_indent: usize,
    folded: bool,
) -> Value {
    let mut parts = Vec::new();
    while *idx < lines.len() && lines[*idx].indent > parent_indent {
        parts.push(lines[*idx].content.clone());
        *idx += 1;
    }
    let joined = if folded {
        parts.join(" ")
    } else {
        parts.join("\n")
    };
    let mut text = joined;
    if !text.is_empty() {
        text.push('\n');
    }
    Value::String(text)
}

fn starts_with_flow_or_quote(text: &str) -> bool {
    matches!(text.chars().next(), Some('[' | '{' | '"' | '\''))
}

fn find_yaml_key_colon(text: &str) -> Option<usize> {
    let chars: Vec<char> = text.chars().collect();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, c) in chars.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if *c == '\\' {
                escaped = true;
            } else if *c == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if *c == '\'' {
                in_single = false;
            }
            continue;
        }
        match c {
            '"' => in_double = true,
            '\'' => in_single = true,
            ':' => {
                let next_is_space_or_end = i + 1 == chars.len()
                    || chars[i + 1].is_whitespace()
                    || chars[i + 1] == '['
                    || chars[i + 1] == '{';
                if next_is_space_or_end {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_yaml_key(text: &str) -> Result<(String, &str), String> {
    let Some(pos) = find_yaml_key_colon(text) else {
        return Err("expected ':' in YAML mapping".to_string());
    };
    let byte_pos = text[..text.char_indices().nth(pos).map_or(text.len(), |(b, _)| b)].len();
    let raw_key = text[..byte_pos].trim();
    let key = if raw_key.len() >= 2
        && ((raw_key.starts_with('"') && raw_key.ends_with('"'))
            || (raw_key.starts_with('\'') && raw_key.ends_with('\'')))
    {
        parse_quoted_token(raw_key)?
    } else {
        raw_key.to_string()
    };
    let is_colon = text[byte_pos..].starts_with(':');
    if !is_colon {
        return Err("expected ':' in YAML mapping".to_string());
    }
    Ok((key, &text[byte_pos + 1..]))
}

fn parse_inline_value(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Value::Null);
    }
    match trimmed.chars().next().unwrap() {
        '[' | '{' => {
            let mut parser = FlowParser {
                chars: trimmed.chars().collect(),
                pos: 0,
            };
            let value = parser.parse_flow_value()?;
            parser.skip_spaces();
            if parser.pos != parser.chars.len() {
                return Err("unexpected trailing characters after YAML flow value".to_string());
            }
            Ok(value)
        }
        '"' | '\'' => {
            let quote = trimmed.chars().next().unwrap();
            let (value, consumed) = parse_quoted_prefix(trimmed, quote)?;
            if !trimmed[consumed..].trim().is_empty() {
                return Err("unexpected trailing characters after quoted YAML scalar".to_string());
            }
            Ok(Value::String(value))
        }
        _ => Ok(parse_scalar_token(trimmed)),
    }
}

fn parse_quoted_token(text: &str) -> Result<String, String> {
    let quote = text
        .chars()
        .next()
        .ok_or_else(|| "empty quoted YAML token".to_string())?;
    let (value, consumed) = parse_quoted_prefix(text, quote)?;
    if !text[consumed..].trim().is_empty() {
        return Err("unexpected trailing characters after quoted YAML scalar".to_string());
    }
    Ok(value)
}

fn parse_quoted_prefix(text: &str, quote: char) -> Result<(String, usize), String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.first() != Some(&quote) {
        return Err("invalid quoted YAML scalar".to_string());
    }
    let mut out = String::new();
    let mut i = 1;
    while i < chars.len() {
        let c = chars[i];
        if quote == '\'' {
            if c == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                let consumed: usize = chars[..=i].iter().map(|ch| ch.len_utf8()).sum();
                return Ok((out, consumed));
            }
            out.push(c);
            i += 1;
        } else {
            if c == '"' {
                let consumed: usize = chars[..=i].iter().map(|ch| ch.len_utf8()).sum();
                return Ok((out, consumed));
            }
            if c == '\\' {
                if i + 1 >= chars.len() {
                    return Err("unterminated escape in YAML string".to_string());
                }
                let esc = chars[i + 1];
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'u' => {
                        if i + 5 >= chars.len() {
                            return Err("invalid unicode escape in YAML string".to_string());
                        }
                        let hex: String = chars[i + 2..i + 6].iter().collect();
                        let code = u32::from_str_radix(&hex, 16)
                            .map_err(|_| "invalid unicode escape in YAML string".to_string())?;
                        let ch = char::from_u32(code)
                            .ok_or_else(|| "invalid unicode escape in YAML string".to_string())?;
                        out.push(ch);
                        i += 4;
                    }
                    other => {
                        out.push(other);
                    }
                }
                i += 2;
            } else {
                out.push(c);
                i += 1;
            }
        }
    }
    Err("unterminated quoted YAML string".to_string())
}

struct FlowParser {
    chars: Vec<char>,
    pos: usize,
}

impl FlowParser {
    fn skip_spaces(&mut self) {
        while self.pos < self.chars.len() && self.chars[self.pos].is_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn parse_flow_value(&mut self) -> Result<Value, String> {
        self.skip_spaces();
        let Some(c) = self.peek() else {
            return Err("unexpected end of YAML flow value".to_string());
        };
        match c {
            '[' => self.parse_flow_sequence(),
            '{' => self.parse_flow_mapping(),
            '"' | '\'' => {
                let rest: String = self.chars[self.pos..].iter().collect();
                let (value, consumed) = parse_quoted_prefix(&rest, c)?;
                self.pos += rest[..consumed].chars().count();
                Ok(Value::String(value))
            }
            _ => {
                let start = self.pos;
                while self.pos < self.chars.len() {
                    let ch = self.chars[self.pos];
                    if ch == ',' || ch == ']' || ch == '}' {
                        break;
                    }
                    self.pos += 1;
                }
                let token: String = self.chars[start..self.pos].iter().collect();
                let trimmed = token.trim();
                if trimmed.is_empty() {
                    return Err("empty YAML flow value".to_string());
                }
                Ok(parse_scalar_token(trimmed))
            }
        }
    }

    fn parse_flow_sequence(&mut self) -> Result<Value, String> {
        self.pos += 1; // '['
        let mut array = Vec::new();
        self.skip_spaces();
        if self.peek() == Some(']') {
            self.pos += 1;
            return Ok(Value::Array(array));
        }
        loop {
            let value = self.parse_flow_value()?;
            array.push(value);
            self.skip_spaces();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                    self.skip_spaces();
                    if self.peek() == Some(']') {
                        self.pos += 1;
                        break;
                    }
                }
                Some(']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err("unterminated YAML flow sequence".to_string()),
            }
        }
        Ok(Value::Array(array))
    }

    fn parse_flow_mapping(&mut self) -> Result<Value, String> {
        self.pos += 1; // '{'
        let mut map = Map::new();
        self.skip_spaces();
        if self.peek() == Some('}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_spaces();
            let key = match self.peek() {
                Some('"') | Some('\'') => {
                    let quote = self.peek().unwrap();
                    let rest: String = self.chars[self.pos..].iter().collect();
                    let (value, consumed) = parse_quoted_prefix(&rest, quote)?;
                    self.pos += rest[..consumed].chars().count();
                    value
                }
                Some(_) => {
                    let start = self.pos;
                    while self.pos < self.chars.len() {
                        let ch = self.chars[self.pos];
                        if ch == ':' || ch == ',' || ch == '}' {
                            break;
                        }
                        self.pos += 1;
                    }
                    self.chars[start..self.pos]
                        .iter()
                        .collect::<String>()
                        .trim()
                        .to_string()
                }
                None => return Err("unterminated YAML flow mapping".to_string()),
            };
            self.skip_spaces();
            if self.peek() != Some(':') {
                return Err("expected ':' in YAML flow mapping".to_string());
            }
            self.pos += 1;
            self.skip_spaces();
            let value = if matches!(self.peek(), Some(',' | '}')) {
                Value::Null
            } else {
                self.parse_flow_value()?
            };
            map.insert(key, value);
            self.skip_spaces();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                    self.skip_spaces();
                    if self.peek() == Some('}') {
                        self.pos += 1;
                        break;
                    }
                }
                Some('}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err("unterminated YAML flow mapping".to_string()),
            }
        }
        Ok(Value::Object(map))
    }
}

fn parse_scalar_token(token: &str) -> Value {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Value::Null;
    }
    let lower = trimmed.to_lowercase();
    match lower.as_str() {
        "null" | "~" => return Value::Null,
        "true" | "yes" | "on" | "y" => return Value::Bool(true),
        "false" | "no" | "off" | "n" => return Value::Bool(false),
        _ => {}
    }
    if let Ok(int_value) = trimmed.parse::<i64>() {
        return Value::Number(Number::from(int_value));
    }
    let looks_float = trimmed.contains('.') || trimmed.contains('e') || trimmed.contains('E');
    if looks_float
        && let Ok(float_value) = trimmed.parse::<f64>()
        && let Some(number) = Number::from_f64(float_value)
    {
        return Value::Number(number);
    }
    Value::String(trimmed.to_string())
}

fn parse_cron_md_sections(cleaned: &str) -> Vec<(String, Vec<String>)> {
    let mut sections = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_lines: Vec<String> = Vec::new();
    for raw_line in cleaned.lines() {
        if let Some(rest) = raw_line.strip_prefix("## ") {
            if let Some(name) = current_name.take()
                && !name.is_empty()
            {
                sections.push((name, std::mem::take(&mut current_lines)));
            }
            current_name = Some(rest.trim().to_string());
            current_lines.clear();
        } else if current_name.is_some() {
            current_lines.push(raw_line.to_string());
        }
    }
    if let Some(name) = current_name
        && !name.is_empty()
    {
        sections.push((name, current_lines));
    }
    sections
}

fn parse_cron_section(name: &str, lines: &[String], warn: bool) -> (CronTask, Vec<String>) {
    let mut task = CronTask {
        name: name.to_string(),
        ..CronTask::default()
    };
    let mut description_lines: Vec<String> = Vec::new();
    let mut warnings = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        let mut stripped = line.trim();
        if let Some(rest) = stripped.strip_prefix("- ") {
            stripped = rest;
        }
        let stripped_string = stripped.to_string();
        if let Some(rest) = stripped_string.strip_prefix("schedule:") {
            let cleaned = strip_outer_quotes(&strip_inline_comment(rest.trim()));
            task.schedule = cleaned;
        } else if let Some(rest) = stripped_string.strip_prefix("type:") {
            task.r#type = strip_inline_comment(rest.trim());
        } else if let Some(rest) = stripped_string.strip_prefix("command:") {
            task.command = Some(strip_inline_comment(rest.trim()));
        } else if let Some(rest) = stripped_string.strip_prefix("tool:") {
            task.tool = Some(strip_inline_comment(rest.trim()));
        } else if let Some(rest) = stripped_string.strip_prefix("skip_pattern:") {
            let raw = rest.trim();
            let cleaned = strip_outer_quotes(&strip_inline_comment(raw));
            if !cleaned.is_empty() {
                match fancy_regex::Regex::new(&cleaned) {
                    Ok(_) => task.skip_pattern = Some(cleaned),
                    Err(err) => {
                        if warn {
                            warnings.push(format!(
                                "Invalid skip_pattern for task {name}: {}",
                                python_regex_error(&cleaned, &err)
                            ));
                        }
                    }
                }
            }
        } else if let Some(rest) = stripped_string.strip_prefix("trigger_heartbeat:") {
            let value = strip_inline_comment(rest.trim()).to_lowercase();
            task.trigger_heartbeat = !matches!(value.as_str(), "false" | "no" | "0");
        } else if stripped_string.starts_with("args:") {
            let mut yaml_lines = vec![line.clone()];
            i += 1;
            while i < lines.len() {
                let next_line = &lines[i];
                if next_line.starts_with("  ") || next_line.trim().is_empty() {
                    yaml_lines.push(next_line.clone());
                    i += 1;
                } else {
                    break;
                }
            }
            let yaml_text = yaml_lines.join("\n");
            if let Err(err) = task.apply_yaml_args(&yaml_text)
                && warn
            {
                let err = pyyaml_error(&yaml_text, &err);
                warnings.push(format!("Failed to parse args YAML for task {name}: {err}"));
            }
            continue;
        } else if stripped_string.starts_with("skills:") {
            let mut yaml_lines = vec![line.clone()];
            i += 1;
            while i < lines.len() {
                let next_line = &lines[i];
                if next_line.starts_with("  ") || next_line.trim().is_empty() {
                    yaml_lines.push(next_line.clone());
                    i += 1;
                } else {
                    break;
                }
            }
            let yaml_text = yaml_lines.join("\n");
            if let Err(err) = task.apply_yaml_skills(&yaml_text)
                && warn
            {
                let err = pyyaml_error(&yaml_text, &err);
                warnings.push(format!(
                    "Failed to parse skills YAML for task {name}: {err}"
                ));
            }
            continue;
        } else {
            description_lines.push(line.clone());
        }
        i += 1;
    }
    task.description = description_lines.join("\n").trim().to_string();
    if warn && task.r#type == "llm" && task.description.contains("```") {
        warnings.push(format!(
            "Cron task '{name}' is type=llm but contains a code block. If the command is deterministic, use type=command instead."
        ));
    }
    (task, warnings)
}

/// Port of `parse_cron_md` (v1 schedule_parser.py 122-179).
pub fn parse_cron_md_with_warnings(content: &str, warn: bool) -> (Vec<CronTask>, Vec<String>) {
    let cleaned = strip_html_comments(content);
    let sections = parse_cron_md_sections(&cleaned);
    let mut tasks = Vec::new();
    let mut warnings = Vec::new();
    for (name, lines) in sections {
        let (task, section_warnings) = parse_cron_section(&name, &lines, warn);
        tasks.push(task);
        warnings.extend(section_warnings);
    }
    (tasks, warnings)
}

pub fn parse_cron_md(content: &str) -> Vec<CronTask> {
    let (tasks, warnings) = parse_cron_md_with_warnings(content, true);
    for warning in warnings {
        eprintln!("{warning}");
    }
    tasks
}

fn posix_range_to_iso_values(start: i64, end: i64, step: i64) -> Result<Vec<i64>, String> {
    if step == 0 {
        return Err("range() arg 3 must not be zero".to_string());
    }
    let mut values = Vec::new();
    let mut x = start;
    if step > 0 {
        while x <= end {
            values.push((x - 1).rem_euclid(7));
            x += step;
        }
    } else {
        while x >= end {
            values.push((x - 1).rem_euclid(7));
            x += step;
        }
    }
    Ok(values)
}

fn iso_values_to_parts(values: &[i64]) -> Vec<String> {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < values.len() {
        let start = values[i];
        let mut end = start;
        while i + 1 < values.len() && values[i + 1] == end + 1 {
            i += 1;
            end = values[i];
        }
        if start == end {
            parts.push(start.to_string());
        } else {
            parts.push(format!("{start}-{end}"));
        }
        i += 1;
    }
    parts
}

fn try_posix_dow_to_apsched(dow: &str) -> Result<String, String> {
    if dow == "*" {
        return Ok("*".to_string());
    }
    let mut result_parts = Vec::new();
    for part in dow.split(',') {
        if let Some((base, step)) = part.split_once('/') {
            if base == "*" {
                result_parts.push(part.to_string());
                continue;
            }
            let step_int = step
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("invalid literal for int() with base 10: '{step}'"))?;
            if let Some((start_s, end_s)) = base.split_once('-') {
                let start = start_s
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| format!("invalid literal for int() with base 10: '{start_s}'"))?;
                let end = end_s
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| format!("invalid literal for int() with base 10: '{end_s}'"))?;
                let iso_values = posix_range_to_iso_values(start, end, step_int)?;
                result_parts.extend(iso_values_to_parts(&iso_values));
            } else {
                let base_int = base
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| format!("invalid literal for int() with base 10: '{base}'"))?;
                result_parts.push(format!("{}/{}", (base_int - 1).rem_euclid(7), step));
            }
        } else if let Some((start_s, end_s)) = part.split_once('-') {
            let start = start_s
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("invalid literal for int() with base 10: '{start_s}'"))?;
            let end = end_s
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("invalid literal for int() with base 10: '{end_s}'"))?;
            let new_start = (start - 1).rem_euclid(7);
            let new_end = (end - 1).rem_euclid(7);
            if new_start <= new_end {
                result_parts.push(format!("{new_start}-{new_end}"));
            } else {
                let iso_values = posix_range_to_iso_values(start, end, 1)?;
                result_parts.extend(iso_values_to_parts(&iso_values));
            }
        } else {
            let value = part
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("invalid literal for int() with base 10: '{part}'"))?;
            result_parts.push(((value - 1).rem_euclid(7)).to_string());
        }
    }
    Ok(result_parts.join(","))
}

/// POSIX weekday field (0/7=Sunday) converted to APScheduler ISO DOW (0=Monday).
pub fn posix_dow_to_apsched(dow: &str) -> String {
    try_posix_dow_to_apsched(dow).expect("valid POSIX day-of-week expression")
}

/// Port of `parse_schedule` (v1 schedule_parser.py 442-484).
pub fn parse_schedule_with_warnings(
    schedule: &str,
    warn: bool,
) -> (Option<CronTrigger>, Vec<String>) {
    let mut warnings = Vec::new();
    let s = schedule.trim();
    if s.is_empty() {
        if warn {
            warnings.push("Empty schedule expression".to_string());
        }
        return (None, warnings);
    }
    if !CRON_EXPR_RE.is_match(s) {
        if warn {
            warnings.push(format!("Invalid cron expression: '{s}'"));
        }
        return (None, warnings);
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 5 {
        if warn {
            warnings.push(format!("Cron expression must have exactly 5 fields: '{s}'"));
        }
        return (None, warnings);
    }
    let apsched_dow = match try_posix_dow_to_apsched(parts[4]) {
        Ok(value) => value,
        Err(err) => {
            if warn {
                warnings.push(format!("Failed to create CronTrigger from '{s}': {err}"));
            }
            return (None, warnings);
        }
    };
    match CronTrigger::from_cron_fields(parts[0], parts[1], parts[2], parts[3], &apsched_dow) {
        Ok(trigger) => (Some(trigger), warnings),
        Err(err) => {
            if warn {
                warnings.push(format!("Failed to create CronTrigger from '{s}': {err}"));
            }
            (None, warnings)
        }
    }
}

pub fn parse_schedule(schedule: &str) -> Option<CronTrigger> {
    let (trigger, warnings) = parse_schedule_with_warnings(schedule, true);
    for warning in warnings {
        eprintln!("{warning}");
    }
    trigger
}
