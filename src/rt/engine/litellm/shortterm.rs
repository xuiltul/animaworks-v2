//! Port of v1 `core/execution/_shortterm_handoff.py` (`asave_threshold_shortterm`),
//! the `SessionState` / `ShortTermMemory` save path in
//! `core/memory/conversation/shortterm.py`, and the `save_shortterm` operation
//! in `core/platform/state_writer.py` used by the Mode A LiteLLM loop.
use crate::rt::engine::litellm::context::ContextTracker;
use crate::rt::state::{self, JsonWriteOptions};
use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

const MAX_RESPONSE_CHARS: usize = 8000;
const MAX_TOOL_ENTRY_CHARS: usize = 500;
const SHORTTERM_ARCHIVE_MAX_FILES: usize = 100;

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionState {
    pub session_id: String,
    pub timestamp: String,
    pub trigger: String,
    pub original_prompt: String,
    pub accumulated_response: String,
    pub tool_uses: Vec<Value>,
    pub context_usage_ratio: f64,
    pub turn_count: i64,
    pub notes: String,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            timestamp: String::new(),
            trigger: String::new(),
            original_prompt: String::new(),
            accumulated_response: String::new(),
            tool_uses: Vec::new(),
            context_usage_ratio: 0.0,
            turn_count: 0,
            notes: String::new(),
        }
    }
}

impl SessionState {
    /// v1 `dataclasses.asdict(SessionState)` key order.
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("session_id".into(), json!(self.session_id));
        map.insert("timestamp".into(), json!(self.timestamp));
        map.insert("trigger".into(), json!(self.trigger));
        map.insert("original_prompt".into(), json!(self.original_prompt));
        map.insert(
            "accumulated_response".into(),
            json!(self.accumulated_response),
        );
        map.insert("tool_uses".into(), Value::Array(self.tool_uses.clone()));
        map.insert(
            "context_usage_ratio".into(),
            json!(self.context_usage_ratio),
        );
        map.insert("turn_count".into(), json!(self.turn_count));
        map.insert("notes".into(), json!(self.notes));
        Value::Object(map)
    }
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StreamCheckpoint {
    pub timestamp: String,
    pub trigger: String,
    pub original_prompt: String,
    pub completed_tools: Vec<Value>,
    pub accumulated_text: String,
    pub retry_count: i64,
}

impl StreamCheckpoint {
    /// v1 `dataclasses.asdict(StreamCheckpoint)` key order.
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("timestamp".into(), json!(self.timestamp));
        map.insert("trigger".into(), json!(self.trigger));
        map.insert("original_prompt".into(), json!(self.original_prompt));
        map.insert(
            "completed_tools".into(),
            Value::Array(self.completed_tools.clone()),
        );
        map.insert("accumulated_text".into(), json!(self.accumulated_text));
        map.insert("retry_count".into(), json!(self.retry_count));
        Value::Object(map)
    }
}

#[derive(Debug, Clone)]
pub struct ShortTermMemory {
    pub anima_dir: PathBuf,
    pub session_type: String,
    pub thread_id: String,
}

impl ShortTermMemory {
    pub fn new(anima_dir: impl AsRef<Path>, session_type: &str, thread_id: &str) -> Self {
        Self {
            anima_dir: anima_dir.as_ref().to_path_buf(),
            session_type: if session_type.is_empty() {
                "chat".to_string()
            } else {
                session_type.to_string()
            },
            thread_id: if thread_id.is_empty() {
                "default".to_string()
            } else {
                thread_id.to_string()
            },
        }
    }

    pub fn shortterm_dir(&self) -> PathBuf {
        let base = self.anima_dir.join("shortterm").join(&self.session_type);
        if self.thread_id == "default" {
            base
        } else {
            base.join(&self.thread_id)
        }
    }

    pub fn archive_dir(&self) -> PathBuf {
        self.shortterm_dir().join("archive")
    }

