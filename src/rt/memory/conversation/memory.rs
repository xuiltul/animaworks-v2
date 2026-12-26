//! Conversation memory, ported from v1 `core/memory/conversation/memory.py`.

use super::HelperLlm;
use super::compression::{self, CompressionResult};
use super::finalize;
use super::models::{
    CHARS_PER_TOKEN, ConversationState, ConversationTurn, MAX_STORED_CONTENT_CHARS,
    MAX_TOOL_RECORDS_PER_TURN, ToolRecord, char_len, truncate_chars,
};
use crate::rt::activity::Clock;
use crate::rt::assets::t;
use crate::rt::config::{ModelConfig, load_config};
use crate::rt::state::{self, format_iso, serialize_json};
use anyhow::Result;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredTurn {
    role: String,
    content: String,
    #[serde(default)]
    timestamp: String,
    #[serde(default)]
    token_estimate: i64,
    #[serde(default)]
    attachments: Vec<String>,
}

pub struct ConversationMemory {
    pub anima_dir: PathBuf,
    pub anima_name: String,
    pub model_config: ModelConfig,
    pub thread_id: String,
    state_path: PathBuf,
    transcript_dir: PathBuf,
    state: Mutex<Option<ConversationState>>,
    finalize_lock: Arc<tokio::sync::Mutex<()>>,
    helper: HelperLlm,
    clock: Clock,
    data_dir: PathBuf,
}

impl ConversationMemory {
    pub fn new(
        anima_dir: impl AsRef<Path>,
        model_config: ModelConfig,
        thread_id: &str,
        helper: HelperLlm,
    ) -> Self {
        let anima_dir = anima_dir.as_ref().to_path_buf();
        let anima_name = anima_dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let thread_id = if thread_id.is_empty() {
            "default".to_string()
        } else {
            thread_id.to_string()
        };
        let state_path = if thread_id == "default" {
            anima_dir.join("state").join("conversation.json")
        } else {
            anima_dir
                .join("state")
                .join("conversations")
                .join(format!("{thread_id}.json"))
        };
        let transcript_dir = anima_dir.join("transcripts");
        let clock: Clock = Arc::new(state::now_local);
        let data_dir = infer_data_dir(&anima_dir);
        let finalize_lock = finalize_lock_by_key(&format!("{}:{thread_id}", anima_dir.display()));
        Self {
            anima_dir,
            anima_name,
            model_config,
            thread_id,
            state_path,
            transcript_dir,
            state: Mutex::new(None),
            finalize_lock,
            helper,
            clock,
            data_dir,
        }
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_data_dir(mut self, data_dir: impl AsRef<Path>) -> Self {
        self.data_dir = data_dir.as_ref().to_path_buf();
        let key = format!("{}:{}", self.anima_dir.display(), self.thread_id);
        self.finalize_lock = finalize_lock_by_key(&key);
        self
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn state_path(&self) -> &Path {
        &self.state_path
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, Option<ConversationState>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_state(&self, new_state: ConversationState) {
        *self.lock_state() = Some(new_state);
    }

    pub fn load(&self) -> ConversationState {
        {
            let guard = self.lock_state();
            if let Some(current) = guard.as_ref() {
                return current.clone();
            }
        }
        let loaded = if self.state_path.exists() {
            match self.read_state_file() {
                Some(parsed) => parsed,
                None => ConversationState::new(self.anima_name.clone()),
            }
        } else {
            ConversationState::new(self.anima_name.clone())
        };
        {
            let mut guard = self.lock_state();
            if guard.is_none() {
                *guard = Some(loaded.clone());
            }
            guard.as_ref().expect("state initialized").clone()
        }
    }

    fn read_state_file(&self) -> Option<ConversationState> {
        let raw = fs::read_to_string(&self.state_path).ok()?;
        let data: Value = serde_json::from_str(&raw).ok()?;
        let object = data.as_object()?;
        let anima_name = match object.get("anima_name") {
            Some(Value::String(s)) => s.clone(),
            Some(_) => return None,
            None => self.anima_name.clone(),
        };
        let turns: Vec<ConversationTurn> = match object.get("turns") {
            None => Vec::new(),
            Some(Value::Array(items)) => {
                let mut parsed = Vec::new();
                for item in items {
                    parsed.push(self.parse_stored_turn(item)?);
                }
                parsed
            }
            Some(_) => return None,
        };
        let compressed_summary = match object.get("compressed_summary") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return None,
        };
        let compressed_turn_count = match object.get("compressed_turn_count") {
            None => 0,
            Some(Value::Number(n)) => n.as_i64()?,
            Some(_) => return None,
        };
        let last_finalized_turn_index = match object.get("last_finalized_turn_index") {
            None => 0,
            Some(Value::Number(n)) => n.as_i64()?,
            Some(_) => return None,
        };
        Some(ConversationState {
            anima_name,
            turns,
            compressed_summary,
            compressed_turn_count,
            last_finalized_turn_index,
        })
    }

    fn parse_stored_turn(&self, value: &Value) -> Option<ConversationTurn> {
        let raw_turn = value.as_object()?;
        let raw_records = match raw_turn.get("tool_records") {
            None => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(_) => return None,
        };
        let mut filtered: Map<String, Value> = raw_turn
            .iter()
            .filter(|(key, _)| key.as_str() != "tool_records")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let timestamp_missing_or_empty = match filtered.get("timestamp") {
            None => true,
            Some(Value::String(s)) => s.is_empty(),
            Some(_) => return None,
        };
        if timestamp_missing_or_empty {
            filtered.insert(
                "timestamp".into(),
                Value::String(format_iso(&(self.clock)())),
            );
        }
        let stored: StoredTurn = serde_json::from_value(Value::Object(filtered)).ok()?;
        let token_estimate = if stored.token_estimate == 0 {
            (char_len(&stored.content) / CHARS_PER_TOKEN) as i64
        } else {
            stored.token_estimate
        };
        let mut tool_records = Vec::new();
        for record in raw_records {
            tool_records.push(serde_json::from_value::<ToolRecord>(record).ok()?);
        }
        Some(ConversationTurn {
            role: stored.role,
            content: stored.content,
            timestamp: stored.timestamp,
            token_estimate,
            attachments: stored.attachments,
            tool_records,
        })
    }

    pub fn write_state_only(&self, state: &ConversationState) -> Result<()> {
        let text = serialize_json(&state.to_value(), Some(2), false);
        state::atomic_write_text(&self.state_path, &text, None, false)
    }

    /// Remove `index..` from the conversation and keep `last_finalized_turn_index` valid.
    pub fn truncate_turns_from(&self, index: usize) -> Result<usize> {
        let mut state = self.load();
        if index >= state.turns.len() {
            return Ok(0);
        }
        let removed = state.turns.len() - index;
        state.turns.truncate(index);
        state.last_finalized_turn_index = state
            .last_finalized_turn_index
            .clamp(0, state.turns.len() as i64);
        self.write_state_only(&state)?;
        self.set_state(state);
        Ok(removed)
    }

    pub fn save(&self) -> Result<()> {
        let state = self.load();
        self.write_state_only(&state)
    }

    pub async fn asave(&self) -> Result<()> {
        self.save()
    }

    fn valid_date(date: &str) -> bool {
        static RE: OnceLock<regex::Regex> = OnceLock::new();
        let re = RE.get_or_init(|| {
            regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("valid transcript date regex")
        });
        re.is_match(date)
    }

    pub fn load_transcript(&self, date: &str) -> Vec<Value> {
        if !Self::valid_date(date) {
            return Vec::new();
        }
        let path = self.transcript_dir.join(format!("{date}.jsonl"));
        if !path.exists() {
            return Vec::new();
        }
        let Ok(text) = fs::read_to_string(&path) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                messages.push(value);
            }
        }
        messages
    }

