//! Streaming journal and orphan recovery, ported from v1
//! `core/memory/conversation/streaming_journal.py`.
//!
//! File layout:
//! - default thread: `{anima_dir}/shortterm/streaming_journal_{session_type}.jsonl`
//! - named thread: `{anima_dir}/shortterm/{session_type}/{thread_id}/streaming_journal.jsonl`
//!
//! Events are compact JSONL (`json.dumps(..., ensure_ascii=False,
//! separators=(",", ":"))`) with `"ts"` appended as the last key.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value};

use crate::rt::state::now_local;

pub const FLUSH_INTERVAL_SEC: f64 = 1.0;
pub const FLUSH_SIZE_CHARS: usize = 500;
pub const ORPHAN_SESSION_TYPES: [&str; 5] = ["chat", "heartbeat", "task", "task_exec", "inbox"];

pub type Clock = Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>;

/// Data recovered from an orphaned streaming journal (v1 `JournalRecovery`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JournalRecovery {
    pub trigger: String,
    pub from_person: String,
    pub session_id: String,
    pub started_at: String,
    pub recovered_text: String,
    pub tool_calls: Vec<Map<String, Value>>,
    pub last_event_at: String,
    pub is_complete: bool,
}

impl JournalRecovery {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("trigger".into(), Value::String(self.trigger.clone()));
        map.insert(
            "from_person".into(),
            Value::String(self.from_person.clone()),
        );
        map.insert("session_id".into(), Value::String(self.session_id.clone()));
        map.insert("started_at".into(), Value::String(self.started_at.clone()));
        map.insert(
            "recovered_text".into(),
            Value::String(self.recovered_text.clone()),
        );
        map.insert(
            "tool_calls".into(),
            Value::Array(self.tool_calls.iter().cloned().map(Value::Object).collect()),
        );
        map.insert(
            "last_event_at".into(),
            Value::String(self.last_event_at.clone()),
        );
        map.insert("is_complete".into(), Value::Bool(self.is_complete));
        Value::Object(map)
    }
}

/// One recovered orphan returned by [`recover_orphans`].
#[derive(Debug, Clone)]
pub struct OrphanRecovery {
    pub session_type: String,
    pub thread_id: String,
    pub recovery: JournalRecovery,
    pub episode_path: Option<PathBuf>,
}

fn iso_seconds(dt: &DateTime<FixedOffset>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    value.chars().take(max).collect()
}

fn journal_path_for(anima_dir: &Path, session_type: &str, thread_id: &str) -> PathBuf {
    let shortterm_dir = anima_dir.join("shortterm");
    if thread_id == "default" {
        shortterm_dir.join(format!("streaming_journal_{session_type}.jsonl"))
    } else {
        shortterm_dir
            .join(session_type)
            .join(thread_id)
            .join("streaming_journal.jsonl")
    }
}

fn dense_json(value: &Value) -> Result<String> {
    serde_json::to_string(value).context("serialize journal event")
}

