//! Shared data shapes that must stay byte-compatible with v1 files.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// v1 `core/schemas.py:116` `Message`, stored as `DATA/shared/inbox/<to>/<id>.json`.
/// `timestamp` is kept as the original ISO-8601 text so files round-trip unchanged.
/// Legacy keys `from`/`to`/`ts` are accepted like v1 `_normalize_legacy_keys`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub thread_id: String,
    #[serde(default)]
    pub reply_to: String,
    #[serde(alias = "from")]
    pub from_person: String,
    #[serde(alias = "to")]
    pub to_person: String,
    #[serde(default = "default_type", rename = "type")]
    pub kind: String,
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub intent: String,
    #[serde(default, alias = "ts")]
    pub timestamp: String,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub source_message_id: String,
    #[serde(default)]
    pub external_user_id: String,
    #[serde(default)]
    pub external_channel_id: String,
    #[serde(default)]
    pub external_thread_ts: String,
    #[serde(default)]
    pub origin_chain: Vec<String>,
    #[serde(default)]
    pub meta: Map<String, Value>,
}

fn default_type() -> String {
    "message".into()
}
fn default_source() -> String {
    "anima".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_legacy_keys_and_defaults() {
        let m: Message = serde_json::from_str(
            r#"{"from":"a","to":"b","content":"hi","ts":"2026-01-01T00:00:00+09:00"}"#,
        )
        .unwrap();
        assert_eq!((m.from_person.as_str(), m.to_person.as_str()), ("a", "b"));
        assert_eq!((m.kind.as_str(), m.source.as_str()), ("message", "anima"));
        assert_eq!(m.timestamp, "2026-01-01T00:00:00+09:00");
    }
}
