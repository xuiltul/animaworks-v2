//! Outbound chat attachment staging ported from v1 `core/anima/chat_attachments.py`.
use crate::rt::state::{format_iso, serialize_json_compact};
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MAX_CHAT_FILENAME_LENGTH: usize = 120;
pub const MAX_OUTBOUND_FILE_SIZE: u64 = 100 * 1024 * 1024;
pub const MAX_OUTBOUND_FILE_COUNT: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedAttachment {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub media_type: String,
}

impl StagedAttachment {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("name".into(), Value::String(self.name.clone()));
        map.insert("path".into(), Value::String(self.path.clone()));
        map.insert("size".into(), Value::Number(self.size.into()));
        map.insert("media_type".into(), Value::String(self.media_type.clone()));
        Value::Object(map)
    }
}

#[derive(Debug)]
pub enum StageError {
    /// v1 `ValueError` — user-facing invalid attachment error.
    Invalid(String),
    /// v1 `OSError` — filesystem failure while staging.
    Io(String),
}

fn sanitize_filename(name: &str) -> String {
    let mut safe: String = name
        .chars()
        .filter(|ch| *ch != '/' && *ch != '\\' && !ch.is_control())
        .collect();
    safe = safe.trim_start_matches('.').to_string();
    if safe.is_empty() {
        return "file".to_string();
    }
    let len = safe.chars().count();
    if len > MAX_CHAT_FILENAME_LENGTH {
        let (stem, extension) = match safe.rfind('.') {
            Some(index) => {
                let stem = &safe[..index];
                let suffix = &safe[index + 1..];
                (stem.to_string(), format!(".{suffix}"))
            }
            None => (safe.clone(), String::new()),
        };
        let extension_len = extension.chars().count();
        if !extension.is_empty() && extension_len < MAX_CHAT_FILENAME_LENGTH {
            let keep = MAX_CHAT_FILENAME_LENGTH - extension_len;
            safe = format!("{}{extension}", stem.chars().take(keep).collect::<String>());
        } else {
            safe = safe.chars().take(MAX_CHAT_FILENAME_LENGTH).collect();
        }
    }
    if safe.is_empty() {
        "file".to_string()
    } else {
        safe
    }
}

fn extra_media_type(suffix: &str) -> Option<&'static str> {
    match suffix {
        ".md" => Some("text/markdown"),
        ".xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        ".docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        ".pptx" => {
            Some("application/vnd.openxmlformats-officedocument.presentationml.presentation")
        }
        ".m4a" => Some("audio/mp4"),
        ".opus" => Some("audio/ogg"),
        ".mov" => Some("video/quicktime"),
        ".webm" => Some("video/webm"),
        ".flac" => Some("audio/flac"),
        ".csv" => Some("text/csv"),
        ".json" => Some("application/json"),
        _ => None,
    }
}

pub fn guess_media_type(path: &Path) -> String {
    let suffix = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default();
    if let Some(media_type) = extra_media_type(&suffix) {
        return media_type.to_string();
    }
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string()
}

fn record_path(anima_dir: &Path, request_id: &str) -> PathBuf {
    let safe_request_id = sanitize_filename(request_id);
    anima_dir
        .join("run")
        .join("chat_attachments")
        .join(format!("{safe_request_id}.jsonl"))
}

fn read_records(path: &Path) -> Vec<Value> {
    let mut records = Vec::new();
    let Ok(text) = fs::read_to_string(path) else {
        return records;
    };
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) {
            records.push(Value::Object(map));
        }
    }
    records
}

pub fn stage_outbound_file(
    anima_dir: &Path,
    source: &Path,
    display_name: Option<&str>,
    request_id: &str,
    thread_id: &str,
    now: &DateTime<FixedOffset>,
) -> Result<StagedAttachment, StageError> {
    if request_id.is_empty() {
        return Err(StageError::Invalid(crate::rt::assets::t(
            "chat.attach.outbound_missing_request_id",
            &[],
        )));
    }
    if !source.is_file() {
        return Err(StageError::Invalid(crate::rt::assets::t(
            "chat.attach.outbound_not_file",
            &[("path", source.to_string_lossy().as_ref())],
        )));
    }
    let size = fs::metadata(source)
        .map_err(|e| StageError::Io(e.to_string()))?
        .len();
    if size == 0 {
        return Err(StageError::Invalid(crate::rt::assets::t(
            "chat.attach.outbound_empty_file",
            &[(
                "name",
                source.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            )],
        )));
    }
    if size > MAX_OUTBOUND_FILE_SIZE {
        let size_mb = (MAX_OUTBOUND_FILE_SIZE / (1024 * 1024)).to_string();
        return Err(StageError::Invalid(crate::rt::assets::t(
            "chat.attach.outbound_file_too_large",
            &[
                (
                    "name",
                    source.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                ),
                ("size_mb", size_mb.as_str()),
            ],
        )));
    }

    let record_path = record_path(anima_dir, request_id);
    let existing_records = read_records(&record_path);
    if existing_records.len() >= MAX_OUTBOUND_FILE_COUNT {
        let count = MAX_OUTBOUND_FILE_COUNT.to_string();
        return Err(StageError::Invalid(crate::rt::assets::t(
            "chat.attach.outbound_too_many_files",
            &[("count", count.as_str())],
        )));
    }

    let source_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let safe_name = sanitize_filename(display_name.unwrap_or(&source_name));
    let attachments_dir = anima_dir.join("attachments");
    fs::create_dir_all(&attachments_dir).map_err(|e| StageError::Io(e.to_string()))?;
    let timestamp = now.format("%Y%m%d_%H%M%S").to_string();
    let mut index = 1;
    let filename = loop {
        let filename = format!("{timestamp}_a{index}_{safe_name}");
        if !attachments_dir.join(&filename).exists() {
            break filename;
        }
        index += 1;
    };
    let target = attachments_dir.join(&filename);
    fs::copy(source, &target).map_err(|e| StageError::Io(e.to_string()))?;

    let mut record = Map::new();
    record.insert("name".into(), Value::String(safe_name.clone()));
    record.insert(
        "path".into(),
        Value::String(format!("attachments/{filename}")),
    );
    record.insert("size".into(), Value::Number(size.into()));
    record.insert("media_type".into(), Value::String(guess_media_type(source)));
    record.insert("thread_id".into(), Value::String(thread_id.to_string()));
    record.insert("ts".into(), Value::String(format_iso(now)));

    if let Some(parent) = record_path.parent() {
        fs::create_dir_all(parent).map_err(|e| StageError::Io(e.to_string()))?;
    }
    let line = format!("{}\n", serialize_json_compact(&Value::Object(record)));
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&record_path)
        .map_err(|e| StageError::Io(e.to_string()))?;
    file.write_all(line.as_bytes())
        .map_err(|e| StageError::Io(e.to_string()))?;

    Ok(StagedAttachment {
        name: safe_name,
        path: format!("attachments/{filename}"),
        size,
        media_type: guess_media_type(source),
    })
}

