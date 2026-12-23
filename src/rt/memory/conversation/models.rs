//! Data model for conversation memory, ported from v1
//! `core/memory/conversation/models.py`.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;

pub const MAX_RESPONSE_CHARS_IN_HISTORY: usize = 2500;
pub const MAX_HUMAN_CHARS_IN_HISTORY: usize = 800;
pub const MAX_STORED_CONTENT_CHARS: usize = 5000;
pub const CHARS_PER_TOKEN: usize = 4;
pub const MAX_DISPLAY_TURNS: usize = 15;
pub const MAX_TOOL_INPUT_SUMMARY: usize = 500;
pub const MAX_TOOL_RESULT_SUMMARY: usize = 2000;
pub const MAX_TOOL_RECORDS_PER_TURN: usize = 10;
pub const MAX_RENDERED_TOOL_RECORDS: usize = 50;
pub const SESSION_GAP_MINUTES: i64 = 10;

pub fn char_len(text: &str) -> usize {
    text.chars().count()
}

pub fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// v1 `_sanitize_tool_id`: replace every character outside `[a-zA-Z0-9_-]`.
pub fn sanitize_tool_id(tool_id: &str) -> String {
    if tool_id.is_empty() {
        return String::new();
    }
    static INVALID: OnceLock<regex::Regex> = OnceLock::new();
    let re = INVALID.get_or_init(|| regex::Regex::new(r"[^a-zA-Z0-9_-]").expect("valid regex"));
    re.replace_all(tool_id, "_").into_owned()
}

/// v1 `_ERROR_PATTERN` matcher.
pub fn matches_error_pattern(text: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::RegexBuilder::new(r"\b(error|failed)\b|エラー[がはをの]|失敗し[たてま]")
            .case_insensitive(true)
            .build()
            .expect("valid regex")
    });
    re.is_match(text)
}

/// v1 `_RESOLVED_PATTERN` matcher.
pub fn matches_resolved_pattern(text: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::RegexBuilder::new(r"(fixed|resolved|解決|修正済み|成功)")
            .case_insensitive(true)
            .build()
            .expect("valid regex")
    });
    re.is_match(text)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ToolRecordRaw {
    tool_name: String,
    #[serde(default)]
    tool_id: String,
    #[serde(default)]
    input_summary: String,
    #[serde(default)]
    result_summary: String,
    #[serde(default)]
    is_error: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "ToolRecordRaw")]
pub struct ToolRecord {
    pub tool_name: String,
    pub tool_id: String,
    pub input_summary: String,
    pub result_summary: String,
    pub is_error: bool,
}

impl From<ToolRecordRaw> for ToolRecord {
    fn from(raw: ToolRecordRaw) -> Self {
        Self::new(
            raw.tool_name,
            raw.tool_id,
            raw.input_summary,
            raw.result_summary,
            raw.is_error,
        )
    }
}

impl ToolRecord {
    pub fn new(
        tool_name: impl Into<String>,
        tool_id: impl Into<String>,
        input_summary: impl Into<String>,
        result_summary: impl Into<String>,
        is_error: bool,
    ) -> Self {
        let mut record = Self {
            tool_name: tool_name.into(),
            tool_id: tool_id.into(),
            input_summary: input_summary.into(),
            result_summary: result_summary.into(),
            is_error,
        };
        if char_len(&record.input_summary) > MAX_TOOL_INPUT_SUMMARY {
            record.input_summary =
                truncate_chars(&record.input_summary, MAX_TOOL_INPUT_SUMMARY) + "...";
        }
        if char_len(&record.result_summary) > MAX_TOOL_RESULT_SUMMARY {
            record.result_summary =
                truncate_chars(&record.result_summary, MAX_TOOL_RESULT_SUMMARY) + "...";
        }
        record
    }

    pub fn from_dict(map: &serde_json::Map<String, Value>) -> Self {
        let get_str = |key: &str| {
            map.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        Self::new(
            get_str("tool_name"),
            get_str("tool_id"),
            get_str("input_summary"),
            get_str("result_summary"),
            map.get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ConversationTurnRaw {
    role: String,
    content: String,
    #[serde(default)]
    timestamp: String,
    #[serde(default)]
    token_estimate: i64,
    #[serde(default)]
    attachments: Vec<String>,
    #[serde(default)]
    tool_records: Vec<ToolRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "ConversationTurnRaw")]
pub struct ConversationTurn {
    pub role: String,
    pub content: String,
    pub timestamp: String,
    pub token_estimate: i64,
    pub attachments: Vec<String>,
    pub tool_records: Vec<ToolRecord>,
}

impl From<ConversationTurnRaw> for ConversationTurn {
    fn from(raw: ConversationTurnRaw) -> Self {
        let timestamp = if raw.timestamp.is_empty() {
            crate::rt::state::now_iso()
        } else {
            raw.timestamp
        };
        let token_estimate = if raw.token_estimate == 0 {
            (char_len(&raw.content) / CHARS_PER_TOKEN) as i64
        } else {
            raw.token_estimate
        };
        Self {
            role: raw.role,
            content: raw.content,
            timestamp,
            token_estimate,
            attachments: raw.attachments,
            tool_records: raw.tool_records,
        }
    }
}

impl ConversationTurn {
    pub fn new(
        role: impl Into<String>,
        content: impl Into<String>,
        timestamp: impl Into<String>,
    ) -> Self {
        let content = content.into();
        let timestamp = timestamp.into();
        let timestamp = if timestamp.is_empty() {
            crate::rt::state::now_iso()
        } else {
            timestamp
        };
        let token_estimate = (char_len(&content) / CHARS_PER_TOKEN) as i64;
        Self {
            role: role.into(),
            content,
            timestamp,
            token_estimate,
            attachments: Vec::new(),
            tool_records: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ConversationState {
    pub anima_name: String,
    pub turns: Vec<ConversationTurn>,
    pub compressed_summary: String,
    pub compressed_turn_count: i64,
    pub last_finalized_turn_index: i64,
}

impl ConversationState {
    pub fn new(anima_name: impl Into<String>) -> Self {
        Self {
            anima_name: anima_name.into(),
            ..Self::default()
        }
    }

    /// v1 `total_token_estimate` property.
    pub fn total_token_estimate(&self) -> i64 {
        let summary_tokens = (char_len(&self.compressed_summary) / CHARS_PER_TOKEN) as i64;
        let turn_tokens: i64 = self.turns.iter().map(|t| t.token_estimate).sum();
        summary_tokens + turn_tokens
    }

    /// v1 `total_turn_count` property.
    pub fn total_turn_count(&self) -> i64 {
        self.turns.len() as i64 + self.compressed_turn_count
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("ConversationState serializes")
    }

    /// v1 saved-state loading: missing fields default, malformed shapes fail.
    pub fn from_value(value: Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(value)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSessionSummary {
    pub title: String,
    pub episode_body: String,
    pub resolved_items: Vec<String>,
    pub new_tasks: Vec<String>,
    pub current_status: String,
    pub has_state_changes: bool,
}

/// Helper used by the generated date path in finalize.
pub fn date_string(date: &NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}