    fn transcript_entry(
        &self,
        role: &str,
        content: &str,
        from_person: &str,
        thread_id: &str,
        attachments: Option<&[String]>,
        tool_names: Option<&[String]>,
    ) -> Value {
        let mut entry = Map::new();
        entry.insert("ts".into(), Value::String(format_iso(&(self.clock)())));
        entry.insert("role".into(), Value::String(role.to_string()));
        entry.insert("content".into(), Value::String(content.to_string()));
        if !from_person.is_empty() {
            entry.insert("from".into(), Value::String(from_person.to_string()));
        }
        if !thread_id.is_empty() && thread_id != "default" {
            entry.insert("thread_id".into(), Value::String(thread_id.to_string()));
        }
        if let Some(attachments) = attachments.filter(|a| !a.is_empty()) {
            entry.insert(
                "attachments".into(),
                Value::Array(
                    attachments
                        .iter()
                        .map(|a| Value::String(a.clone()))
                        .collect(),
                ),
            );
        }
        if let Some(tool_names) = tool_names.filter(|t| !t.is_empty()) {
            entry.insert(
                "tool_names".into(),
                Value::Array(
                    tool_names
                        .iter()
                        .map(|n| Value::String(n.clone()))
                        .collect(),
                ),
            );
        }
        Value::Object(entry)
    }