fn entry_string(entry: &Map<String, Value>, key: &str) -> String {
    entry
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn entry_nonempty_string(entry: &Map<String, Value>, key: &str) -> Option<String> {
    entry
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

pub struct StreamingJournal {
    anima_dir: PathBuf,
    session_type: String,
    thread_id: String,
    journal_path: PathBuf,
    fd: Option<File>,
    buffer: String,
    last_flush: Instant,
    finalized: bool,
    clock: Clock,
}

impl StreamingJournal {
    pub fn new(
        anima_dir: impl AsRef<Path>,
        session_type: impl Into<String>,
        thread_id: impl Into<String>,
    ) -> Self {
        Self::with_clock_arc(anima_dir, session_type, thread_id, Arc::new(now_local))
    }

    pub fn chat(anima_dir: impl AsRef<Path>) -> Self {
        Self::new(anima_dir, "chat", "default")
    }

    pub fn with_clock<F>(
        anima_dir: impl AsRef<Path>,
        session_type: impl Into<String>,
        thread_id: impl Into<String>,
        clock: F,
    ) -> Self
    where
        F: Fn() -> DateTime<FixedOffset> + Send + Sync + 'static,
    {
        Self::with_clock_arc(anima_dir, session_type, thread_id, Arc::new(clock))
    }

    pub fn with_clock_arc(
        anima_dir: impl AsRef<Path>,
        session_type: impl Into<String>,
        thread_id: impl Into<String>,
        clock: Clock,
    ) -> Self {
        let anima_dir = anima_dir.as_ref().to_path_buf();
        let session_type = session_type.into();
        let thread_id = thread_id.into();
        let journal_path = journal_path_for(&anima_dir, &session_type, &thread_id);
        Self {
            anima_dir,
            session_type,
            thread_id,
            journal_path,
            fd: None,
            buffer: String::new(),
            last_flush: Instant::now(),
            finalized: false,
            clock,
        }
    }

    pub fn journal_path(&self) -> &Path {
        &self.journal_path
    }

    pub fn anima_dir(&self) -> &Path {
        &self.anima_dir
    }

    pub fn session_type(&self) -> &str {
        &self.session_type
    }

    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    /// Open the journal and write the `start` event. If an orphan already
    /// exists at this path it is recovered first and persisted to an episode
    /// file when it has text, then the journal is truncated (v1 `open`).
    pub fn open(&mut self, trigger: &str, from_person: &str, session_id: &str) -> Result<()> {
        if let Some(parent) = self.journal_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create journal dir {}", parent.display()))?;
        }
        if self.journal_path.exists()
            && let Some(recovery) =
                Self::recover(&self.anima_dir, &self.session_type, &self.thread_id)?
            && !recovery.recovered_text.is_empty()
        {
            let now = (self.clock)();
            // v1 catches persistence errors and still opens the journal.
            let _ = persist_recovery_at(&self.anima_dir, &recovery, now);
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.journal_path)
            .with_context(|| format!("open journal {}", self.journal_path.display()))?;
        self.fd = Some(file);
        self.buffer.clear();
        self.last_flush = Instant::now();
        self.finalized = false;

        let mut event = Map::new();
        event.insert("ev".into(), Value::String("start".into()));
        event.insert("trigger".into(), Value::String(trigger.to_string()));
        event.insert("from".into(), Value::String(from_person.to_string()));
        event.insert("session_id".into(), Value::String(session_id.to_string()));
        self.write_event(event)
    }

    /// Append a text fragment, buffered like v1 `write_text`.
    pub fn write_text(&mut self, text: &str) -> Result<()> {
        if self.fd.is_none() || self.finalized {
            return Ok(());
        }
        self.buffer.push_str(text);
        if self.buffer.chars().count() >= FLUSH_SIZE_CHARS
            || self.last_flush.elapsed().as_secs_f64() >= FLUSH_INTERVAL_SEC
        {
            self.flush_buffer()?;
        }
        Ok(())
    }

    pub fn write_tool_start(
        &mut self,
        tool: &str,
        args_summary: &str,
        tool_id: &str,
    ) -> Result<()> {
        if self.fd.is_none() || self.finalized {
            return Ok(());
        }
        self.flush_buffer()?;
        let mut event = Map::new();
        event.insert("ev".into(), Value::String("tool_start".into()));
        event.insert("tool".into(), Value::String(tool.to_string()));
        event.insert(
            "args_summary".into(),
            Value::String(truncate_chars(args_summary, 200)),
        );
        if !tool_id.is_empty() {
            event.insert("tool_id".into(), Value::String(tool_id.to_string()));
        }
        self.write_event(event)
    }

    pub fn write_tool_end(
        &mut self,
        tool: &str,
        result_summary: &str,
        tool_id: &str,
    ) -> Result<()> {
        if self.fd.is_none() || self.finalized {
            return Ok(());
        }
        self.flush_buffer()?;
        let mut event = Map::new();
        event.insert("ev".into(), Value::String("tool_end".into()));
        event.insert("tool".into(), Value::String(tool.to_string()));
        event.insert(
            "result_summary".into(),
            Value::String(truncate_chars(result_summary, 200)),
        );
        if !tool_id.is_empty() {
            event.insert("tool_id".into(), Value::String(tool_id.to_string()));
        }
        self.write_event(event)
    }

    /// Write the `done` event, close the file and delete the journal.
    pub fn finalize(&mut self, summary: &str) -> Result<()> {
        if self.fd.is_none() || self.finalized {
            return Ok(());
        }
        self.flush_buffer()?;
        let mut event = Map::new();
        event.insert("ev".into(), Value::String("done".into()));
        event.insert(
            "summary".into(),
            Value::String(truncate_chars(summary, 500)),
        );
        self.write_event(event)?;
        #[cfg(test)]
        if let Ok(contents) = fs::read_to_string(&self.journal_path) {
            capture::push_finalized(contents);
        }
        self.finalized = true;
        self.close_fd();
        match fs::remove_file(&self.journal_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("delete journal {}", self.journal_path.display()));
            }
        }
        Ok(())
    }

    /// Close the file without deleting it, flushing buffered text first.
    pub fn close(&mut self) -> Result<()> {
        if self.finalized {
            return Ok(());
        }
        if self.fd.is_some() && !self.buffer.is_empty() {
            // v1 catches flush errors on close.
            let _ = self.flush_buffer();
        }
        self.close_fd();
        Ok(())
    }

    pub fn persist_recovery(&self, recovery: &JournalRecovery) -> Result<PathBuf> {
        persist_recovery_at(&self.anima_dir, recovery, (self.clock)())
    }

    /// Check whether an orphaned journal exists (v1 `has_orphan`).
    pub fn has_orphan(anima_dir: &Path, session_type: &str) -> bool {
        let shortterm_dir = anima_dir.join("shortterm");
        if shortterm_dir
            .join(format!("streaming_journal_{session_type}.jsonl"))
            .exists()
        {
            return true;
        }
        if session_type == "chat" && shortterm_dir.join("streaming_journal.jsonl").exists() {
            return true;
        }
        let thread_dir = shortterm_dir.join(session_type);
        if thread_dir.is_dir() && !find_journal_files(&thread_dir).is_empty() {
            return true;
        }
        false
    }

    /// Read an orphaned journal without deleting it (v1 `recover`).
    pub fn recover(
        anima_dir: &Path,
        session_type: &str,
        thread_id: &str,
    ) -> Result<Option<JournalRecovery>> {
        let path = journal_path_for(anima_dir, session_type, thread_id);
        if thread_id == "default" && !path.exists() && session_type == "chat" {
            let legacy = anima_dir.join("shortterm").join("streaming_journal.jsonl");
            if legacy.exists() {
                fs::rename(&legacy, &path).with_context(|| {
                    format!(
                        "migrate legacy journal {} -> {}",
                        legacy.display(),
                        path.display()
                    )
                })?;
            }
        }
        if !path.exists() {
            return Ok(None);
        }
        let raw = match fs::read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => return Ok(None),
        };

        let mut trigger = String::new();
        let mut from_person = String::new();
        let mut session_id = String::new();
        let mut started_at = String::new();
        let mut last_event_at = String::new();
        let mut text_parts: Vec<String> = Vec::new();
        let mut tool_calls: Vec<Map<String, Value>> = Vec::new();
        let mut is_complete = false;

        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let parsed: Value = match serde_json::from_str(line) {
                Ok(value) => value,
                Err(_) => continue,
            };
            let entry = match parsed.as_object() {
                Some(map) => map,
                None => continue,
            };
            let ev = entry_string(entry, "ev");
            let ts = entry_string(entry, "ts");
            if !ts.is_empty() {
                last_event_at = ts.clone();
            }
            match ev.as_str() {
                "start" => {
                    trigger = entry_string(entry, "trigger");
                    from_person = entry_string(entry, "from");
                    session_id = entry_string(entry, "session_id");
                    started_at = ts;
                }
                "text" => text_parts.push(entry_string(entry, "t")),
                "tool_start" => {
                    let mut tc_entry = Map::new();
                    tc_entry.insert("tool".into(), Value::String(entry_string(entry, "tool")));
                    tc_entry.insert(
                        "args_summary".into(),
                        Value::String(entry_string(entry, "args_summary")),
                    );
                    tc_entry.insert("status".into(), Value::String("started".into()));
                    if let Some(tool_id) = entry_nonempty_string(entry, "tool_id") {
                        tc_entry.insert("tool_id".into(), Value::String(tool_id));
                    }
                    tool_calls.push(tc_entry);
                }
                "tool_end" => {
                    let tool_name = entry_string(entry, "tool");
                    let end_tool_id = entry_string(entry, "tool_id");
                    let result_summary = entry_string(entry, "result_summary");
                    let mut matched = false;
                    if !end_tool_id.is_empty() {
                        for tc in tool_calls.iter_mut().rev() {
                            let has_id = tc.get("tool_id").and_then(Value::as_str)
                                == Some(end_tool_id.as_str());
                            let started =
                                tc.get("status").and_then(Value::as_str) == Some("started");
                            if has_id && started {
                                tc.insert("status".into(), Value::String("completed".into()));
                                tc.insert(
                                    "result_summary".into(),
                                    Value::String(result_summary.clone()),
                                );
                                matched = true;
                                break;
                            }
                        }
                    }
                    if !matched {
                        for tc in tool_calls.iter_mut().rev() {
                            let same_name =
                                tc.get("tool").and_then(Value::as_str) == Some(tool_name.as_str());
                            let started =
                                tc.get("status").and_then(Value::as_str) == Some("started");
                            if same_name && started {
                                tc.insert("status".into(), Value::String("completed".into()));
                                tc.insert(
                                    "result_summary".into(),
                                    Value::String(result_summary.clone()),
                                );
                                matched = true;
                                break;
                            }
                        }
                    }
                    if !matched {
                        let mut tc_entry = Map::new();
                        tc_entry.insert("tool".into(), Value::String(tool_name));
                        tc_entry.insert("result_summary".into(), Value::String(result_summary));
                        tc_entry.insert("status".into(), Value::String("completed".into()));
                        if !end_tool_id.is_empty() {
                            tc_entry.insert("tool_id".into(), Value::String(end_tool_id));
                        }
                        tool_calls.push(tc_entry);
                    }
                }
                "done" => is_complete = true,
                _ => {}
            }
        }

        Ok(Some(JournalRecovery {
            trigger,
            from_person,
            session_id,
            started_at,
            recovered_text: text_parts.concat(),
            tool_calls,
            last_event_at,
            is_complete,
        }))
    }

    /// Delete the journal after its recovery has been persisted.
    pub fn confirm_recovery(anima_dir: &Path, session_type: &str, thread_id: &str) -> Result<()> {
        let path = journal_path_for(anima_dir, session_type, thread_id);
        remove_if_exists(&path)?;
        if session_type == "chat" && thread_id == "default" {
            let legacy = anima_dir.join("shortterm").join("streaming_journal.jsonl");
            remove_if_exists(&legacy)?;
        }
        Ok(())
    }

    /// List thread ids that have orphaned journals (v1
    /// `list_orphan_thread_ids`).
    pub fn list_orphan_thread_ids(anima_dir: &Path, session_type: &str) -> Vec<String> {
        let shortterm_dir = anima_dir.join("shortterm");
        let mut result: Vec<String> = Vec::new();
        if shortterm_dir
            .join(format!("streaming_journal_{session_type}.jsonl"))
            .exists()
        {
            result.push("default".to_string());
        }
        if session_type == "chat"
            && shortterm_dir.join("streaming_journal.jsonl").exists()
            && !result.iter().any(|id| id == "default")
        {
            result.push("default".to_string());
        }
        let thread_dir = shortterm_dir.join(session_type);
        if thread_dir.is_dir() {
            let mut files = find_journal_files(&thread_dir);
            files.sort();
            for journal in files {
                if let Some(parent) = journal.parent() {
                    let tid = parent
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if tid != session_type {
                        result.push(tid);
                    }
                }
            }
        }
        result
    }

    fn write_event(&mut self, mut event: Map<String, Value>) -> Result<()> {
        let Some(file) = self.fd.as_mut() else {
            return Ok(());
        };
        let ts = iso_seconds(&(self.clock)());
        event.insert("ts".into(), Value::String(ts));
        let line = dense_json(&Value::Object(event))?;
        file.write_all(line.as_bytes())
            .context("write journal event")?;
        file.write_all(b"\n").context("write journal newline")?;
        file.flush().context("flush journal")?;
        let _ = file.sync_all();
        Ok(())
    }

    fn flush_buffer(&mut self) -> Result<()> {
        if self.buffer.is_empty() || self.fd.is_none() {
            return Ok(());
        }
        let text = std::mem::take(&mut self.buffer);
        let mut event = Map::new();
        event.insert("ev".into(), Value::String("text".into()));
        event.insert("t".into(), Value::String(text));
        let result = self.write_event(event);
        self.last_flush = Instant::now();
        result
    }

    fn close_fd(&mut self) {
        let _ = self.fd.take();
    }
}

