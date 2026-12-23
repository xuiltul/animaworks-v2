use anyhow::Result;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::rt::memory::frontmatter::parse_frontmatter;
use crate::rt::memory::paths::resolve_path;
use crate::rt::prompt_inputs::fsutil::{py_str, py_truthy};

#[derive(Debug, Clone)]
pub(crate) struct SkillCapture {
    pub path: PathBuf,
    pub before_text: Option<String>,
    pub before_exists: bool,
}

pub(crate) fn is_skill_document_path(path: &Path, anima_dir: &Path, data_dir: &Path) -> bool {
    let resolved = resolve_path(path);
    let anima_resolved = resolve_path(anima_dir);
    if let Ok(relative) = resolved.strip_prefix(&anima_resolved) {
        let parts: Vec<String> = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect();
        if parts.len() == 2 && parts[0] == "skills" && parts[1].to_lowercase().ends_with(".md") {
            return true;
        }
        if parts.len() >= 3 && parts[0] == "skills" && parts.last().is_some_and(|p| p == "SKILL.md")
        {
            return true;
        }
    }
    let shared_root = resolve_path(&data_dir.join("common_skills"));
    let Ok(parts) = resolved.strip_prefix(&shared_root) else {
        return false;
    };
    let parts: Vec<String> = parts
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    if parts.len() == 1 && parts[0].to_lowercase().ends_with(".md") {
        return true;
    }
    parts.len() >= 2 && parts.last().is_some_and(|p| p == "SKILL.md")
}

pub(crate) fn capture_skill_document(
    path: &Path,
    anima_dir: &Path,
    data_dir: &Path,
) -> Option<SkillCapture> {
    if !is_skill_document_path(path, anima_dir, data_dir) {
        return None;
    }
    let exists = path.is_file();
    let before_text = if exists {
        fs::read_to_string(path).ok()
    } else {
        None
    };
    Some(SkillCapture {
        path: path.to_path_buf(),
        before_text,
        before_exists: exists,
    })
}

fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

fn skill_name(path: &Path) -> String {
    if path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    } else {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    }
}

pub(crate) struct SkillChange<'a> {
    pub capture: &'a SkillCapture,
    pub anima_dir: &'a Path,
    pub data_dir: &'a Path,
    pub after_text: Option<&'a str>,
    pub after_exists: bool,
    pub actor: &'a str,
    pub route: &'a str,
    pub reason: &'a str,
}

/// Port of v1 `record_skill_change` for write/archive routes.
pub(crate) fn record_skill_change(change: SkillChange<'_>) -> Result<()> {
    let SkillChange {
        capture,
        anima_dir,
        data_dir,
        after_text,
        after_exists,
        actor,
        route,
        reason,
    } = change;
    let resolved = resolve_path(&capture.path);
    let common_root = resolve_path(&data_dir.join("common_skills"));
    let is_common = resolved.starts_with(&common_root);
    let (relative_path, ledger_path, snapshot_dir, scope, owner) = if is_common {
        (
            Path::new("common_skills")
                .join(resolved.strip_prefix(&common_root).unwrap_or(Path::new(""))),
            data_dir.join("shared").join("skill_ledger.jsonl"),
            data_dir.join("shared").join("skill_ledger"),
            "common",
            anima_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string(),
        )
    } else {
        let anima_resolved = resolve_path(anima_dir);
        let relative = resolved
            .strip_prefix(&anima_resolved)
            .map(Path::new)
            .unwrap_or(Path::new(""))
            .to_path_buf();
        (
            relative,
            anima_dir.join("state").join("skill_ledger.jsonl"),
            anima_dir.join("state").join("skill_ledger"),
            "personal",
            anima_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string(),
        )
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    fs::create_dir_all(&snapshot_dir)?;
    let snapshot_path = snapshot_dir.join(format!("{id}.md"));
    let snapshot_text = if capture.before_exists {
        capture.before_text.clone().unwrap_or_default()
    } else {
        String::new()
    };
    fs::write(&snapshot_path, snapshot_text.as_bytes())?;
    let snapshot_sha = sha256_bytes(snapshot_text.as_bytes());
    let before_sha = capture
        .before_text
        .as_deref()
        .map(|s| sha256_bytes(s.as_bytes()));
    let after_sha = if after_exists {
        after_text.map(|s| sha256_bytes(s.as_bytes()))
    } else {
        None
    };
    let snapshot_base = if is_common { data_dir } else { anima_dir };
    let snapshot_relative = snapshot_path
        .strip_prefix(snapshot_base)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| snapshot_path.to_string_lossy().replace('\\', "/"));
    let now = chrono::Utc::now();
    let timestamp = if now.timestamp_subsec_micros() == 0 {
        now.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        now.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
    };

    let mut entry = Map::new();
    entry.insert("id".to_string(), Value::String(id.clone()));
    entry.insert("timestamp".to_string(), Value::String(timestamp));
    entry.insert(
        "skill_name".to_string(),
        Value::String(skill_name(&resolved)),
    );
    entry.insert(
        "path".to_string(),
        Value::String(relative_path.to_string_lossy().replace('\\', "/")),
    );
    entry.insert("scope".to_string(), Value::String(scope.to_string()));
    entry.insert("anima".to_string(), Value::String(owner));
    entry.insert("actor".to_string(), Value::String(actor.to_string()));
    entry.insert("route".to_string(), Value::String(route.to_string()));
    entry.insert(
        "snapshot_path".to_string(),
        Value::String(snapshot_relative),
    );
    entry.insert("snapshot_sha256".to_string(), Value::String(snapshot_sha));
    entry.insert(
        "before_sha256".to_string(),
        before_sha.map(Value::String).unwrap_or(Value::Null),
    );
    entry.insert(
        "after_sha256".to_string(),
        after_sha.map(Value::String).unwrap_or(Value::Null),
    );
    entry.insert(
        "before_exists".to_string(),
        Value::Bool(capture.before_exists),
    );
    entry.insert("after_exists".to_string(), Value::Bool(after_exists));
    entry.insert("reason".to_string(), Value::String(reason.to_string()));

    if let Some(parent) = ledger_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&ledger_path)?;
    writeln!(file, "{}", serde_json::to_string(&Value::Object(entry))?)?;
    Ok(())
}