    pub fn write_transcript(
        &self,
        role: &str,
        content: &str,
        from_person: &str,
        thread_id: &str,
        attachments: Option<&[String]>,
        tool_names: Option<&[String]>,
    ) -> Result<()> {
        let entry = self.transcript_entry(
            role,
            content,
            from_person,
            thread_id,
            attachments,
            tool_names,
        );
        let line = format!("{}\n", state::serialize_json_compact(&entry));
        let date = (self.clock)().date_naive().format("%Y-%m-%d").to_string();
        let path = self.transcript_dir.join(format!("{date}.jsonl"));
        fs::create_dir_all(&self.transcript_dir)?;
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o644)
            .open(&path)?;
        file.write_all(line.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    }

    pub async fn awrite_transcript(
        &self,
        role: &str,
        content: &str,
        from_person: &str,
        thread_id: &str,
        attachments: Option<&[String]>,
        tool_names: Option<&[String]>,
    ) -> Result<()> {
        self.write_transcript(
            role,
            content,
            from_person,
            thread_id,
            attachments,
            tool_names,
        )
    }

    pub fn append_turn(
        &self,
        role: &str,
        content: &str,
        attachments: Option<Vec<String>>,
        tool_records: Option<Vec<ToolRecord>>,
    ) {
        let _ = self.append_turn_with_handle(role, content, attachments, tool_records);
    }

    /// Like [`append_turn`], returning the stored turn so a failed steering injection can
    /// remove exactly that turn without overwriting concurrent assistant appends.
    pub fn append_turn_with_handle(
        &self,
        role: &str,
        content: &str,
        attachments: Option<Vec<String>>,
        tool_records: Option<Vec<ToolRecord>>,
    ) -> ConversationTurn {
        let original_len = char_len(content);
        let mut content = content.to_string();
        if original_len > MAX_STORED_CONTENT_CHARS {
            let suffix = t(
                "conversation.truncated_suffix",
                &[("length", &original_len.to_string())],
            );
            content = format!(
                "{}{suffix}",
                truncate_chars(content.as_str(), MAX_STORED_CONTENT_CHARS)
            );
        }
        let records: Vec<ToolRecord> = tool_records
            .unwrap_or_default()
            .into_iter()
            .take(MAX_TOOL_RECORDS_PER_TURN)
            .collect();
        let token_estimate = (char_len(&content) / CHARS_PER_TOKEN) as i64;
        let turn = ConversationTurn {
            role: role.to_string(),
            content,
            timestamp: format_iso(&(self.clock)()),
            token_estimate,
            attachments: attachments.unwrap_or_default(),
            tool_records: records,
        };
        let mut guard = self.lock_state();
        let state = guard.get_or_insert_with(|| ConversationState::new(self.anima_name.clone()));
        state.turns.push(turn.clone());
        turn
    }

    /// Remove the last stored turn equal to `turn` (v1 steering rollback identity match).
    pub fn remove_turn_matching(&self, turn: &ConversationTurn) -> bool {
        let mut guard = self.lock_state();
        let Some(state) = guard.as_mut() else {
            return false;
        };
        if let Some(index) = state.turns.iter().rposition(|candidate| candidate == turn) {
            state.turns.remove(index);
            true
        } else {
            false
        }
    }

    pub fn clear(&self) -> Result<()> {
        self.set_state(ConversationState::new(self.anima_name.clone()));
        if self.state_path.exists() {
            fs::remove_file(&self.state_path)?;
        }
        Ok(())
    }

    pub async fn aclear(&self) -> Result<()> {
        self.clear()
    }

    pub fn load_context_window_overrides(&self) -> Option<BTreeMap<String, i64>> {
        let config = load_config(Some(self.data_dir.as_path())).ok()?;
        if config.model_context_windows.is_empty() {
            None
        } else {
            Some(
                config
                    .model_context_windows
                    .iter()
                    .map(|(key, value)| (key.clone(), *value))
                    .collect(),
            )
        }
    }

    pub fn needs_compression(&self) -> bool {
        let state = self.load();
        let load_fn = || self.load_context_window_overrides();
        compression::needs_compression(&state, &self.model_config, &self.data_dir, &load_fn)
    }

    pub async fn compress(&self) -> Result<CompressionResult> {
        let mut state = self.load();
        let outcome = compression::compress(
            &mut state,
            &self.model_config,
            &|s| self.write_state_only(s),
            &self.anima_name,
            &self.anima_dir,
            &self.helper,
        )
        .await;
        self.set_state(state);
        outcome
    }