/// Test-only capture of finalized journal files (the file is deleted by
/// `finalize`), used by differential golden tests to compare transcript bytes.
#[cfg(test)]
pub(crate) mod capture {
    use std::cell::RefCell;

    thread_local! {
        static FINALIZED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn push_finalized(contents: String) {
        FINALIZED.with(|slot| slot.borrow_mut().push(contents));
    }

    pub(crate) fn take_finalized() -> Vec<String> {
        FINALIZED.with(|slot| std::mem::take(&mut *slot.borrow_mut()))
    }
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("delete {}", path.display())),
    }
}

fn find_journal_files(dir: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return result;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            result.extend(find_journal_files(&path));
        } else if path.file_name().and_then(|name| name.to_str()) == Some("streaming_journal.jsonl")
        {
            result.push(path);
        }
    }
    result
}

/// Write an orphan recovery episode file
/// `episodes/{date}_recovered-{hhmmss}.md` (v1 `_persist_recovery`).
pub fn persist_recovery_at(
    anima_dir: &Path,
    recovery: &JournalRecovery,
    now: DateTime<FixedOffset>,
) -> Result<PathBuf> {
    let episodes_dir = anima_dir.join("episodes");
    fs::create_dir_all(&episodes_dir)
        .with_context(|| format!("create episodes dir {}", episodes_dir.display()))?;
    let date = now.format("%Y-%m-%d").to_string();
    let hhmmss = now.format("%H%M%S").to_string();
    let recovery_file = episodes_dir.join(format!("{date}_recovered-{hhmmss}.md"));
    let complete = if recovery.is_complete {
        "True"
    } else {
        "False"
    };
    let content_lines = [
        format!("# Recovered Streaming Journal ({})", recovery.trigger),
        format!("- from: {}", recovery.from_person),
        format!("- session_id: {}", recovery.session_id),
        format!("- started_at: {}", recovery.started_at),
        format!("- last_event_at: {}", recovery.last_event_at),
        format!("- complete: {complete}"),
        String::new(),
        "## Recovered Text".to_string(),
        String::new(),
        recovery.recovered_text.clone(),
    ];
    let content = content_lines.join("\n");
    fs::write(&recovery_file, content.as_bytes())
        .with_context(|| format!("write recovery episode {}", recovery_file.display()))?;
    Ok(recovery_file)
}