    fn render_markdown(&self, state: &SessionState) -> String {
        let response = {
            let chars: Vec<char> = state.accumulated_response.chars().collect();
            if chars.len() > MAX_RESPONSE_CHARS {
                let ellipsis = crate::rt::assets::t("shortterm.ellipsis_omitted", &[]);
                let tail: String = chars[chars.len() - MAX_RESPONSE_CHARS..].iter().collect();
                format!("{ellipsis}{tail}")
            } else {
                state.accumulated_response.clone()
            }
        };
        let mut tool_entries = Vec::new();
        let start = state.tool_uses.len().saturating_sub(20);
        for tu in &state.tool_uses[start..] {
            let name = tu
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string();
            let input = tu.get("input").map(python_str).unwrap_or_default();
            let input: String = input.chars().take(MAX_TOOL_ENTRY_CHARS).collect();
            tool_entries.push(format!("- {name}: {input}"));
            let result = tu.get("result").map(python_str).unwrap_or_default();
            let result: String = result.chars().take(MAX_TOOL_ENTRY_CHARS).collect();
            if !result.is_empty() {
                tool_entries.push(format!("  → {result}"));
            }
        }
        let tool_lines = tool_entries.join("\n");
        let none = crate::rt::assets::t("shortterm.none", &[]);
        let tools_text = if tool_lines.is_empty() {
            none.clone()
        } else {
            tool_lines
        };
        let notes_text = if state.notes.is_empty() {
            none
        } else {
            state.notes.clone()
        };
        let session_id =
            crate::rt::assets::t("shortterm.session_id", &[("value", &state.session_id)]);
        let timestamp = crate::rt::assets::t("shortterm.timestamp", &[("value", &state.timestamp)]);
        let trigger = crate::rt::assets::t("shortterm.trigger", &[("value", &state.trigger)]);
        let context_usage_text = format!("{:.0}%", state.context_usage_ratio * 100.0);
        let context_usage =
            crate::rt::assets::t("shortterm.context_usage", &[("value", &context_usage_text)]);
        let turn_count_text = state.turn_count.to_string();
        let turn_count =
            crate::rt::assets::t("shortterm.turn_count", &[("value", &turn_count_text)]);
        let title = crate::rt::assets::t("shortterm.title", &[]);
        let meta_header = crate::rt::assets::t("shortterm.meta_header", &[]);
        let original_request = crate::rt::assets::t("shortterm.original_request", &[]);
        let work_so_far = crate::rt::assets::t("shortterm.work_so_far", &[]);
        let already_sent_note = crate::rt::assets::t("shortterm.already_sent_note", &[]);
        let tools_used_recent = crate::rt::assets::t("shortterm.tools_used_recent", &[]);
        let notes_header = crate::rt::assets::t("shortterm.notes_header", &[]);
        format!(
            "{title}\n\n{meta_header}\n- {session_id}\n- {timestamp}\n- {trigger}\n- {context_usage}\n- {turn_count}\n\n{original_request}\n{}\n\n{work_so_far}\n{already_sent_note}\n{response}\n\n{tools_used_recent}\n{tools_text}\n\n{notes_header}\n{notes_text}\n",
            state.original_prompt,
        )
    }

    /// v1 `_archive_shortterm_files`: move current state into archive and prune.
    fn archive_shortterm_files_at(
        &self,
        shortterm_dir: &Path,
        archive_dir: &Path,
        archive_ts: &str,
    ) -> Result<()> {
        std::fs::create_dir_all(archive_dir)
            .with_context(|| format!("create {}", archive_dir.display()))?;
        for suffix in [".json", ".md"] {
            let source = shortterm_dir.join(format!("session_state{suffix}"));
            if source.exists() {
                let destination = archive_dir.join(format!("{archive_ts}{suffix}"));
                std::fs::rename(&source, &destination).with_context(|| {
                    format!("archive {} -> {}", source.display(), destination.display())
                })?;
            }
        }
        self.prune_archive_at(archive_dir, SHORTTERM_ARCHIVE_MAX_FILES)
    }

    fn prune_archive_at(&self, archive_dir: &Path, max_files: usize) -> Result<()> {
        if !archive_dir.exists() {
            return Ok(());
        }
        let mut archived: Vec<PathBuf> = std::fs::read_dir(archive_dir)
            .with_context(|| format!("read {}", archive_dir.display()))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect();
        archived.sort_by(|a, b| {
            a.file_name()
                .unwrap_or_default()
                .cmp(b.file_name().unwrap_or_default())
        });
        let excess = archived.len().saturating_sub(max_files);
        for path in archived.into_iter().take(excess) {
            if let Err(err) = std::fs::remove_file(&path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(err).with_context(|| format!("prune archive {}", path.display()));
            }
        }
        Ok(())
    }

    /// v1 `LocalStateWriter.save_shortterm`: archive existing files, then
    /// atomically write JSON (indent=2, no trailing newline) and markdown.
    pub fn save_state_at(&self, state: &SessionState, archive_ts: &str) -> Result<PathBuf> {
        let shortterm_dir = self.shortterm_dir();
        let archive_dir = self.archive_dir();
        std::fs::create_dir_all(&shortterm_dir)
            .with_context(|| format!("create {}", shortterm_dir.display()))?;
        self.archive_shortterm_files_at(&shortterm_dir, &archive_dir, archive_ts)?;
        let json_path = shortterm_dir.join("session_state.json");
        let md_path = shortterm_dir.join("session_state.md");
        let opts = JsonWriteOptions {
            indent: Some(2),
            trailing_newline: false,
            sort_keys: false,
            mode: None,
            fsync_dir: false,
        };
        state::atomic_write_json_opts(&json_path, &state.to_value(), &opts)?;
        let markdown = self.render_markdown(state);
        state::atomic_write_text(&md_path, &markdown, None, false)?;
        Ok(json_path)
    }