fn cleanup_old_records(directory: &Path) {
    let cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
        - (24.0 * 3600.0);
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_file() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            if mtime < cutoff {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn take_thread_records(directory: &Path, skip: &Path, thread_id: &str, since: &str) -> Vec<Value> {
    let mut taken = Vec::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return taken;
    };
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    candidates.sort();
    for path in candidates {
        if path == skip {
            continue;
        }
        let records = read_records(&path);
        let matched: Vec<Value> = records
            .iter()
            .filter(|record| {
                record.get("thread_id").and_then(Value::as_str) == Some(thread_id)
                    && record
                        .get("ts")
                        .map(|ts| match ts {
                            Value::String(s) => s.as_str() >= since,
                            Value::Null => false,
                            other => other.to_string().as_str() >= since,
                        })
                        .unwrap_or(false)
            })
            .cloned()
            .collect();
        if matched.is_empty() {
            continue;
        }
        let rest: Vec<Value> = records
            .into_iter()
            .filter(|record| !matched.contains(record))
            .collect();
        let update_result = if rest.is_empty() {
            fs::remove_file(&path)
        } else {
            let mut text = String::new();
            for record in &rest {
                text.push_str(&serialize_json_compact(record));
                text.push('\n');
            }
            fs::write(&path, text)
        };
        if update_result.is_err() {
            continue;
        }
        taken.extend(matched);
    }
    taken
}

/// v1 `collect_outbound_files`: return and clear staged files for one reply request.
pub fn collect_outbound_files(
    anima_dir: &Path,
    request_id: &str,
    thread_id: Option<&str>,
    since: Option<&str>,
) -> Vec<Value> {
    let directory = anima_dir.join("run").join("chat_attachments");
    cleanup_old_records(&directory);
    if request_id.is_empty() {
        return Vec::new();
    }
    let record_path = record_path(anima_dir, request_id);
    let mut records = read_records(&record_path);
    let _ = fs::remove_file(&record_path);
    if let (Some(thread_id), Some(since)) = (thread_id, since)
        && !thread_id.is_empty()
        && !since.is_empty()
    {
        records.extend(take_thread_records(
            &directory,
            &record_path,
            thread_id,
            since,
        ));
    }
    let mut files = Vec::new();
    for record in records {
        let Some(name) = record.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(path) = record.get("path").and_then(Value::as_str) else {
            continue;
        };
        let size = record
            .get("size")
            .and_then(Value::as_i64)
            .map(Value::from)
            .unwrap_or_else(|| Value::from(0));
        let media_type = record
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream");
        let mut file = Map::new();
        file.insert("name".into(), Value::String(name.to_string()));
        file.insert("path".into(), Value::String(path.to_string()));
        file.insert("size".into(), size);
        file.insert("media_type".into(), Value::String(media_type.to_string()));
        files.push(Value::Object(file));
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_matches_v1_rules() {
        assert_eq!(sanitize_filename("a/b\\c"), "abc");
        assert_eq!(sanitize_filename("...name"), "name");
        assert_eq!(sanitize_filename(""), "file");
        let long = format!("{}.txt", "a".repeat(130));
        let safe = sanitize_filename(&long);
        assert_eq!(safe.chars().count(), 120);
        assert!(safe.ends_with(".txt"));
    }

    #[test]
    fn media_types_match_v1_extras() {
        assert_eq!(guess_media_type(Path::new("a.md")), "text/markdown");
        assert_eq!(
            guess_media_type(Path::new("a.unknown")),
            "application/octet-stream"
        );
    }
}
