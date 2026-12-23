use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::collections::HashSet;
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

pub(crate) struct UsageStatsDetail {
    pub success: i64,
    pub failure: i64,
    pub last_used_at: Option<String>,
}

/// Replay usage JSONL and return aggregate stats for `skill_name`, matching
/// v1 `SkillUsageTracker.get_all_stats()` / `get_stats()` including bucket
/// merging and `last_used_at` (max ISO string across buckets).
pub(crate) fn stats_detail(anima_dir: &Path, skill_name: &str) -> UsageStatsDetail {
    let path = usage_path(anima_dir);
    let Ok(text) = fs::read_to_string(&path) else {
        return UsageStatsDetail {
            success: 0,
            failure: 0,
            last_used_at: None,
        };
    };
    #[derive(Default)]
    struct Bucket {
        name: String,
        success: i64,
        failure: i64,
        last_used_at: Option<String>,
    }
    let mut buckets: Vec<(String, Bucket)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };
        let name = obj.get("skill_name").and_then(Value::as_str).unwrap_or("");
        let event_type = obj.get("event_type").and_then(Value::as_str).unwrap_or("");
        let ts = obj.get("ts").and_then(Value::as_str).unwrap_or("");
        let key = obj
            .get("ref")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if obj
                    .get("is_procedure")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    format!("procedures/{name}.md")
                } else if obj
                    .get("is_common")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    format!("common_skills/{name}/SKILL.md")
                } else {
                    name.to_string()
                }
            });
        let index = buckets.iter().position(|(k, _)| *k == key);
        let bucket = match index {
            Some(i) => &mut buckets[i].1,
            None => {
                buckets.push((
                    key,
                    Bucket {
                        name: name.to_string(),
                        ..Default::default()
                    },
                ));
                &mut buckets.last_mut().unwrap().1
            }
        };
        match event_type {
            "success" => bucket.success += 1,
            "failure" => bucket.failure += 1,
            _ => {}
        }
        if matches!(event_type, "view" | "use" | "success" | "failure")
            && !ts.is_empty()
            && bucket
                .last_used_at
                .as_ref()
                .map(|old| ts > old.as_str())
                .unwrap_or(true)
        {
            bucket.last_used_at = Some(ts.to_string());
        }
        if bucket.name.is_empty() {
            bucket.name = name.to_string();
        }
    }
    let mut merged = UsageStatsDetail {
        success: 0,
        failure: 0,
        last_used_at: None,
    };
    for (_, bucket) in &buckets {
        if bucket.name != skill_name {
            continue;
        }
        merged.success += bucket.success;
        merged.failure += bucket.failure;
        if let Some(ts) = &bucket.last_used_at
            && merged
                .last_used_at
                .as_ref()
                .map(|old| ts > old)
                .unwrap_or(true)
        {
            merged.last_used_at = Some(ts.clone());
        }
    }
    merged
}

/// Replay usage JSONL and return aggregate (success, failure) for `skill_name`.
pub(crate) fn stats(anima_dir: &Path, skill_name: &str) -> (i64, i64) {
    let detail = stats_detail(anima_dir, skill_name);
    (detail.success, detail.failure)
}

pub(crate) struct SkillView<'a> {
    pub ts: &'a str,
    pub rel: &'a str,
    pub is_flat_personal_skill: bool,
    pub is_skill: bool,
    pub is_common_skill: bool,
    pub is_external_skill: bool,
    pub is_procedure: bool,
}

/// Record a one-off view event (each v1 handler call creates a fresh tracker, so no debounce).
pub(crate) fn record_skill_view(anima_dir: &Path, view: SkillView<'_>) -> Result<()> {
    let SkillView {
        ts,
        rel,
        is_flat_personal_skill,
        is_skill,
        is_common_skill,
        is_external_skill,
        is_procedure,
    } = view;
    let parts: Vec<&str> = rel.split('/').collect();
    let skill_name = if is_flat_personal_skill {
        Path::new(rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(rel)
            .to_string()
    } else if is_skill {
        Path::new(rel)
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(rel)
            .to_string()
    } else if is_common_skill {
        if parts.len() >= 3 {
            parts[parts.len() - 2].to_string()
        } else {
            parts
                .last()
                .copied()
                .unwrap_or("")
                .trim_end_matches(".md")
                .to_string()
        }
    } else if is_external_skill {
        if parts.len() >= 4 {
            parts[parts.len() - 2].to_string()
        } else {
            parts
                .last()
                .copied()
                .unwrap_or("")
                .trim_end_matches(".md")
                .to_string()
        }
    } else {
        Path::new(rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(rel)
            .to_string()
    };
    record_event(
        anima_dir,
        UsageEvent {
            ts,
            skill_name: &skill_name,
            event_type: "view",
            is_common: is_common_skill,
            is_procedure,
            reference: Some(rel),
            notes: None,
            source_origin: None,
        },
    )
}

/// Minimal port of `SkillUsageTracker.get_all_stats` keys for reuse in tests.
pub(crate) fn usage_refs(anima_dir: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(text) = fs::read_to_string(usage_path(anima_dir)) else {
        return out;
    };
    for line in text.lines() {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line.trim())
            && let Some(r) = obj.get("ref").and_then(Value::as_str)
        {
            out.insert(r.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn record_event_writes_compact_jsonl_and_stats_merge_by_skill_name() {
        let dir = tempdir().unwrap();
        let anima = dir.path();
        assert_eq!(stats(anima, "demo"), (0, 0));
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
        assert_eq!(stats(anima, "demo"), (1, 1));
        assert_eq!(stats(anima, "other"), (1, 0));

        fs::write(usage_path(anima), "not json\n\n").unwrap();
        assert_eq!(stats(anima, "demo"), (0, 0));
        assert!(usage_refs(anima).is_empty());
    }

    #[test]
    fn record_skill_view_derives_names_for_each_path_shape() {
        let dir = tempdir().unwrap();
        let anima = dir.path();
        let cases = [
            ("skills/flat.md", true, false, false, false, false, "flat"),
            (
                "skills/guide/SKILL.md",
                false,
                true,
                false,
                false,
                false,
                "guide",
            ),
            (
                "common_skills/guide/SKILL.md",
                false,
                false,
                true,
                false,
                false,
                "guide",
            ),
            (
                "external/claude/demo/SKILL.md",
                false,
                false,
                false,
                true,
                false,
                "demo",
            ),
            (
                "procedures/step.md",
                false,
                false,
                false,
                false,
                true,
                "step",
            ),
        ];
        for (rel, flat, skill, common, external, procedure, _name) in cases {
            record_skill_view(
                anima,
                SkillView {
                    ts: "2026-01-02T03:04:05+00:00",
                    rel,
                    is_flat_personal_skill: flat,
                    is_skill: skill,
                    is_common_skill: common,
                    is_external_skill: external,
                    is_procedure: procedure,
                },
            )
            .unwrap();
        }
        let text = fs::read_to_string(usage_path(anima)).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for (row, (_, _, _, _, _, _, name)) in rows.iter().zip(cases) {
            assert_eq!(row.get("skill_name").and_then(Value::as_str), Some(name));
            assert_eq!(row.get("event_type").and_then(Value::as_str), Some("view"));
        }
        assert_eq!(rows[2].get("is_common"), Some(&Value::Bool(true)));
        assert_eq!(rows[4].get("is_procedure"), Some(&Value::Bool(true)));
        let refs = usage_refs(anima);
        assert_eq!(refs.len(), 5);
        assert!(refs.contains("procedures/step.md"));
    }
}