    pub fn save_state(&self, state: &SessionState) -> Result<PathBuf> {
        let archive_ts = state::now_local().format("%Y%m%d_%H%M%S").to_string();
        self.save_state_at(state, &archive_ts)
    }

    pub fn has_pending(&self) -> bool {
        self.shortterm_dir().join("session_state.json").exists()
    }

    pub fn load(&self) -> Option<SessionState> {
        let json_path = self.shortterm_dir().join("session_state.json");
        if !json_path.exists() {
            return None;
        }
        let raw = std::fs::read_to_string(&json_path).ok()?;
        serde_json::from_str::<SessionState>(&raw).ok()
    }

    pub fn load_markdown(&self) -> String {
        let md_path = self.shortterm_dir().join("session_state.md");
        if md_path.exists() {
            return std::fs::read_to_string(&md_path).unwrap_or_default();
        }
        String::new()
    }

    /// v1 `render_for_injection`: authoritative JSON, markdown only as fallback.
    pub fn render_for_injection(&self) -> String {
        match self.load() {
            Some(state) => self.render_markdown(&state),
            None => self.load_markdown(),
        }
    }

    pub fn archive_existing_at(&self, archive_ts: &str) -> Result<()> {
        let shortterm_dir = self.shortterm_dir();
        if shortterm_dir.exists() {
            let archive_dir = self.archive_dir();
            self.archive_shortterm_files_at(&shortterm_dir, &archive_dir, archive_ts)?;
        }
        Ok(())
    }

    pub fn archive_existing(&self) -> Result<()> {
        let archive_ts = state::now_local().format("%Y%m%d_%H%M%S").to_string();
        self.archive_existing_at(&archive_ts)
    }

    pub fn prune_archive(&self, max_files: usize) -> Result<()> {
        self.prune_archive_at(&self.archive_dir(), max_files)
    }

    pub fn clear_for_clean_start(&self) -> Result<()> {
        let archive_ts = state::now_local().format("%Y%m%d_%H%M%S").to_string();
        self.archive_existing_at(&archive_ts)?;
        self.clear_checkpoint()
    }

    pub async fn aclear_for_clean_start(&self) -> Result<()> {
        self.clear_for_clean_start()
    }

    pub fn checkpoint_path(&self) -> PathBuf {
        self.shortterm_dir().join("stream_checkpoint.json")
    }

    pub fn save_checkpoint(&self, checkpoint: &StreamCheckpoint) -> PathBuf {
        let path = self.checkpoint_path();
        if let Some(parent) = path.parent()
            && let Err(_err) = std::fs::create_dir_all(parent)
        {
            return path;
        }
        let opts = JsonWriteOptions {
            indent: Some(2),
            trailing_newline: false,
            sort_keys: false,
            mode: None,
            fsync_dir: false,
        };
        let _ = state::atomic_write_json_opts(&path, &checkpoint.to_value(), &opts);
        path
    }

    pub async fn asave_checkpoint(&self, checkpoint: &StreamCheckpoint) -> PathBuf {
        self.save_checkpoint(checkpoint)
    }

    pub fn load_checkpoint(&self) -> Option<StreamCheckpoint> {
        let path = self.checkpoint_path();
        if !path.exists() {
            return None;
        }
        let raw = std::fs::read_to_string(&path).ok()?;
        serde_json::from_str::<StreamCheckpoint>(&raw).ok()
    }