pub(crate) fn metadata_has_human_or_pinned(meta: &Map<String, Value>) -> bool {
    let truthy = |value: Option<&Value>| -> bool {
        match value {
            Some(Value::String(s)) => matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on" | "pinned"
            ),
            Some(other) => py_truthy(other),
            None => false,
        }
    };
    if truthy(meta.get("pinned")) {
        return true;
    }
    let human = [
        "human",
        "user",
        "manual",
        "human-authored",
        "human_written",
        "human-written",
    ];
    let author = meta
        .get("author")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if human.contains(&author.as_str()) {
        return true;
    }
    let mut origins: Vec<String> = Vec::new();
    origins.push(
        meta.get("origin")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default(),
    );
    if let Some(Value::Object(source)) = meta.get("source") {
        for key in ["origin", "type"] {
            origins.push(
                source
                    .get(key)
                    .filter(|v| py_truthy(v))
                    .map(py_str)
                    .unwrap_or_default(),
            );
        }
    }
    origins
        .iter()
        .any(|origin| human.contains(&origin.trim().to_ascii_lowercase().as_str()))
}

pub(crate) fn read_skill_metadata_name(path: &Path) -> String {
    if let Ok(text) = fs::read_to_string(path) {
        let (meta, _) = parse_frontmatter(&text);
        if let Some(name) = meta.get("name").and_then(Value::as_str)
            && !name.is_empty()
        {
            return name.to_string();
        }
    }
    if path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    } else {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data");
        let anima = data.join("animas").join("alice");
        fs::create_dir_all(&anima).unwrap();
        (dir, data, anima)
    }

    #[test]
    fn detects_and_captures_skill_documents() {
        let (_dir, data, anima) = layout();
        let flat = anima.join("skills/flat.md");
        let nested = anima.join("skills/guide/SKILL.md");
        let drawn = anima.join("knowledge/note.md");
        let common = data.join("common_skills/guide/SKILL.md");
        for path in [&flat, &nested, &common] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "content").unwrap();
        }
        fs::create_dir_all(drawn.parent().unwrap()).unwrap();
        fs::write(&drawn, "note").unwrap();

        assert!(is_skill_document_path(&flat, &anima, &data));
        assert!(is_skill_document_path(&nested, &anima, &data));
        assert!(is_skill_document_path(&common, &anima, &data));
        assert!(!is_skill_document_path(&drawn, &anima, &data));

        let capture = capture_skill_document(&flat, &anima, &data).unwrap();
        assert!(capture.before_exists);
        assert_eq!(capture.before_text.as_deref(), Some("content"));
        let missing = anima.join("skills/new.md");
        let capture_missing = capture_skill_document(&missing, &anima, &data).unwrap();
        assert!(!capture_missing.before_exists);
        assert!(capture_missing.before_text.is_none());
        assert!(capture_skill_document(&drawn, &anima, &data).is_none());
    }

    #[test]
    fn records_personal_and_common_change_entries() {
        let (_dir, data, anima) = layout();
        let personal = anima.join("skills/demo.md");
        fs::create_dir_all(personal.parent().unwrap()).unwrap();
        fs::write(&personal, "before").unwrap();
        let capture = capture_skill_document(&personal, &anima, &data).unwrap();
        record_skill_change(SkillChange {
            capture: &capture,
            anima_dir: &anima,
            data_dir: &data,
            after_text: Some("after"),
            after_exists: true,
            actor: "alice",
            route: "write_memory_file",
            reason: "test",
        })
        .unwrap();
        let ledger = anima.join("state/skill_ledger.jsonl");
        let line = fs::read_to_string(&ledger).unwrap();
        let entry: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(entry.get("skill_name"), Some(&json!("demo")));
        assert_eq!(entry.get("path"), Some(&json!("skills/demo.md")));
        assert_eq!(entry.get("scope"), Some(&json!("personal")));
        assert_eq!(entry.get("anima"), Some(&json!("alice")));
        assert_eq!(entry.get("route"), Some(&json!("write_memory_file")));
        let snapshot_path = entry.get("snapshot_path").and_then(Value::as_str).unwrap();
        assert!(snapshot_path.starts_with("state/skill_ledger/"));
        assert!(snapshot_path.ends_with(".md"));
        let snapshot = fs::read_to_string(anima.join(snapshot_path)).unwrap();
        assert_eq!(snapshot, "before");
        assert_eq!(entry.get("before_sha256"), entry.get("snapshot_sha256"));
        assert!(entry.get("after_sha256").and_then(Value::as_str).is_some());
        assert_ne!(entry.get("before_sha256"), entry.get("after_sha256"));

        record_skill_change(SkillChange {
            capture: &capture,
            anima_dir: &anima,
            data_dir: &data,
            after_text: Some("ignored"),
            after_exists: false,
            actor: "alice",
            route: "archive_memory_file",
            reason: "no after",
        })
        .unwrap();
        let entries: Vec<Value> = fs::read_to_string(&ledger)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(entries[1].get("after_sha256"), Some(&Value::Null));
        assert_eq!(entries[1].get("after_exists"), Some(&json!(false)));

        let common = data.join("common_skills/guide/SKILL.md");
        fs::create_dir_all(common.parent().unwrap()).unwrap();
        fs::write(&common, "common before").unwrap();
        let common_capture = capture_skill_document(&common, &anima, &data).unwrap();
        record_skill_change(SkillChange {
            capture: &common_capture,
            anima_dir: &anima,
            data_dir: &data,
            after_text: Some("common after"),
            after_exists: true,
            actor: "alice",
            route: "write_memory_file",
            reason: "shared",
        })
        .unwrap();
        let common_line = fs::read_to_string(data.join("shared/skill_ledger.jsonl")).unwrap();
        let common_entry: Value = serde_json::from_str(common_line.trim()).unwrap();
        assert_eq!(
            common_entry.get("path"),
            Some(&json!("common_skills/guide/SKILL.md"))
        );
        assert_eq!(common_entry.get("skill_name"), Some(&json!("guide")));
        assert_eq!(common_entry.get("scope"), Some(&json!("common")));
        let common_snapshot = common_entry
            .get("snapshot_path")
            .and_then(Value::as_str)
            .unwrap();
        assert!(common_snapshot.starts_with("shared/skill_ledger/"));
        assert_eq!(
            fs::read_to_string(data.join(common_snapshot)).unwrap(),
            "common before"
        );
    }

    #[test]
    fn metadata_human_pinned_and_skill_names() {
        assert!(metadata_has_human_or_pinned(
            &json!({"pinned": "PINNED"}).as_object().unwrap().clone()
        ));
        assert!(metadata_has_human_or_pinned(
            &json!({"pinned": true}).as_object().unwrap().clone()
        ));
        assert!(metadata_has_human_or_pinned(
            &json!({"pinned": 1}).as_object().unwrap().clone()
        ));
        assert!(!metadata_has_human_or_pinned(
            &json!({"pinned": "false"}).as_object().unwrap().clone()
        ));
        assert!(metadata_has_human_or_pinned(
            &json!({"author": "Human"}).as_object().unwrap().clone()
        ));
        assert!(metadata_has_human_or_pinned(
            &json!({"origin": "manual"}).as_object().unwrap().clone()
        ));
        assert!(metadata_has_human_or_pinned(
            &json!({"source": {"origin": "human"}})
                .as_object()
                .unwrap()
                .clone()
        ));
        assert!(metadata_has_human_or_pinned(
            &json!({"source": {"type": "human-authored"}})
                .as_object()
                .unwrap()
                .clone()
        ));
        assert!(!metadata_has_human_or_pinned(
            &json!({"author": true, "origin": 5})
                .as_object()
                .unwrap()
                .clone()
        ));
        assert!(!metadata_has_human_or_pinned(&Map::new()));

        let dir = tempdir().unwrap();
        let with_name = dir.path().join("skills/demo.md");
        fs::create_dir_all(with_name.parent().unwrap()).unwrap();
        fs::write(&with_name, "---\nname: declared\n---\nbody").unwrap();
        assert_eq!(read_skill_metadata_name(&with_name), "declared");
        let skill = dir.path().join("skills/guide/SKILL.md");
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        fs::write(&skill, "no frontmatter").unwrap();
        assert_eq!(read_skill_metadata_name(&skill), "guide");
        let plain = dir.path().join("skills/plain.md");
        fs::write(&plain, "no frontmatter").unwrap();
        assert_eq!(read_skill_metadata_name(&plain), "plain");
        assert_eq!(
            read_skill_metadata_name(&dir.path().join("skills/missing.md")),
            "missing"
        );
    }
}
