use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

fn usage_path(anima_dir: &Path) -> std::path::PathBuf {
    anima_dir.join("state").join("skill_usage.jsonl")
}

pub(crate) struct UsageEvent<'a> {
    pub ts: &'a str,
    pub skill_name: &'a str,
    pub event_type: &'a str,
    pub is_common: bool,
    pub is_procedure: bool,
    pub reference: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub source_origin: Option<&'a str>,
}

/// Port of v1 `SkillUsageTracker.record` (personal procedure/skill events).
pub(crate) fn record_event(anima_dir: &Path, event: UsageEvent<'_>) -> Result<()> {
    let UsageEvent {
        ts,
        skill_name,
        event_type,
        is_common,
        is_procedure,
        reference,
        notes,
        source_origin,
    } = event;
    let mut map = Map::new();
    map.insert("ts".to_string(), Value::String(ts.to_string()));
    map.insert(
        "skill_name".to_string(),
        Value::String(skill_name.to_string()),
    );
    map.insert(
        "event_type".to_string(),
        Value::String(event_type.to_string()),
    );
    map.insert("is_common".to_string(), Value::Bool(is_common));
    map.insert("is_procedure".to_string(), Value::Bool(is_procedure));
    map.insert(
        "ref".to_string(),
        reference
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "notes".to_string(),
        notes
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "source_origin".to_string(),
        source_origin
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    let path = usage_path(anima_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    writeln!(file, "{}", serde_json::to_string(&Value::Object(map))?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn record_event_writes_compact_jsonl() {
        let dir = tempdir().unwrap();
        let anima = dir.path();
        record_event(
            anima,
            UsageEvent {
                ts: "2026-01-02T03:04:05+00:00",
                skill_name: "demo",
                event_type: "success",
                is_common: false,
                is_procedure: false,
                reference: Some("skills/demo.md"),
                notes: Some("ok"),
                source_origin: Some("human"),
            },
        )
        .unwrap();
        record_event(
            anima,
            UsageEvent {
                ts: "2026-01-02T03:05:05+00:00",
                skill_name: "demo",
                event_type: "failure",
                is_common: false,
                is_procedure: false,
                reference: Some("skills/other.md"),
                notes: None,
                source_origin: None,
            },
        )
        .unwrap();
        record_event(
            anima,
            UsageEvent {
                ts: "2026-01-02T03:06:05+00:00",
                skill_name: "other",
                event_type: "success",
                is_common: false,
                is_procedure: false,
                reference: Some("skills/other2.md"),
                notes: Some("noted"),
                source_origin: None,
            },
        )
        .unwrap();

        let text = fs::read_to_string(usage_path(anima)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            r#"{"ts":"2026-01-02T03:04:05+00:00","skill_name":"demo","event_type":"success","is_common":false,"is_procedure":false,"ref":"skills/demo.md","notes":"ok","source_origin":"human"}"#
        );
        assert!(lines[1].contains(r#""notes":null,"source_origin":null"#));
    }
}