    pub fn clear_checkpoint(&self) -> Result<()> {
        let path = self.checkpoint_path();
        if path.exists() {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    pub async fn aclear_checkpoint(&self) -> Result<()> {
        self.clear_checkpoint()
    }

    /// v1 `migrate_legacy_shortterm`: only chat/default moves legacy files.
    pub fn migrate_legacy_files(&self) -> Result<()> {
        if self.session_type != "chat" || self.thread_id != "default" {
            return Ok(());
        }
        let shortterm_dir = self.shortterm_dir();
        let archive_dir = self.archive_dir();
        std::fs::create_dir_all(&shortterm_dir)
            .with_context(|| format!("create {}", shortterm_dir.display()))?;
        let legacy_dir = self.anima_dir.join("shortterm");
        for name in [
            "session_state.json",
            "session_state.md",
            "stream_checkpoint.json",
        ] {
            let source = legacy_dir.join(name);
            let destination = shortterm_dir.join(name);
            if source.exists() && !destination.exists() {
                std::fs::rename(&source, &destination).with_context(|| {
                    format!("migrate {} -> {}", source.display(), destination.display())
                })?;
            }
        }
        let old_archive = legacy_dir.join("archive");
        if old_archive.exists() && !archive_dir.exists() {
            std::fs::rename(&old_archive, &archive_dir).with_context(|| {
                format!(
                    "migrate archive {} -> {}",
                    old_archive.display(),
                    archive_dir.display()
                )
            })?;
        } else if old_archive.exists() && archive_dir.exists() {
            for entry in std::fs::read_dir(&old_archive)
                .with_context(|| format!("read {}", old_archive.display()))?
            {
                let entry = entry?;
                let source = entry.path();
                let destination = archive_dir.join(entry.file_name());
                if !destination.exists() {
                    std::fs::rename(&source, &destination).with_context(|| {
                        format!("migrate {} -> {}", source.display(), destination.display())
                    })?;
                }
            }
            let empty = std::fs::read_dir(&old_archive)
                .with_context(|| format!("read {}", old_archive.display()))?
                .next()
                .is_none();
            if empty {
                std::fs::remove_dir(&old_archive)
                    .with_context(|| format!("remove empty archive {}", old_archive.display()))?;
            }
        }
        Ok(())
    }

    pub async fn ensure_ready(&self) -> Result<()> {
        self.migrate_legacy_files()
    }
}

fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

/// v1 `_extract_tool_uses_from_messages`: last 20 assistant/tool pairs.
pub fn extract_tool_uses_from_messages(messages: &[Value]) -> Vec<Value> {
    let mut tool_uses: Vec<Value> = Vec::new();
    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant"
            && let Some(calls) = msg.get("tool_calls").and_then(Value::as_array)
        {
            for call in calls {
                let function = call.get("function").cloned().unwrap_or_else(|| json!({}));
                let name = function
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let arguments = function
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let input: String = arguments.chars().take(500).collect();
                tool_uses.push(json!({"name": name, "input": input}));
            }
        } else if role == "tool"
            && let Some(last) = tool_uses.last_mut()
        {
            let content = msg
                .get("content")
                .map(python_str)
                .unwrap_or_else(|| "None".to_string());
            let result: String = content.chars().take(500).collect();
            if let Some(obj) = last.as_object_mut() {
                obj.insert("result".into(), Value::String(result));
            }
        }
    }
    let start = tool_uses.len().saturating_sub(20);
    tool_uses[start..].to_vec()
}

pub struct ThresholdHandoff<'a> {
    pub session_id: &'a str,
    pub trigger: &'a str,
    pub original_prompt: &'a str,
    pub accumulated_response: &'a str,
    pub current_text: &'a str,
    pub turn_count: i64,
    pub tool_uses: Vec<Value>,
}

/// v1 `asave_threshold_shortterm` with an injectable clock for deterministic
/// golden tests.
pub fn asave_threshold_shortterm_at(
    tracker: &ContextTracker,
    shortterm: &ShortTermMemory,
    handoff: ThresholdHandoff<'_>,
    timestamp: &str,
    archive_ts: &str,
) -> Result<bool> {
    if !tracker.threshold_exceeded() {
        return Ok(false);
    }
    let full_accumulated = if handoff.accumulated_response.is_empty() {
        handoff.current_text.to_string()
    } else if handoff.current_text.is_empty() {
        handoff.accumulated_response.to_string()
    } else {
        format!("{}\n{}", handoff.accumulated_response, handoff.current_text)
    };
    let state = SessionState {
        session_id: handoff.session_id.to_string(),
        timestamp: timestamp.to_string(),
        trigger: handoff.trigger.to_string(),
        original_prompt: handoff.original_prompt.to_string(),
        accumulated_response: full_accumulated,
        tool_uses: handoff.tool_uses,
        context_usage_ratio: tracker.usage_ratio(),
        turn_count: handoff.turn_count,
        notes: String::new(),
    };
    shortterm.save_state_at(&state, archive_ts)?;
    Ok(true)
}