/// Server start-up helper: recover every orphan journal under `anima_dir`
/// across the v1 session types, persist non-empty recoveries to episode files
/// and confirm (delete) the journals. Returns the recovered entries in v1
/// session-type / thread order.
pub fn recover_orphans(anima_dir: &Path) -> Result<Vec<OrphanRecovery>> {
    recover_orphans_at(anima_dir, now_local())
}

pub fn recover_orphans_at(
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
) -> Result<Vec<OrphanRecovery>> {
    let mut results = Vec::new();
    for session_type in ORPHAN_SESSION_TYPES {
        let thread_ids = StreamingJournal::list_orphan_thread_ids(anima_dir, session_type);
        for thread_id in thread_ids {
            let Some(recovery) = StreamingJournal::recover(anima_dir, session_type, &thread_id)?
            else {
                continue;
            };
            let episode_path = if recovery.recovered_text.is_empty() {
                None
            } else {
                Some(persist_recovery_at(anima_dir, &recovery, now)?)
            };
            StreamingJournal::confirm_recovery(anima_dir, session_type, &thread_id)?;
            results.push(OrphanRecovery {
                session_type: session_type.to_string(),
                thread_id,
                recovery,
                episode_path,
            });
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn fixed_now() -> DateTime<FixedOffset> {
        FixedOffset::east_opt(9 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 7, 21, 9, 30, 15)
            .unwrap()
    }

    fn journal(dir: &Path, session_type: &str, thread_id: &str) -> StreamingJournal {
        StreamingJournal::with_clock(dir, session_type, thread_id, fixed_now)
    }

    #[test]
    fn paths_match_v1_default_thread_and_named_thread() {
        let base = Path::new("/tmp/anima");
        let j = journal(base, "chat", "default");
        assert_eq!(
            j.journal_path(),
            base.join("shortterm/streaming_journal_chat.jsonl")
        );
        let t = journal(base, "chat", "thr-1");
        assert_eq!(
            t.journal_path(),
            base.join("shortterm/chat/thr-1/streaming_journal.jsonl")
        );
    }

    #[test]
    fn full_lifecycle_writes_events_and_deletes_journal() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(dir.path(), "chat", "default");
        j.open("chat", "user", "sess-1").unwrap();
        j.write_text("hello ").unwrap();
        j.write_tool_start("web_search", "q=test", "tool-1")
            .unwrap();
        j.write_tool_end("web_search", "ok", "tool-1").unwrap();
        j.finalize(&"x".repeat(600)).unwrap();
        assert!(!j.journal_path().exists());
        assert!(!StreamingJournal::has_orphan(dir.path(), "chat"));
        assert!(
            StreamingJournal::recover(dir.path(), "chat", "default")
                .unwrap()
                .is_none()
        );
        j.close().unwrap();
    }

    #[test]
    fn interrupted_journal_recovers_tools_text_and_persists_episode() {
        let dir = tempfile::tempdir().unwrap();
        let mut j = journal(dir.path(), "chat", "thr-7");
        j.open("message:bob", "bob", "sess-2").unwrap();
        j.write_text("partial ").unwrap();
        j.write_tool_start("read", "path=a", "t1").unwrap();
        j.write_tool_end("read", "found", "t1").unwrap();
        j.write_tool_start("write", "path=b", "t2").unwrap();
        j.write_tool_end("write", "done", "t2").unwrap();
        j.write_text("tail").unwrap();
        j.close().unwrap();

        assert!(StreamingJournal::has_orphan(dir.path(), "chat"));
        assert_eq!(
            StreamingJournal::list_orphan_thread_ids(dir.path(), "chat"),
            vec!["thr-7".to_string()]
        );
        let recovery = StreamingJournal::recover(dir.path(), "chat", "thr-7")
            .unwrap()
            .unwrap();
        assert_eq!(recovery.recovered_text, "partial tail");
        assert_eq!(recovery.tool_calls.len(), 2);
        assert_eq!(
            recovery.tool_calls[0].get("status").and_then(Value::as_str),
            Some("completed")
        );
        let path = j.persist_recovery(&recovery).unwrap();
        assert_eq!(
            path,
            dir.path().join("episodes/2026-07-21_recovered-093015.md")
        );
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("- complete: False"));
        assert!(content.contains("partial tail"));
        assert!(!content.ends_with('\n'));
        let value = recovery.to_value();
        assert_eq!(value["recovered_text"], json!("partial tail"));
        StreamingJournal::confirm_recovery(dir.path(), "chat", "thr-7").unwrap();
        assert!(!j.journal_path().exists());
    }

    #[test]
    fn recovery_handles_corrupted_lines_missing_tool_end_and_done() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shortterm/streaming_journal_chat.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lines = [
            r#"{"ev":"start","trigger":"chat","from":"u","session_id":"s","ts":"2026-02-17T12:00:00+09:00"}"#,
            r#"{"ev":"text","t":"a","ts":"2026-02-17T12:00:01+09:00"}"#,
            r#"{"ev":"text","t":"broken"#,
            r#"not-json"#,
            r#"{"ev":"tool_end","tool":"orphan","result_summary":"done","ts":"2026-02-17T12:00:02+09:00"}"#,
            r#"{"ev":"text","t":"b","ts":"2026-02-17T12:00:03+09:00"}"#,
            r#"{"ev":"done","summary":"ok","ts":"2026-02-17T12:00:04+09:00"}"#,
        ];
        fs::write(&path, lines.join("\n") + "\n").unwrap();
        let recovery = StreamingJournal::recover(dir.path(), "chat", "default")
            .unwrap()
            .unwrap();
        assert_eq!(recovery.recovered_text, "ab");
        assert!(recovery.is_complete);
        assert_eq!(recovery.last_event_at, "2026-02-17T12:00:04+09:00");
        assert_eq!(recovery.tool_calls.len(), 1);
        assert_eq!(
            recovery.tool_calls[0].get("tool").and_then(Value::as_str),
            Some("orphan")
        );
        assert_eq!(
            recovery.tool_calls[0].get("status").and_then(Value::as_str),
            Some("completed")
        );
    }

    #[test]
    fn open_recovers_orphan_and_legacy_default_journal_migrates() {
        let dir = tempfile::tempdir().unwrap();
        let shortterm = dir.path().join("shortterm");
        fs::create_dir_all(&shortterm).unwrap();
        fs::write(
            shortterm.join("streaming_journal.jsonl"),
            "{\"ev\":\"start\",\"trigger\":\"chat\",\"from\":\"u\",\"session_id\":\"s\",\"ts\":\"t1\"}\n{\"ev\":\"text\",\"t\":\"legacy\",\"ts\":\"t2\"}\n",
        )
        .unwrap();
        assert!(StreamingJournal::has_orphan(dir.path(), "chat"));
        let recovery = StreamingJournal::recover(dir.path(), "chat", "default")
            .unwrap()
            .unwrap();
        assert_eq!(recovery.recovered_text, "legacy");
        assert!(shortterm.join("streaming_journal_chat.jsonl").exists());

        let mut j = journal(dir.path(), "chat", "default");
        j.open("next", "", "s3").unwrap();
        j.close().unwrap();
        assert!(
            dir.path()
                .join("episodes/2026-07-21_recovered-093015.md")
                .exists()
        );
        let raw = fs::read_to_string(j.journal_path()).unwrap();
        assert!(raw.contains("{\"ev\":\"start\",\"trigger\":\"next\",\"from\":\"\",\"session_id\":\"s3\",\"ts\":\"2026-07-21T09:30:15+09:00\"}"));
    }

    #[test]
    fn recover_orphans_scans_session_types_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut chat = journal(dir.path(), "chat", "default");
        chat.open("chat", "u", "s1").unwrap();
        chat.write_text("chat text").unwrap();
        chat.close().unwrap();
        let mut hb = journal(dir.path(), "heartbeat", "default");
        hb.open("heartbeat", "", "s2").unwrap();
        hb.close().unwrap();

        let recovered = recover_orphans_at(dir.path(), fixed_now()).unwrap();
        assert_eq!(recovered.len(), 2);
        assert_eq!(recovered[0].session_type, "chat");
        assert!(recovered[0].episode_path.is_some());
        assert_eq!(recovered[1].session_type, "heartbeat");
        assert!(recovered[1].episode_path.is_none());
        assert!(!StreamingJournal::has_orphan(dir.path(), "chat"));
        assert!(!StreamingJournal::has_orphan(dir.path(), "heartbeat"));
    }

    #[test]
    fn public_constructors_accessors_and_recover_orphans_wrapper_work() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas/hana");
        let plain = StreamingJournal::new(&anima, "chat", "default");
        assert_eq!(plain.anima_dir(), anima.as_path());
        assert_eq!(plain.session_type(), "chat");
        assert_eq!(plain.thread_id(), "default");
        let chat = StreamingJournal::chat(&anima);
        assert_eq!(chat.session_type(), "chat");
        assert_eq!(chat.thread_id(), "default");

        let clock: Clock = std::sync::Arc::new(fixed_now);
        let mut j = StreamingJournal::with_clock_arc(&anima, "chat", "default", clock);
        j.open("chat", "u", "s").unwrap();
        j.write_text("wrapper text").unwrap();
        j.close().unwrap();

        let recovered = recover_orphans(&anima).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].recovery.recovered_text, "wrapper text");
        assert!(recovered[0].episode_path.as_ref().unwrap().exists());
        assert!(!StreamingJournal::has_orphan(&anima, "chat"));

        assert_eq!(FLUSH_INTERVAL_SEC, 1.0);
        assert_eq!(FLUSH_SIZE_CHARS, 500);
        assert_eq!(
            ORPHAN_SESSION_TYPES,
            ["chat", "heartbeat", "task", "task_exec", "inbox"]
        );
    }
}