    /// Fold all but the last `keep` turns into the summary. Unlike [`Self::compress`], a
    /// failing helper model is an error and changes nothing.
    pub async fn summarize_older_turns(&self, keep: usize) -> Result<CompressionResult> {
        let mut state = self.load();
        let before = state.turns.len();
        let split = before.saturating_sub(keep);
        let summary = compression::call_compression_llm(
            &state.compressed_summary,
            &compression::format_turns_for_compression(&state.turns[..split]),
            &self.anima_dir,
            &self.helper,
        )
        .await?;
        if summary.trim().is_empty() {
            anyhow::bail!("helper model returned an empty summary");
        }
        state.turns.drain(..split);
        state.compressed_summary = summary;
        state.compressed_turn_count += split as i64;
        state.last_finalized_turn_index =
            (state.last_finalized_turn_index - split as i64).max(0);
        self.write_state_only(&state)?;
        let result = CompressionResult {
            status: "llm_primary".to_string(),
            performed: true,
            fallback_used: String::new(),
            raw_turns_before: before,
            raw_turns_after: state.turns.len(),
            compressed_turns: split,
            summary_chars: char_len(&state.compressed_summary),
            error: String::new(),
        };
        self.set_state(state);
        Ok(result)
    }

    pub async fn compress_if_needed(&self) -> Result<bool> {
        Ok(self.compress_if_needed_detailed().await?.performed)
    }

    pub async fn compress_if_needed_detailed(&self) -> Result<CompressionResult> {
        let mut state = self.load();
        let load_fn = || self.load_context_window_overrides();
        let outcome = compression::compress_if_needed_detailed(
            &mut state,
            &self.model_config,
            &self.data_dir,
            &load_fn,
            &|s| self.write_state_only(s),
            &self.anima_dir,
            &self.helper,
        )
        .await;
        self.set_state(state);
        outcome
    }

    pub async fn finalize_if_session_ended(&self) -> Result<bool> {
        let mut state = self.load();
        let outcome = finalize::finalize_if_session_ended(
            &self.finalize_lock,
            &self.anima_dir,
            &mut state,
            &|s| self.write_state_only(s),
            &self.helper,
            &self.data_dir,
            &self.clock,
        )
        .await;
        self.set_state(state);
        outcome
    }
}

fn infer_data_dir(anima_dir: &Path) -> PathBuf {
    if anima_dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n == "animas")
        .unwrap_or(false)
        && let Some(parent) = anima_dir.parent().and_then(|p| p.parent())
    {
        return parent.to_path_buf();
    }
    crate::rt::paths::data_dir()
}

fn finalize_lock_by_key(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let mut map = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

#[cfg(test)]
mod truncate_tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn test_memory(dir: &Path, thread_id: &str) -> ConversationMemory {
        let anima_dir = dir.join("animas").join("sora");
        let model_config = ModelConfig::default();
        let helper: HelperLlm = Arc::new(|_| Box::pin(async { Ok(String::new()) }));
        let memory = ConversationMemory::new(&anima_dir, model_config, thread_id, helper)
            .with_data_dir(dir);
        let path = memory.state_path().to_path_buf();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            json!({
                "anima_name": "sora",
                "turns": [
                    {"role": "human", "content": "one", "timestamp": "2026-12-20T09:00:00+09:00"},
                    {"role": "assistant", "content": "two", "timestamp": "2026-12-20T09:00:01+09:00"},
                    {"role": "human", "content": "three", "timestamp": "2026-12-20T09:00:02+09:00"},
                    {"role": "assistant", "content": "four", "timestamp": "2026-12-20T09:00:03+09:00"}
                ],
                "compressed_summary": "kept summary",
                "compressed_turn_count": 2,
                "last_finalized_turn_index": 4
            })
            .to_string(),
        )
        .unwrap();
        memory
    }

    #[test]
    fn truncate_turns_from_clamps_last_finalized_and_is_noop_at_end() {
        let dir = tempfile::tempdir().unwrap();
        let memory = test_memory(dir.path(), "rewound");
        assert_eq!(memory.truncate_turns_from(1).unwrap(), 3);
        let state = memory.load();
        assert_eq!(state.turns.len(), 1);
        assert_eq!(state.turns[0].content, "one");
        assert_eq!(state.last_finalized_turn_index, 1);
        assert_eq!(state.compressed_summary, "kept summary");
        assert_eq!(state.compressed_turn_count, 2);
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(memory.state_path()).unwrap()).unwrap();
        assert_eq!(on_disk["last_finalized_turn_index"], 1);
        assert_eq!(on_disk["turns"].as_array().unwrap().len(), 1);

        assert_eq!(memory.truncate_turns_from(1).unwrap(), 0);
        assert_eq!(memory.truncate_turns_from(9).unwrap(), 0);
        assert_eq!(memory.load().turns.len(), 1);
    }
}