/// v1 `asave_threshold_shortterm` using the current clock.
pub fn asave_threshold_shortterm(
    tracker: &ContextTracker,
    shortterm: &ShortTermMemory,
    handoff: ThresholdHandoff<'_>,
) -> Result<bool> {
    let timestamp = state::now_iso();
    let archive_ts = state::now_local().format("%Y%m%d_%H%M%S").to_string();
    asave_threshold_shortterm_at(tracker, shortterm, handoff, &timestamp, &archive_ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_last_20_tool_uses_and_truncates() {
        let long_input = "x".repeat(600);
        let mut messages = Vec::new();
        for index in 0..22 {
            messages.push(json!({
                "role": "assistant",
                "tool_calls": [{"function": {"name": format!("tool{index}"), "arguments": long_input}}],
            }));
            messages.push(json!({"role": "tool", "content": format!("result{index}")}));
        }
        let uses = extract_tool_uses_from_messages(&messages);
        assert_eq!(uses.len(), 20);
        assert_eq!(uses[0]["name"], "tool2");
        assert_eq!(uses[0]["result"], "result2");
        assert_eq!(uses[0]["input"].as_str().unwrap().chars().count(), 500);
        assert_eq!(uses[19]["name"], "tool21");
    }

    #[test]
    fn threshold_handoff_matches_v1_golden_files() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/rt-engine-litellm/shortterm/golden");
        let tmp = tempfile::tempdir().unwrap();
        let anima_dir = tmp.path().join("animas").join("golden");
        let tracker = {
            let mut tracker = ContextTracker::new("openai/fixture-model", 0.5, 0.75, 0, 200_000);
            assert!(!tracker.update_from_usage(10_000, 1));
            tracker.update_from_usage(110_000, 1);
            tracker
        };
        assert!(tracker.threshold_exceeded());
        let stm = ShortTermMemory::new(&anima_dir, "chat", "default");
        let saved = asave_threshold_shortterm_at(
            &tracker,
            &stm,
            ThresholdHandoff {
                session_id: "litellm-a",
                trigger: "a_tool_loop",
                original_prompt: "元の依頼\nline2",
                accumulated_response: "これまでの回答",
                current_text: "現在の回答",
                turn_count: 2,
                tool_uses: vec![
                    json!({"name": "Read", "input": "{\"path\":\"a.txt\"}", "result": "hello"}),
                    json!({"name": "Write", "input": "{\"path\":\"b.txt\"}"}),
                ],
            },
            "2026-01-02T03:04:05+09:00",
            "20260102_030405",
        )
        .unwrap();
        assert!(saved);
        let written_dir = anima_dir.join("shortterm").join("chat");
        let expected_json = std::fs::read_to_string(fixture.join("session_state.json")).unwrap();
        let expected_md = std::fs::read_to_string(fixture.join("session_state.md")).unwrap();
        assert_eq!(
            std::fs::read_to_string(written_dir.join("session_state.json")).unwrap(),
            expected_json
        );
        assert_eq!(
            std::fs::read_to_string(written_dir.join("session_state.md")).unwrap(),
            expected_md
        );
        assert!(written_dir.join("archive").is_dir());
    }

    #[test]
    fn no_threshold_means_no_shortterm_write() {
        let tmp = tempfile::tempdir().unwrap();
        let anima_dir = tmp.path().join("animas").join("golden");
        let tracker = ContextTracker::new("openai/fixture-model", 0.5, 0.75, 0, 200_000);
        let stm = ShortTermMemory::new(&anima_dir, "chat", "default");
        let saved = asave_threshold_shortterm_at(
            &tracker,
            &stm,
            ThresholdHandoff {
                session_id: "litellm-a",
                trigger: "a_tool_loop",
                original_prompt: "p",
                accumulated_response: "",
                current_text: "",
                turn_count: 0,
                tool_uses: Vec::new(),
            },
            "2026-01-02T03:04:05+09:00",
            "20260102_030405",
        )
        .unwrap();
        assert!(!saved);
        assert!(!anima_dir.join("shortterm/chat/session_state.json").exists());
    }

    #[test]
    fn render_truncates_long_response_and_tools() {
        let stm = ShortTermMemory::new("/tmp/never-written", "chat", "default");
        let state = SessionState {
            session_id: "litellm-a".into(),
            timestamp: "2026-01-01T00:00:00+09:00".into(),
            trigger: "a_tool_loop".into(),
            original_prompt: "prompt".into(),
            accumulated_response: "a".repeat(9000),
            tool_uses: (0..25)
                .map(|i| json!({"name": format!("t{i}"), "input": "i"}))
                .collect(),
            context_usage_ratio: 0.5,
            turn_count: 7,
            notes: String::new(),
        };
        let md = stm.render_markdown(&state);
        assert!(md.contains("短期記憶"));
        assert!(!md.contains("t4"));
        assert!(md.contains("t5"));
        assert!(md.contains("50%"));
        assert!(md.ends_with('\n'));
    }
}
