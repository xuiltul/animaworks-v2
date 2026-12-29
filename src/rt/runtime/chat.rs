//! One chat message, streamed (v1 `core/anima/messaging.py` `process_message_stream`,
//! `process_message`, and `process_greet`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::assets::t;
use crate::rt::chat_rewinds;
use crate::rt::comms::attachments::collect_outbound_files;
use crate::rt::config::ModelConfig;
use crate::rt::engine::MessageInjector;
use crate::rt::engine::litellm::shortterm::ShortTermMemory;
use crate::rt::internal_auth::InternalAuth;
use crate::rt::memory::conversation::HelperLlm;
use crate::rt::memory::conversation::memory::ConversationMemory;
use crate::rt::memory::conversation::models::{MAX_STORED_CONTENT_CHARS, ToolRecord};
use crate::rt::memory::conversation::prompt;
use crate::rt::runtime::chat_media::{
    extract_image_artifacts_from_tool_records, normalize_user_facing_response_text,
    resolve_local_image_paths,
};
use crate::rt::runtime::cycle::{
    CycleDeps, CycleResult, CycleSpec, cycle_fallback_context, load_cycle_config,
};
use crate::rt::runtime::fallback;
use crate::rt::runtime::idle_compaction;
use crate::rt::goals::model::TurnUsage;
use crate::rt::runtime::journal::StreamingJournal;
use crate::rt::runtime::lanes::{LaneCtx, RunCycleFn};
use crate::rt::runtime::session_hooks;
use crate::rt::state::{append_jsonl_locked, format_iso};
use crate::rt::triggers::trust::{ORIGIN_HUMAN, ORIGIN_SYSTEM};

const MAX_THREAD_LOCKS: usize = 20;
/// v1 `_CHAT_STEER_TIMEOUT` / `_CHAT_STEER_EXPIRY_MARGIN`.
const CHAT_STEER_TIMEOUT: Duration = Duration::from_secs(30);
const CHAT_STEER_EXPIRY_MARGIN: Duration = Duration::from_secs(5);

/// Builds the cycle dependencies of one chat run (tests inject fakes; production uses
/// [`CycleDeps::production`]).
pub(crate) type ChatDepsFn = Arc<dyn Fn() -> CycleDeps + Send + Sync>;

/// Per-anima chat state v1 keeps on the DigitalAnima object: per-thread locks, per-thread
/// interrupt flags, the active conversation per thread, the agent session lock shared with
/// the other lanes. The runtime creates one per anima and keeps it for the process lifetime.
pub struct AnimaChat {
    thread_locks: Mutex<ThreadLockMap>,
    interrupt_events: std::sync::Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Per-run interrupt flags, registered before a run waits for the thread lock so an
    /// interrupt arriving during the wait is not lost when `start_active` clears the legacy flag.
    run_flags: std::sync::Mutex<HashMap<String, Vec<Arc<AtomicBool>>>>,
    /// Execution mode of the chat run currently active on a thread (for steer `unsupported`).
    active_modes: std::sync::Mutex<HashMap<String, String>>,
    /// Threads whose chat run currently holds the thread lock. v1's supervisor sees active
    /// chat jobs, not heartbeat/inbox/task cycles, when `interrupt_chat` filters by thread.
    active_threads: std::sync::Mutex<HashSet<String>>,
    active_conversations: Mutex<HashMap<String, Arc<ConversationMemory>>>,
    /// Active Mode S streaming chat steering handles per thread.
    active_steer: Mutex<HashMap<String, Arc<ActiveChatSteer>>>,
    /// v1 `_status_slots` / `_task_slots` (``digital_anima.py`` 642-665). Rust has no
    /// background-worker registry or status route consumers yet; the maps preserve v1's
    /// insertion order so conversation slots take priority as in v1.
    status_slots: std::sync::Mutex<IndexMap<String, String>>,
    task_slots: std::sync::Mutex<IndexMap<String, String>>,
}

/// Restores one conversation slot pair when a chat/greet run ends (v1 `finally`).
struct StatusSlotGuard<'a> {
    chat: &'a AnimaChat,
    key: String,
    status: String,
    task: String,
}

impl Drop for StatusSlotGuard<'_> {
    fn drop(&mut self) {
        self.chat.set_slot_pair(&self.key, &self.status, &self.task);
    }
}

/// Marks one thread active for the duration of its chat run, including error paths.
struct ActiveThreadGuard<'a> {
    chat: &'a AnimaChat,
    thread_id: String,
}

impl Drop for ActiveThreadGuard<'_> {
    fn drop(&mut self) {
        self.chat
            .active_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.thread_id);
    }
}

/// Removes one run's fresh interrupt flag even on early returns or errors.
struct RunFlagGuard<'a> {
    chat: &'a AnimaChat,
    thread_id: String,
    flag: Arc<AtomicBool>,
}

impl Drop for RunFlagGuard<'_> {
    fn drop(&mut self) {
        self.chat.remove_run_flag(&self.thread_id, &self.flag);
    }
}

/// Removes a thread's active mode entry when its chat run ends.
struct ActiveModeGuard<'a> {
    chat: &'a AnimaChat,
    thread_id: String,
}

impl Drop for ActiveModeGuard<'_> {
    fn drop(&mut self) {
        self.chat
            .active_modes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.thread_id);
    }
}

/// v1 `_chat_keepalive_interval()` (`core/runtime/task_runner_supervisor.py` 70-82), read for
/// every chat: the config value, 30 s when unreadable or not positive.
fn chat_tuning(data_dir: &Path) -> Duration {
    let config = crate::rt::config::load_config(Some(data_dir)).ok();
    let keepalive_secs = config
        .as_ref()
        .map(|config| config.server.keepalive_interval)
        .unwrap_or(30);
    let keepalive_secs = if keepalive_secs <= 0 {
        30
    } else {
        keepalive_secs
    };
    Duration::from_secs(keepalive_secs as u64)
}

struct QuietKeepaliveGuard(tokio::task::AbortHandle);

impl Drop for QuietKeepaliveGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Wrap an acquisition future so a queued chat emits v1 supervisor queued keepalives
/// (`{"type":"keepalive","elapsed_s":...,"queued":true}`) every interval until it completes.
async fn wait_with_queued_keepalive<F: std::future::Future>(
    tx: &tokio::sync::mpsc::Sender<Value>,
    interval: Duration,
    started: Instant,
    future: F,
) -> F::Output {
    tokio::pin!(future);
    loop {
        tokio::select! {
            output = &mut future => return output,
            _ = tokio::time::sleep(interval) => {
                let elapsed = round_tenth(started.elapsed().as_secs_f64());
                let _ = tx
                    .send(json!({
                        "type": "keepalive",
                        "elapsed_s": elapsed,
                        "queued": true,
                    }))
                    .await;
            }
        }
    }
}

fn round_tenth(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn touch_last_chunk(last_chunk: &Arc<std::sync::Mutex<Instant>>) {
    *last_chunk.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
}

type SteerSubscribers =
    Arc<std::sync::Mutex<Vec<tokio::sync::mpsc::UnboundedSender<Option<Value>>>>>;

fn broadcast_steer_chunk(subscribers: &SteerSubscribers, chunk: &Value) {
    let targets = subscribers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    for target in targets {
        let _ = target.send(Some(chunk.clone()));
    }
}

fn finish_steer_subscribers(subscribers: &SteerSubscribers) {
    let targets: Vec<_> = subscribers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect();
    for target in targets {
        let _ = target.send(None);
    }
}

/// Active chat state needed by a second message arriving on the same thread while a Mode S
/// stream runs (v1 `_inject_chat_message` + supervisor `_try_inject_active_chat`).
fn decode_lenient_image_b64(data: &str) -> Option<Vec<u8>> {
    let filtered: String = data
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/' || *c == '=')
        .collect();
    let data_part = filtered.trim_end_matches('=');
    let provided_padding = filtered.len() - data_part.len();
    let rem = data_part.len() % 4;
    if rem == 1 {
        return None;
    }
    let required_padding = if rem == 0 { 0 } else { 4 - rem };
    if provided_padding < required_padding {
        return None;
    }
    let mut normalized = data_part.to_string();
    normalized.push_str(&"=".repeat(required_padding));
    base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        normalized.as_bytes(),
    )
    .ok()
}

struct ActiveChatSteer {
    injector: Arc<MessageInjector>,
    inject_lock: Mutex<()>,
    conversation: Arc<ConversationMemory>,
    subscribers: SteerSubscribers,
    activity: ActivityLogger,
    anima_dir: PathBuf,
    data_dir: PathBuf,
    clock: Clock,
    chunk_tx: tokio::sync::mpsc::Sender<Value>,
}

impl ActiveChatSteer {
    fn subscribe(
        &self,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<Option<Value>>,
        tokio::sync::mpsc::UnboundedReceiver<Option<Value>>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx.clone());
        (tx, rx)
    }

    fn unsubscribe(&self, target: &tokio::sync::mpsc::UnboundedSender<Option<Value>>) {
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|subscriber| !subscriber.same_channel(target));
    }

    fn finish(&self) {
        finish_steer_subscribers(&self.subscribers);
    }

    async fn inject_message(&self, msg: &ChatMessage) -> bool {
        self.inject_message_inner(msg, false).await.is_some()
    }

    /// Explicit steer accepts images and returns the `message_received` timestamp.
    async fn inject_explicit(&self, msg: &ChatMessage) -> Option<String> {
        self.inject_message_inner(msg, true).await
    }

    async fn inject_message_inner(&self, msg: &ChatMessage, explicit: bool) -> Option<String> {
        let expires_at = Instant::now() + (CHAT_STEER_TIMEOUT - CHAT_STEER_EXPIRY_MARGIN);
        let now = (self.clock)();
        let ts = format_iso(&now);
        let _guard = match tokio::time::timeout(CHAT_STEER_TIMEOUT, self.inject_lock.lock()).await {
            Ok(guard) => guard,
            Err(_) => return None,
        };
        // v1 task_runner 800-850: the runner checks expiry after waiting for inject_lock.
        if Instant::now() >= expires_at {
            return None;
        }
        let mut saved_images = Vec::new();
        if explicit && !msg.images.is_empty() {
            saved_images = self.save_steer_images(&msg.images, &now)?;
        }
        let content = msg.content.clone();
        let mut attachment_list = msg.attachment_paths.clone();
        attachment_list.extend(saved_images.iter().cloned());
        let attachments: Option<Vec<String>> = if attachment_list.is_empty() {
            None
        } else {
            Some(attachment_list)
        };
        let turn =
            self.conversation
                .append_turn_with_handle("human", &content, attachments.clone(), None);
        if self.conversation.asave().await.is_err() {
            self.conversation.remove_turn_matching(&turn);
            let _ = self.conversation.asave().await;
            self.remove_steer_images(&saved_images);
            return None;
        }
        if self
            .injector
            .inject_with(&content, &msg.images, &ts)
            .is_none()
        {
            self.conversation.remove_turn_matching(&turn);
            let _ = self.conversation.asave().await;
            self.remove_steer_images(&saved_images);
            return None;
        }
        // The engine already owns the accepted line; a transcript failure must not
        // report `idle` or drop the steered event for a message that will be answered.
        let _ = self
            .conversation
            .awrite_transcript(
                "human",
                &content,
                &msg.from_person,
                &msg.thread_id,
                attachments.as_deref(),
                None,
            )
            .await;
        log_human_conversation(
            &self.anima_dir,
            &self.data_dir,
            &content,
            &msg.from_person,
            &msg.thread_id,
            &self.clock,
        );
        let mut meta = Map::new();
        meta.insert("from_type".into(), Value::String("human".into()));
        meta.insert("thread_id".into(), Value::String(msg.thread_id.clone()));
        if !msg.files.is_empty() {
            meta.insert("files".into(), Value::Array(msg.files.clone()));
        }
        meta.insert("steer".into(), Value::Bool(true));
        let _ = self.activity.log_at(
            ts.clone(),
            "message_received",
            ActivityFields {
                content: content.clone(),
                summary: truncate_chars(&content, 100),
                from_person: msg.from_person.clone(),
                channel: "chat".to_string(),
                meta,
                origin: ORIGIN_HUMAN.to_string(),
                ..Default::default()
            },
        );
        if let Some(goal_id) = crate::rt::goals::goal_id_from_thread(&msg.thread_id)
            && let Some(anima) = self.anima_dir.file_name().and_then(|n| n.to_str())
        {
            let store = crate::rt::goals::GoalStore::new(&self.data_dir, self.clock.clone());
            let _ = store.mark_human_input(anima, goal_id);
        }
        let _ = self
            .chunk_tx
            .send(json!({"type": "steered", "message": content, "ts": ts}))
            .await;
        Some(ts)
    }

    fn save_steer_images(
        &self,
        images: &[Value],
        now: &DateTime<FixedOffset>,
    ) -> Option<Vec<String>> {
        let dir = self.anima_dir.join("attachments");
        if std::fs::create_dir_all(&dir).is_err() {
            return None;
        }
        let stamp = now.format("%Y%m%d_%H%M%S").to_string();
        let mut paths = Vec::new();
        for (index, image) in images.iter().enumerate() {
            let media_type = image.get("media_type").and_then(Value::as_str).unwrap_or("");
            let data = image.get("data").and_then(Value::as_str).unwrap_or("");
            let ext = match media_type {
                "image/jpeg" => "jpeg",
                "image/png" => "png",
                "image/gif" => "gif",
                "image/webp" => "webp",
                _ => "png",
            };
            let bytes = decode_lenient_image_b64(data)?;
            let filename = format!("{stamp}_{index}.{ext}");
            if std::fs::write(dir.join(&filename), bytes).is_err() {
                self.remove_steer_images(&paths);
                return None;
            }
            paths.push(format!("attachments/{filename}"));
        }
        Some(paths)
    }

    fn remove_steer_images(&self, paths: &[String]) {
        for path in paths {
            let _ = std::fs::remove_file(self.anima_dir.join(path));
        }
    }
}

/// v1 supervisor `_try_inject_active_chat`: if a steerable active streaming chat exists on
/// the thread, subscribe to its stream and inject this message as the next user query.
async fn try_inject_active_chat(
    chat: &AnimaChat,
    msg: &ChatMessage,
    tx: &tokio::sync::mpsc::Sender<Value>,
) -> bool {
    let Some(active) = chat.active_chat_steer(&msg.thread_id).await else {
        return false;
    };
    // v1 rejects injection when the second payload carries images or attachment_paths;
    // those fall through to the existing same-thread interrupt path.
    if !msg.images.is_empty() || !msg.attachment_paths.is_empty() {
        return false;
    }
    let (subscriber, mut rx) = active.subscribe();
    if !active.inject_message(msg).await {
        active.unsubscribe(&subscriber);
        return false;
    }
    while let Some(item) = rx.recv().await {
        match item {
            Some(chunk) => {
                let _ = tx.send(chunk).await;
            }
            None => break,
        }
    }
    active.unsubscribe(&subscriber);
    true
}

#[derive(Default)]
struct ThreadLockMap {
    locks: HashMap<String, Arc<Mutex<()>>>,
    order: Vec<String>,
}

impl AnimaChat {
    pub fn new() -> Self {
        Self {
            thread_locks: Mutex::new(ThreadLockMap::default()),
            interrupt_events: std::sync::Mutex::new(HashMap::new()),
            run_flags: std::sync::Mutex::new(HashMap::new()),
            active_modes: std::sync::Mutex::new(HashMap::new()),
            active_threads: std::sync::Mutex::new(HashSet::new()),
            active_conversations: Mutex::new(HashMap::new()),
            active_steer: Mutex::new(HashMap::new()),
            status_slots: std::sync::Mutex::new(IndexMap::from([
                ("inbox".to_string(), "idle".to_string()),
                ("background".to_string(), "idle".to_string()),
            ])),
            task_slots: std::sync::Mutex::new(IndexMap::from([
                ("inbox".to_string(), String::new()),
                ("background".to_string(), String::new()),
            ])),
        }
    }

    pub(crate) async fn thread_lock(&self, thread_id: &str) -> Arc<Mutex<()>> {
        let mut map = self.thread_locks.lock().await;
        if let Some(lock) = map.locks.get(thread_id) {
            return Arc::clone(lock);
        }
        if map.locks.len() >= MAX_THREAD_LOCKS {
            let mut evict = None;
            for key in &map.order {
                // A lock somebody else already holds a handle to may be locked a moment later.
                if let Some(lock) = map.locks.get(key)
                    && Arc::strong_count(lock) == 1
                    && lock.try_lock().is_ok()
                {
                    // Keep locks whose mutex guard can be acquired? `try_lock` above acquires and
                    // drops immediately when the mutex was idle; the check below mirrors v1's
                    // `locked()` (evict only an idle lock).
                    evict = Some(key.clone());
                    break;
                }
            }
            if let Some(key) = evict {
                map.locks.remove(&key);
                map.order.retain(|k| k != &key);
            }
        }
        let lock = Arc::new(Mutex::new(()));
        map.locks.insert(thread_id.to_string(), Arc::clone(&lock));
        map.order.push(thread_id.to_string());
        lock
    }

    fn interrupt_flag(&self, thread_id: &str) -> Arc<AtomicBool> {
        let mut map = self
            .interrupt_events
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(thread_id.to_string())
                .or_insert_with(|| Arc::new(AtomicBool::new(false))),
        )
    }

    fn existing_interrupt_flag(&self, thread_id: &str) -> Option<Arc<AtomicBool>> {
        self.interrupt_events

            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(thread_id)
            .cloned()
    }

    fn register_run_flag(&self, thread_id: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.run_flags
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(thread_id.to_string())
            .or_default()
            .push(Arc::clone(&flag));
        flag
    }

    fn remove_run_flag(&self, thread_id: &str, flag: &Arc<AtomicBool>) {
        let mut runs = self.run_flags.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flags) = runs.get_mut(thread_id) {
            flags.retain(|candidate| !Arc::ptr_eq(candidate, flag));
            if flags.is_empty() {
                runs.remove(thread_id);
            }
        }
    }

    fn set_active_mode(&self, thread_id: &str, mode: &str) {
        self.active_modes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(thread_id.to_string(), mode.to_string());
    }

    /// Signal the session on `thread_id` (v1 `interrupt(thread_id=...)`).
    pub fn interrupt(&self, thread_id: &str) {
        if let Some(flag) = self.existing_interrupt_flag(thread_id) {
            flag.store(true, Ordering::SeqCst);
        }
        let runs = self.run_flags.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flags) = runs.get(thread_id) {
            for flag in flags {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    /// True while another chat run holds this thread (used by the goal runner to skip
    /// starting a goal turn without injecting into or interrupting a human run).
    pub fn is_thread_busy(&self, thread_id: &str) -> bool {
        let active = self
            .active_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if active.contains(thread_id) {
            return true;
        }
        let runs = self.run_flags.lock().unwrap_or_else(|e| e.into_inner());
        runs.get(thread_id).is_some_and(|flags| !flags.is_empty())
    }

    /// Signal the currently active run on `thread_id` without flagging the caller's own
    /// queued run.
    fn interrupt_excluding(&self, thread_id: &str, exclude: &Arc<AtomicBool>) {
        if let Some(flag) = self.existing_interrupt_flag(thread_id) {
            flag.store(true, Ordering::SeqCst);
        }
        let runs = self.run_flags.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flags) = runs.get(thread_id) {
            for flag in flags {
                if !Arc::ptr_eq(flag, exclude) {
                    flag.store(true, Ordering::SeqCst);
                }
            }
        }
    }

    /// v1 `TaskRunnerSupervisor.interrupt_chat`: signal active chats on `thread_id`, or every
    /// active thread when `None`; returns whether any active chat was signalled.
    pub fn interrupt_active(&self, thread_id: Option<&str>) -> bool {
        let active = self
            .active_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let runs = self.run_flags.lock().unwrap_or_else(|e| e.into_inner());
        let has_run = |id: &str| runs.get(id).is_some_and(|flags| !flags.is_empty());
        let targets: Vec<String> = match thread_id {
            Some(id) if active.contains(id) || has_run(id) => vec![id.to_string()],
            Some(_) => Vec::new(),
            None => {
                let mut targets: HashSet<String> = active.iter().cloned().collect();
                targets.extend(runs.keys().cloned());
                targets.into_iter().collect()
            }
        };
        if targets.is_empty() {
            return false;
        }
        for id in targets {
            if let Some(flag) = self.existing_interrupt_flag(&id) {
                flag.store(true, Ordering::SeqCst);
            }
            if let Some(flags) = runs.get(&id) {
                for flag in flags {
                    flag.store(true, Ordering::SeqCst);
                }
            }
        }
        true
    }

    /// Explicit steer status for the active chat on the message's thread.
    pub async fn steer_message(&self, msg: &ChatMessage) -> Value {
        if validate_thread_id(&msg.thread_id).is_err() {
            return json!({"status": "idle"});
        }
        let active_mode = self
            .active_modes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&msg.thread_id)
            .cloned();
        if let Some(mode) = active_mode
            && mode != "s"
        {
            return json!({"status": "unsupported"});
        }
        let Some(active) = self.active_chat_steer(&msg.thread_id).await else {
            return json!({"status": "idle"});
        };
        match active.inject_explicit(msg).await {
            Some(ts) => json!({"status": "steered", "ts": ts}),
            None => json!({"status": "idle"}),
        }
    }

    /// Mark `thread_id` active and clear its interrupt flag before the run starts. v1 clears
    /// the flag right after acquiring the lock.
    fn start_active(&self, thread_id: &str) -> ActiveThreadGuard<'_> {
        let mut active = self
            .active_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        active.insert(thread_id.to_string());
        self.interrupt_flag(thread_id)
            .store(false, Ordering::SeqCst);
        ActiveThreadGuard {
            chat: self,
            thread_id: thread_id.to_string(),
        }
    }

    fn set_slot_pair(&self, key: &str, status: &str, task: &str) {
        self.status_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), status.to_string());
        self.task_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), task.to_string());
    }

    fn slot_status(&self, key: &str, default: &str) -> String {
        self.status_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    fn slot_task(&self, key: &str, default: &str) -> String {
        self.task_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    /// v1 `primary_status` (`digital_anima.py` 642-655). Rust has no
    /// `_active_background_workers`, so the background fallback slot is returned directly.
    fn primary_status(&self) -> String {
        for (key, value) in self
            .status_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if key.starts_with("conversation:") && value != "idle" {
                return value.clone();
            }
        }
        let inbox = self.slot_status("inbox", "idle");
        if inbox != "idle" {
            return inbox;
        }
        self.slot_status("background", "idle")
    }

    /// v1 `primary_task` (`digital_anima.py` 657-665); background workers are not ported.
    fn primary_task(&self) -> String {
        for (key, value) in self
            .task_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if key.starts_with("conversation:") && !value.is_empty() {
                return value.clone();
            }
        }
        let inbox = self.slot_task("inbox", "");
        if !inbox.is_empty() {
            return inbox;
        }
        self.slot_task("background", "")
    }

    fn conversation_status_guard<'a>(
        &'a self,
        thread_id: &str,
        status: &str,
        task: &str,
        restore_status: &str,
        restore_task: &str,
    ) -> StatusSlotGuard<'a> {
        let key = format!("conversation:{thread_id}");
        self.set_slot_pair(&key, status, task);
        StatusSlotGuard {
            chat: self,
            key,
            status: restore_status.to_string(),
            task: restore_task.to_string(),
        }
    }

    async fn set_active_conversation(&self, thread_id: &str, memory: Arc<ConversationMemory>) {
        self.active_conversations
            .lock()
            .await
            .insert(thread_id.to_string(), memory);
    }

    async fn clear_active_conversation(&self, thread_id: &str) {
        self.active_conversations.lock().await.remove(thread_id);
    }

    async fn set_active_chat_steer(&self, thread_id: &str, steer: Arc<ActiveChatSteer>) {
        self.active_steer
            .lock()
            .await
            .insert(thread_id.to_string(), steer);
    }

    async fn clear_active_chat_steer(&self, thread_id: &str) {
        self.active_steer.lock().await.remove(thread_id);
    }

    async fn active_chat_steer(&self, thread_id: &str) -> Option<Arc<ActiveChatSteer>> {
        self.active_steer.lock().await.get(thread_id).cloned()
    }

    /// Test seam: bind an injection sender for the active Mode S steer on `thread_id`.
    #[cfg(test)]
    pub(crate) async fn register_active_steer_sender(
        &self,
        thread_id: &str,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<crate::rt::engine::StdinCommand>> {
        let active = self.active_chat_steer(thread_id).await?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        active.injector.register(tx);
        Some(rx)
    }

    pub async fn active_conversation(&self, thread_id: &str) -> Option<Arc<ConversationMemory>> {
        self.active_conversations
            .lock()
            .await
            .get(thread_id)
            .cloned()
    }

    /// Manual `/compact`: the mode, and whether something was compacted. An error leaves the
    /// conversation as it was.
    pub async fn compact_session(&self, ctx: &ChatContext, raw_thread_id: &str) -> (String, bool) {
        self.compact_session_with(ctx, raw_thread_id, &CycleDeps::production())
            .await
    }

    pub(crate) async fn compact_session_with(
        &self,
        ctx: &ChatContext,
        raw_thread_id: &str,
        deps: &CycleDeps,
    ) -> (String, bool) {
        let thread_id = raw_thread_id.trim();
        let thread_id = if thread_id.is_empty() {
            "default"
        } else {
            thread_id
        };
        if validate_thread_id(thread_id).is_err() {
            return ("a".to_string(), false);
        }
        let lock = self.thread_lock(thread_id).await;
        let guard = tokio::time::timeout(Duration::from_secs(30), lock.lock()).await;
        let target = match idle_compaction::resolve_target(ctx, thread_id) {
            Ok(target) => target,
            Err(_) => return ("a".to_string(), false),
        };
        if guard.is_err() {
            return (target.mode, false);
        }
        let result = idle_compaction::compact_thread(
            ctx,
            thread_id,
            &target,
            idle_compaction::MANUAL,
            deps,
            None,
        )
        .await;
        if let Err(err) = &result {
            eprintln!("manual compaction failed for thread {thread_id}: {err:#}");
        }
        (target.mode, matches!(result, Ok(Some(_))))
    }

    /// Rewind one thread to the human turn matching `ts` and `text`, holding the thread lock.
    pub async fn rewind(
        &self,
        ctx: &ChatContext,
        raw_thread_id: &str,
        ts: &str,
        text: &str,
    ) -> Result<Value> {
        let anima_dir = ctx.spec.anima_dir.clone();
        let data_dir = ctx.spec.data_dir.clone();
        let thread_id = raw_thread_id.trim();
        let thread_id = if thread_id.is_empty() {
            "default"
        } else {
            thread_id
        };
        let lock = self.thread_lock(thread_id).await;
        let Ok(_guard) = lock.try_lock() else {
            return Ok(json!({"code": "busy"}));
        };
        let clock = chat_clock(ctx);
        let now = clock();
        let Some(target_dt) = crate::rt::state::parse_iso_aware(ts) else {
            return Ok(json!({"code": "not_found"}));
        };
        let model_config =
            crate::rt::config::load_model_config_in(&data_dir, &anima_dir)?;
        let helper: HelperLlm =
            Arc::new(|_| Box::pin(async { Ok::<String, anyhow::Error>(String::new()) }));
        let conv = ConversationMemory::new(&anima_dir, model_config, thread_id, helper)
            .with_clock(clock.clone())
            .with_data_dir(&data_dir);
        let state = conv.load();
        let target_turn = match_human_turn(&state.turns, target_dt, text);
        let reader = crate::rt::prompt_inputs::activity::ActivityReader::with_data_dir(
            &anima_dir, &data_dir, now,
        );
        let target_index = match target_turn {
            TurnMatch::Found(index) => index,
            TurnMatch::Ambiguous => return Ok(json!({"code": "not_found"})),
            TurnMatch::NotFound => {
                let exists =
                    matching_received_activity_ts(&reader, thread_id, target_dt, text).is_some();
                return Ok(json!({
                    "code": if exists { "too_old" } else { "not_found" },
                }));
            }
        };
        let from_ts =
            matching_received_activity_ts(&reader, thread_id, target_dt, text).unwrap_or_else(|| ts.to_string());
        let removed = conv.truncate_turns_from(target_index)?;
        session_hooks::clear_all_engine_sessions(&anima_dir, "chat", thread_id);
        let shortterm = ShortTermMemory::new(&anima_dir, "chat", thread_id);
        if let Err(err) = shortterm.clear_for_clean_start() {
            eprintln!("chat rewind: failed to clear short-term memory for {thread_id}: {err}");
        }
        let until = format_iso(&now);
        chat_rewinds::record_rewind(&anima_dir, thread_id, &from_ts, &until)?;
        let mut meta = Map::new();
        meta.insert("thread_id".into(), Value::String(thread_id.to_string()));
        meta.insert("removed".into(), Value::Number(removed.into()));
        let activity = ActivityLogger::with_clock_arc(&anima_dir, clock);
        let _ = activity.log(
            "conversation_rewound",
            ActivityFields {
                summary: format!(
                    "Conversation rewound (thread={thread_id}, removed={removed})"
                ),
                meta,
                ctx: Some("chat".to_string()),
                safe: true,
                ..Default::default()
            },
        );
        Ok(json!({"status": "ok", "removed": removed}))
    }
}

enum TurnMatch {
    Found(usize),
    NotFound,
    Ambiguous,
}

fn match_human_turn(
    turns: &[crate::rt::memory::conversation::models::ConversationTurn],
    target_dt: DateTime<FixedOffset>,
    text: &str,
) -> TurnMatch {
    let mut matches: Vec<(usize, DateTime<FixedOffset>)> = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        if !matches!(turn.role.as_str(), "human" | "user") {
            continue;
        }
        let Some(turn_dt) = crate::rt::state::parse_iso_aware(&turn.timestamp) else {
            continue;
        };
        let elapsed = target_dt.signed_duration_since(turn_dt);
        if elapsed < chrono::Duration::zero() || elapsed > chrono::Duration::seconds(10) {
            continue;
        }
        if !chat_rewinds::human_text_matches(&turn.content, text, MAX_STORED_CONTENT_CHARS) {
            continue;
        }
        matches.push((index, turn_dt));
    }
    let Some(latest) = matches.iter().map(|(_, dt)| *dt).max() else {
        return TurnMatch::NotFound;
    };
    let latest_matches: Vec<_> = matches
        .iter()
        .filter(|(_, dt)| *dt == latest)
        .collect();
    if latest_matches.len() == 1 {
        TurnMatch::Found(latest_matches[0].0)
    } else {
        TurnMatch::Ambiguous
    }
}

fn matching_received_activity_ts(
    reader: &crate::rt::prompt_inputs::activity::ActivityReader,
    thread_id: &str,
    target_dt: DateTime<FixedOffset>,
    text: &str,
) -> Option<String> {
    let offset = *reader.now.offset();
    let target_day = target_dt.with_timezone(&offset).date_naive();
    let mut exact: Option<String> = None;
    let mut best: Option<(i64, String)> = None;
    for delta_days in [-1i64, 0, 1] {
        let Some(day) = target_day.checked_add_signed(chrono::Duration::days(delta_days)) else {
            continue;
        };
        for entry in reader.load_specific_day_entries_unfiltered(thread_id, false, day) {
            if entry.r#type != "message_received" {
                continue;
            }
            if entry.ctx.trim() != "chat" && entry.channel.trim() != "chat" {
                continue;
            }
            let Some(entry_dt) = crate::rt::state::parse_iso_aware(&entry.ts) else {
                continue;
            };
            let elapsed = entry_dt.signed_duration_since(target_dt).num_milliseconds();
            if !(0..=10_000).contains(&elapsed) {
                continue;
            }
            if !chat_rewinds::human_text_matches(
                &entry.content,
                text,
                crate::rt::activity::MAX_CONTENT_CHARS,
            ) {
                continue;
            }
            if elapsed == 0 {
                exact = Some(entry.ts);
                break;
            }
            if best.as_ref().is_none_or(|(best_ms, _)| elapsed < *best_ms) {
                best = Some((elapsed, entry.ts));
            }
        }
        if exact.is_some() {
            break;
        }
    }
    exact.or(best.map(|(_, ts)| ts))
}

/// Who sent a chat message. The default preserves the v1 human sender; goal turns are
/// driven by the continuous-mode runner and must never look like human words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ChatSender {
    #[default]
    Human,
    Goal {
        goal_id: String,
    },
}

impl ChatSender {
    pub fn is_goal(&self) -> bool {
        matches!(self, Self::Goal { .. })
    }

    pub fn goal_id(&self) -> Option<&str> {
        match self {
            Self::Goal { goal_id } => Some(goal_id),
            Self::Human => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub content: String,
    /// v1 `display_message`: text shown/stored in conversation history when the prompt was
    /// augmented with received file paths (`build_file_message`).
    pub display_message: Option<String>,
    pub from_person: String,
    pub images: Vec<Value>,
    pub attachment_paths: Vec<String>,
    /// Persisted received-file metadata (`SavedFile::to_value()`) for activity logs.
    pub files: Vec<Value>,
    pub intent: String,
    pub thread_id: String,
    pub source: String,
    pub voice_mode: bool,
    pub model: Option<String>,
    /// Thinking effort picked in the chat; `None` keeps the anima's own setting.
    pub effort: Option<String>,
    /// Sender kind; defaults to a human chat message.
    pub sender: ChatSender,
}

/// Carries the fields a chat cycle needs, reusing the [`CycleSpec`] shape (anima/data dirs,
/// injectable clock, fixed now, child env) plus the server's internal auth.
#[derive(Clone)]
pub struct ChatContext {
    pub spec: CycleSpec,
    pub internal_auth: Option<Arc<InternalAuth>>,
}

impl ChatContext {
    pub fn from_spec(spec: CycleSpec) -> Self {
        Self {
            spec,
            internal_auth: None,
        }
    }

    pub fn from_lane_ctx(ctx: &LaneCtx) -> Self {
        let mut spec = ctx.spec("", "", "default");
        spec.clock = Some(ctx.clock.clone() as Clock);
        Self {
            spec,
            internal_auth: ctx.internal_auth.clone(),
        }
    }

    pub fn now(&self) -> DateTime<FixedOffset> {
        if let Some(clock) = &self.spec.clock {
            return clock();
        }
        if let Some(now) = self.spec.fixed_now {
            return now;
        }
        crate::rt::state::now_local()
    }
}

/// v1 `run_bootstrap`: run one background bootstrap cycle, skipping when bootstrap is not
/// needed. Production uses [`crate::rt::runtime::lanes::production_run_cycle`]; the supervisor
/// passes the anima lane's `RunCycleFn` so tests can inject a fake engine.
pub async fn run_bootstrap(chat: &AnimaChat, ctx: &ChatContext) -> Result<CycleResult> {
    run_bootstrap_with_runner(chat, ctx, crate::rt::runtime::lanes::production_run_cycle()).await
}

/// v1 `await asyncio.to_thread(mark_bootstrap_failed, anima_dir, "run_bootstrap_exception")`.
async fn mark_bootstrap_exception(anima_dir: &Path) {
    let anima_dir = anima_dir.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        crate::rt::settings_store::mark_bootstrap_failed(
            &anima_dir,
            "run_bootstrap_exception",
            "bootstrap_failed",
        )
    })
    .await;
}

/// `run_bootstrap` with an injectable cycle runner (the supervisor's lane `RunCycleFn`).
pub(crate) async fn run_bootstrap_with_runner(
    chat: &AnimaChat,
    ctx: &ChatContext,
    run_cycle: RunCycleFn,
) -> Result<CycleResult> {
    let anima_dir = ctx.spec.anima_dir.clone();
    let data_dir = ctx.spec.data_dir.clone();
    let bootstrap_status = crate::rt::settings_store::get_bootstrap_status(&anima_dir);
    if !bootstrap_status
        .get("needs_bootstrap")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(CycleResult {
            trigger: "bootstrap".to_string(),
            action: "skipped".to_string(),
            summary: "Bootstrap not needed".to_string(),
            ..Default::default()
        });
    }

    let thread_lock = chat.thread_lock("default").await;
    let _thread_guard = thread_lock.lock().await;
    let _active = chat.start_active("default");
    let _status_guard =
        chat.conversation_status_guard("default", "bootstrapping", "Initial bootstrap", "idle", "");

    let mode = if anima_dir.join("character_sheet.md").exists() {
        "character_sheet"
    } else {
        "interactive"
    };
    // v1 runs the bootstrap state writes with `asyncio.to_thread`.
    {
        let anima_dir = anima_dir.clone();
        tokio::task::spawn_blocking(move || {
            crate::rt::settings_store::mark_bootstrap_running(&anima_dir, mode)
        })
        .await??;
    }

    let clock = chat_clock(ctx);
    let model_config = crate::rt::config::load_model_config_in(&data_dir, &anima_dir)?;
    let helper = crate::web_conversation_ops::production_helper(
        data_dir.clone(),
        ctx.spec.extra_env.clone(),
        anima_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string),
    );
    let conv_memory = ConversationMemory::new(&anima_dir, model_config.clone(), "default", helper)
        .with_clock(clock)
        .with_data_dir(&data_dir);
    let state = conv_memory.load();
    let prompt = prompt::build_chat_prompt(&state, &t("anima.bootstrap_prompt", &[]), "system")?;

    let result: Result<CycleResult> = async {
        chat.interrupt_flag("default")
            .store(false, Ordering::SeqCst);
        let mut spec = ctx.spec.clone();
        spec.prompt = prompt;
        spec.trigger = "bootstrap".to_string();
        spec.thread_id = "default".to_string();
        spec.prior_messages = Vec::new();
        spec.images = Vec::new();
        spec.message_intent = String::new();
        spec.model_config_override = Some(model_config);
        spec.interrupt = Some(chat.interrupt_flag("default"));
        run_cycle(spec).await
    }
    .await;

    let result = match result {
        Ok(result) => result,
        Err(err) => {
            mark_bootstrap_exception(&anima_dir).await;
            return Err(err);
        }
    };
    let finalized = {
        let anima_dir = anima_dir.clone();
        tokio::task::spawn_blocking(move || {
            crate::rt::settings_store::finalize_bootstrap_run(&anima_dir)
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
    };
    let bootstrap_status = match finalized {
        Ok(status) => status,
        Err(err) => {
            mark_bootstrap_exception(&anima_dir).await;
            return Err(err);
        }
    };
    if bootstrap_status.get("state").and_then(Value::as_str) != Some("completed") {
        eprintln!(
            "[{}] bootstrap did not pass validation: state={} errors={}",
            ctx.spec
                .anima_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(""),
            bootstrap_status
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or(""),
            bootstrap_status
                .get("validation_errors")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "[]".to_string())
        );
    }
    Ok(result)
}

/// v1 `process_message_stream`: sends v1's chunk objects on `tx` in v1's order.
pub async fn process_message_stream(
    chat: &AnimaChat,
    ctx: &ChatContext,
    msg: ChatMessage,
    tx: tokio::sync::mpsc::Sender<Value>,
) -> Result<()> {
    process_message_stream_with(chat, ctx, msg, tx, CycleDeps::production(), false).await
}

/// `process_message_stream` with an injectable cycle dependency set (tests) and v1's
/// `_sync_compat` flag (the blocking `process_message` caller).
/// `cycle_result.action` of a goal turn that found its thread taken.
pub(crate) const GOAL_THREAD_BUSY: &str = "goal_thread_busy";

async fn answer_goal_thread_busy(tx: &tokio::sync::mpsc::Sender<Value>) -> Result<()> {
    let _ = tx
        .send(json!({"type": "cycle_done", "cycle_result": {"action": GOAL_THREAD_BUSY}}))
        .await;
    Ok(())
}

pub(crate) async fn process_message_stream_with(
    chat: &AnimaChat,
    ctx: &ChatContext,
    msg: ChatMessage,
    tx: tokio::sync::mpsc::Sender<Value>,
    deps: CycleDeps,
    sync_compat: bool,
) -> Result<()> {
    validate_thread_id(&msg.thread_id)?;
    let sender_goal_id = msg.sender.goal_id().map(str::to_string);
    let is_goal_sender = sender_goal_id.is_some();
    if is_goal_sender {
        // A goal turn never injects into or interrupts an active run; when the thread is
        // busy it simply does not start this tick.
        if chat.is_thread_busy(&msg.thread_id) {
            return answer_goal_thread_busy(&tx).await;
        }
    } else if try_inject_active_chat(chat, &msg, &tx).await {
        return Ok(());
    }
    let anima_dir = ctx.spec.anima_dir.clone();
    let data_dir = ctx.spec.data_dir.clone();
    let thread_id = msg.thread_id.clone();
    let from_person = if is_goal_sender {
        "goal".to_string()
    } else {
        msg.from_person.clone()
    };
    let anima_name = anima_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_default();
    let run_flag = chat.register_run_flag(&thread_id);
    let _run_flag_guard = RunFlagGuard {
        chat,
        thread_id: thread_id.clone(),
        flag: Arc::clone(&run_flag),
    };
    let lock = chat.thread_lock(&thread_id).await;

    // v1 779-789: if bootstrap is pending and the thread lock is held, answer immediately
    // with the busy chunk; the blocking `_sync_compat` path skips this guard.
    let bootstrap_pending = crate::rt::settings_store::get_bootstrap_status(&anima_dir)
        .get("needs_bootstrap")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let lock_was_locked = lock.try_lock().is_err();
    if is_goal_sender && lock_was_locked {
        return answer_goal_thread_busy(&tx).await;
    }
    if !sync_compat && bootstrap_pending && lock_was_locked {
        let _ = tx
            .send(json!({
                "type": "bootstrap_busy",
                "message": t("anima.initializing", &[]),
            }))
            .await;
        return Ok(());
    }
    // v1 793-813: a message arriving for a thread whose run holds the lock signals that run
    // to wrap up before this message waits for the lock.
    if lock_was_locked {
        chat.interrupt_excluding(&thread_id, &run_flag);
    }

    let keepalive_interval = chat_tuning(&data_dir);
    let wait_started = Instant::now();
    // One run at a time per thread, emitting queued keepalives while waiting. Threads never
    // wait for each other: their session, short-term and journal files are kept per thread.
    let _thread_guard =
        wait_with_queued_keepalive(&tx, keepalive_interval, wait_started, lock.lock()).await;
    let _active_thread = chat.start_active(&thread_id);

    // Continuous mode: a human message in `goal-<id>` runs in the goal's state and gets the
    // goal brief prepended; a goal-sent turn uses role `goal` and never looks human.
    let goal_clock = chat_clock(ctx);
    let goal_store = crate::rt::goals::GoalStore::new(&data_dir, goal_clock.clone());
    let thread_goal_id = crate::rt::goals::goal_id_from_thread(&thread_id).map(str::to_string);
    let goal_id_for_turn = sender_goal_id.clone().or(thread_goal_id.clone());
    let mut human_goal_turn = !is_goal_sender
        && goal_id_for_turn.as_deref().is_some_and(|id| {
            goal_store
                .get(&anima_name, id)
                .map(|goal| goal.status != crate::rt::goals::GoalStatus::Closed)
                .unwrap_or(false)
        });
    let mut goal_brief_text: Option<String> = None;
    let mut goal_brief_message_ids: Vec<String> = Vec::new();
    if human_goal_turn
        && let Some(goal_id) = goal_id_for_turn.as_deref()
        && let Some(brief) = crate::rt::goals::prompt::load_goal_brief(
            &goal_store,
            &anima_name,
            goal_id,
            "human_input",
            true,
        )
    {
        goal_brief_text = Some(brief.text);
        goal_brief_message_ids = brief.message_ids;
    } else {
        human_goal_turn = false;
    }

    // v1 `_keepalive_producer`: once the thread lock is held, emit quiet keepalives whenever no
    // chunk has been forwarded for one interval.
    let steer_subscribers: SteerSubscribers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let quiet_started = Instant::now();
    let last_chunk = Arc::new(std::sync::Mutex::new(quiet_started));
    let keepalive_tx = tx.clone();
    let keepalive_last = Arc::clone(&last_chunk);
    let keepalive_subscribers = Arc::clone(&steer_subscribers);
    let keepalive_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(keepalive_interval).await;
            let last = *keepalive_last.lock().unwrap_or_else(|e| e.into_inner());
            if Instant::now().duration_since(last) >= keepalive_interval {
                let elapsed = round_tenth(quiet_started.elapsed().as_secs_f64());
                let chunk = json!({"type": "keepalive", "elapsed_s": elapsed});
                broadcast_steer_chunk(&keepalive_subscribers, &chunk);
                if keepalive_tx.send(chunk).await.is_err() {
                    return;
                }
                *keepalive_last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            }
        }
    });
    let _quiet_keepalive = QuietKeepaliveGuard(keepalive_task.abort_handle());

    // v1 824-827 / 1163-1164: conversation status slot set before model work and reset
    // to idle on every exit path after the slot is acquired.
    let _status_guard = chat.conversation_status_guard(
        &thread_id,
        "thinking",
        &format!("Responding to {from_person}"),
        "idle",
        "",
    );
    let clock = chat_clock(ctx);
    let activity = ActivityLogger::with_clock_arc(&anima_dir, clock.clone());

    // v1 823-850: per-anima status model, voice thinking effort, effective model and
    // optional per-message model override.
    let mut primary_model_config = crate::rt::config::load_model_config_in(&data_dir, &anima_dir)?;
    if msg.voice_mode {
        let effort = primary_model_config
            .voice_thinking_effort
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "low".to_string());
        primary_model_config.fix_effort(effort);
    } else if let Some(effort) = msg.effort.clone() {
        primary_model_config.fix_effort(effort);
        primary_model_config.effort_override = true;
    }
    let fallback_ctx = cycle_fallback_context(&ctx.spec)?;
    let allow_goal_fallback = !is_goal_sender
        || crate::rt::runtime::cycle::goal_fallback_allowed(
            &data_dir,
            &format!("goal:{}", sender_goal_id.as_deref().unwrap_or("")),
        );
    let base_model_config = if allow_goal_fallback {
        let config = fallback::resolve_effective_model_config(
            &primary_model_config,
            &fallback_ctx,
            &HashSet::new(),
        );
        fallback::log_model_fallback(
            &fallback_ctx,
            &activity,
            &primary_model_config,
            &config,
            "chat",
            "preflight",
        );
        config
    } else {
        primary_model_config.clone()
    };
    let active_model_config = match msg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(requested) => match fallback::resolve_model_selection(
            &fallback_ctx,
            &base_model_config,
            "chat",
            Some(requested),
            false,
        ) {
            Ok(selection) => {
                let mut meta = Map::new();
                meta.insert("requested".into(), Value::String(requested.to_string()));
                meta.insert(
                    "resolved".into(),
                    Value::String(format!("{}:{}", selection.mode, selection.effective.model)),
                );
                meta.insert("thread_id".into(), Value::String(thread_id.clone()));
                let _ = activity.log(
                    "model_override",
                    ActivityFields {
                        summary: format!(
                            "Chat model override: {} -> {}:{}",
                            base_model_config.model, selection.mode, selection.effective.model
                        ),
                        channel: "chat".to_string(),
                        meta,
                        safe: true,
                        ..Default::default()
                    },
                );
                selection.effective
            }
            Err(err) => {
                let reason = err.to_string();
                let mut meta = Map::new();
                meta.insert("requested".into(), Value::String(requested.to_string()));
                meta.insert("reason".into(), Value::String(reason.clone()));
                meta.insert(
                    "model".into(),
                    Value::String(base_model_config.model.clone()),
                );
                meta.insert("thread_id".into(), Value::String(thread_id.clone()));
                let _ = activity.log(
                    "model_override_failed",
                    ActivityFields {
                        summary: format!(
                            "Chat model override ignored ({reason}); still on {}",
                            base_model_config.model
                        ),
                        channel: "chat".to_string(),
                        meta,
                        safe: true,
                        ..Default::default()
                    },
                );
                base_model_config.clone()
            }
        },
        None => base_model_config.clone(),
    };

    // v1 853-878: drain background notifications and build the history-aware prompt.
    let bg_notification_context = prompt::background_notification_context(&anima_dir);
    let helper = crate::web_conversation_ops::production_helper(
        data_dir.clone(),
        ctx.spec.extra_env.clone(),
        anima_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string),
    );
    let conv_memory = Arc::new(
        ConversationMemory::new(&anima_dir, active_model_config.clone(), &thread_id, helper)
            .with_clock(clock.clone())
            .with_data_dir(&data_dir),
    );
    // v1 866-869: compress old history before loading it, with the two stream markers.
    if conv_memory.needs_compression() {
        touch_last_chunk(&last_chunk);
        let _ = tx.send(json!({"type": "compression_start"})).await;
        conv_memory.compress_if_needed().await?;
        touch_last_chunk(&last_chunk);
        let _ = tx.send(json!({"type": "compression_end"})).await;
    }
    let bootstrap_before = bootstrap_pending;
    let config = load_cycle_config(&data_dir)?;
    let mode = crate::rt::config::resolve_execution_mode_in(
        &config,
        &active_model_config.model,
        active_model_config.execution_mode.as_deref(),
        &data_dir,
    )
    .to_lowercase();
    chat.set_active_mode(&thread_id, &mode);
    let _mode_guard = ActiveModeGuard {
        chat,
        thread_id: thread_id.clone(),
    };
    let response_trigger = sender_goal_id
        .as_deref()
        .map(|id| format!("goal:{id}"))
        .or_else(|| {
            crate::rt::goals::goal_id_from_thread(&thread_id).map(|id| format!("goal:{id}"))
        })
        .unwrap_or_else(|| format!("message:{from_person}"));
    let _response_mark = idle_compaction::ResponseMark {
        anima_dir: anima_dir.clone(),
        thread_id: thread_id.clone(),
        clock: clock.clone(),
        mark: idle_compaction::ThreadMark {
            mode: mode.clone(),
            model: active_model_config.model.clone(),
            credential: active_model_config.credential.clone(),
            trigger: response_trigger.clone(),
            ..Default::default()
        },
    };
    if mode == "s"
        && idle_compaction::near_context_limit(&anima_dir, &thread_id, &active_model_config)
    {
        touch_last_chunk(&last_chunk);
        let _ = tx.send(json!({"type": "compression_start"})).await;
        let target = idle_compaction::Target {
            mode: mode.clone(),
            model: active_model_config.clone(),
            trigger: response_trigger.clone(),
        };
        if let Err(err) = idle_compaction::compact_thread(
            ctx,
            &thread_id,
            &target,
            idle_compaction::CONTEXT_LIMIT,
            &deps,
            Some(Arc::clone(&run_flag)),
        )
        .await
        {
            eprintln!("compaction before a chat message failed for thread {thread_id}: {err:#}");
        }
        touch_last_chunk(&last_chunk);
        let _ = tx.send(json!({"type": "compression_end"})).await;
    }
    let state = conv_memory.load();
    let mut prior_messages = Vec::new();
    let mut prompt_text = match mode.as_str() {
        "s" => {
            if chat_rewinds::needs_history(&anima_dir, &thread_id)
                && (!state.turns.is_empty() || !state.compressed_summary.is_empty())
            {
                prompt::build_chat_prompt(&state, &msg.content, &from_person)?
            } else {
                msg.content.clone()
            }
        }
        "a" => {
            prior_messages = prompt::build_structured_messages(&state, &msg.content);
            msg.content.clone()
        }
        _ => prompt::build_chat_prompt(&state, &msg.content, &from_person)?,
    };
    if let Some(context) = bg_notification_context {
        prompt_text = format!("{context}\n\n{prompt_text}");
    }
    if let Some(brief) = &goal_brief_text {
        prompt_text = format!("{brief}\n\n{prompt_text}");
        if mode == "a" && human_goal_turn {
            // Mode A sends prior_messages instead of `prompt_text`; keep the current human
            // message (last user turn) augmented with the brief while history stays human-only.
            if let Some(last_user) = prior_messages
                .iter_mut()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            {
                let existing = last_user
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !existing.starts_with(brief.as_str()) {
                    if let Some(obj) = last_user.as_object_mut() {
                        obj.insert(
                            "content".into(),
                            Value::String(format!("{brief}\n\n{existing}")),
                        );
                    }
                }
            }
        }
    }

    // v1 880-909: persist the human turn before running the engine. The conversation,
    // transcript and activity carry `display_message` when the prompt was augmented with
    // received file paths, while the engine prompt keeps the augmented `content`.
    let history_content = msg
        .display_message
        .clone()
        .unwrap_or_else(|| msg.content.clone());
    let attachments: Option<Vec<String>> = if msg.attachment_paths.is_empty() {
        None
    } else {
        Some(msg.attachment_paths.clone())
    };
    let history_role = if is_goal_sender { "goal" } else { "human" };
    conv_memory.append_turn(history_role, &history_content, attachments.clone(), None);
    conv_memory.asave().await?;
    conv_memory
        .awrite_transcript(
            history_role,
            &history_content,
            &from_person,
            &thread_id,
            attachments.as_deref(),
            None,
        )
        .await?;
    if !is_goal_sender {
        log_human_conversation(
            &anima_dir,
            &data_dir,
            &history_content,
            &from_person,
            &thread_id,
            &clock,
        );
    }

    let mut received_meta = Map::new();
    received_meta.insert(
        "from_type".into(),
        Value::String(if is_goal_sender {
            "goal".to_string()
        } else {
            "human".to_string()
        }),
    );
    received_meta.insert("thread_id".into(), Value::String(thread_id.clone()));
    if !msg.files.is_empty() {
        received_meta.insert("files".into(), Value::Array(msg.files.clone()));
    }
    let received_activity = activity.log(
        "message_received",
        ActivityFields {
            content: history_content.clone(),
            summary: truncate_chars(&history_content, 100),
            from_person: from_person.clone(),
            channel: "chat".to_string(),
            meta: received_meta,
            origin: if is_goal_sender {
                ORIGIN_SYSTEM.to_string()
            } else {
                ORIGIN_HUMAN.to_string()
            },
            ..Default::default()
        },
    )?;
    let chat_started_at = received_activity.ts;
    if !msg.source.is_empty()
        && crate::rt::messenger::EXTERNAL_PLATFORM_SOURCES.contains(&msg.source.as_str())
    {
        let platform_context = t("anima.platform_context", &[("source", &msg.source)]);
        prompt_text = format!("{platform_context}\n\n{prompt_text}");
    }

    let external_recipient =
        resolve_chat_external_recipient(&anima_dir, &data_dir, &config, &from_person, &msg.source);
    // v1 917-1094: journal, agent session lock, run the streaming cycle, finalize on done.
    // v1 runs every journal write through `asyncio.to_thread`.
    let journal = Arc::new(std::sync::Mutex::new(StreamingJournal::with_clock_arc(
        &anima_dir,
        "chat",
        &thread_id,
        clock.clone(),
    )));
    let mut spec = ctx.spec.clone();
    spec.prompt = prompt_text;
    spec.trigger = sender_goal_id
        .as_deref()
        .map(|id| format!("goal:{id}"))
        .unwrap_or_else(|| format!("message:{from_person}"));
    spec.thread_id = thread_id.clone();
    spec.prior_messages = prior_messages;
    spec.images = msg.images.clone();
    spec.message_intent = msg.intent.clone();
    spec.model_config_override = Some(active_model_config.clone());
    spec.interrupt = Some(Arc::clone(&run_flag));

    chat.set_active_conversation(&thread_id, Arc::clone(&conv_memory))
        .await;
    let run_trigger = sender_goal_id
        .as_deref()
        .map(|id| format!("goal:{id}"))
        .unwrap_or_else(|| format!("message:{from_person}"));
    let mut goal_turn_usage = TurnUsage::default();
    let mut goal_cycle_done = false;
    let mut goal_turn_started_here = false;
    if let Some(goal_id) = goal_id_for_turn.as_deref()
        && (human_goal_turn || is_goal_sender)
    {
        let existing = goal_store.get(&anima_name, goal_id).ok();
        if existing
            .as_ref()
            .is_some_and(|goal| goal.status != crate::rt::goals::GoalStatus::Closed)
        {
            let has_turn = existing.as_ref().is_some_and(|goal| goal.turn.is_some());
            if !has_turn {
                let reason = if is_goal_sender {
                    let source = msg.source.trim();
                    if source.is_empty() { "goal" } else { source }
                } else {
                    "human_input"
                };
                if goal_store
                    .begin_turn(&anima_name, goal_id, reason, human_goal_turn)
                    .is_ok()
                {
                    goal_turn_started_here = true;
                }
            } else if human_goal_turn {
                // This run holds the thread, so the turn on record is not running: the runner
                // lost the thread to this message, or was cut off. Take it over.
                goal_turn_started_here =
                    goal_store.mark_human_input(&anima_name, goal_id).is_ok();
            }
        }
        if goal_turn_started_here {
            let _ = goal_store.update_silent(&anima_name, goal_id, |g| {
                g.extra.remove("_cut_off");
            });
        }
    }
    let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<Value>(16);
    let active_steer = if (!sync_compat || is_goal_sender) && mode == "s" {
        let steer = Arc::new(ActiveChatSteer {
            injector: Arc::new(MessageInjector::new()),
            inject_lock: Mutex::new(()),
            conversation: Arc::clone(&conv_memory),
            subscribers: Arc::clone(&steer_subscribers),
            activity: activity.clone(),
            anima_dir: anima_dir.clone(),
            data_dir: data_dir.clone(),
            clock: clock.clone(),
            chunk_tx: chunk_tx.clone(),
        });
        chat.set_active_chat_steer(&thread_id, Arc::clone(&steer))
            .await;
        Some(steer)
    } else {
        None
    };
    let cycle_injection = active_steer
        .as_ref()
        .map(|steer| Arc::clone(&steer.injector));
    // Read after the run by the `finally` cleanup (v1 1147-1155).
    let mut partial_response = String::new();
    let mut cycle_done = false;
    let processing = async {
        let trigger = run_trigger.clone();
        let person = from_person.clone();
        journal_io(&journal, move |j| j.open(&trigger, &person, "")).await?;

        let run_task = tokio::spawn(run_chat_cycle_stream_with_fallback(
            spec,
            deps,
            fallback_ctx,
            primary_model_config,
            active_model_config,
            activity.clone(),
            chunk_tx,
            cycle_injection.clone(),
        ));
        let mut text_segment = String::new();
        let mut interim_texts: Vec<Value> = Vec::new();
        while let Some(mut chunk) = chunk_rx.recv().await {
            let chunk_type = chunk
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match chunk_type.as_str() {
                "text_delta" => {
                    let delta_text = chunk
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    partial_response.push_str(&delta_text);
                    text_segment.push_str(&delta_text);
                    let text = delta_text.clone();
                    journal_io(&journal, move |j| j.write_text(&text)).await?;
                }
                "tool_start" => {
                    let trimmed = text_segment.trim();
                    if !trimmed.is_empty() {
                        interim_texts.push(Value::String(truncate_chars(trimmed, 2000)));
                    }
                    text_segment.clear();
                    let tool_name = chunk
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    journal_io(&journal, move |j| j.write_tool_start(&tool_name, "", "")).await?;
                }
                "tool_end" => {
                    let tool_name = chunk
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    journal_io(&journal, move |j| j.write_tool_end(&tool_name, "", "")).await?;
                }
                "cycle_done" => 'cycle_done: {
                    cycle_done = true;
                    goal_cycle_done = true;
                    let mut cycle_result = chunk
                        .get("cycle_result")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let mut usage = TurnUsage::from_value(cycle_result.get("usage"));
                    if usage.duration_ms == 0 {
                        usage.duration_ms = cycle_result
                            .get("duration_ms")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                    }
                    goal_turn_usage = usage;
                    // v1 980-1000: a result from another session never reaches the chat's
                    // conversation storage; the chunk still goes out with an empty summary.
                    let (guard_ok, guard_meta) = chat_cycle_isolated(
                        &cycle_result,
                        &run_trigger,
                        &thread_id,
                    );
                    if !guard_ok {
                        eprintln!(
                            "session guard blocked non-chat stream result from conversation storage: {}",
                            Value::Object(guard_meta.clone())
                        );
                        let _ = activity.log(
                            "session_guard_violation",
                            ActivityFields {
                                summary:
                                    "Blocked non-chat stream result from chat conversation storage"
                                        .to_string(),
                                channel: "chat".to_string(),
                                meta: guard_meta,
                                safe: true,
                                ..Default::default()
                            },
                        );
                        cycle_result.insert("summary".into(), Value::String(String::new()));
                        journal_io(&journal, |j| j.finalize("session guard violation")).await?;
                        chunk["cycle_result"] = Value::Object(cycle_result);
                        break 'cycle_done;
                    }
                    let raw_summary = cycle_result
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let interrupted = cycle_result.get("stop_kind").and_then(Value::as_str)
                        == Some("interrupted");
                    let normalized = normalize_user_facing_response_text(&raw_summary);
                    let normalized = if interrupted {
                        interrupted_assistant_text(&normalized)
                    } else {
                        normalized
                    };
                    let (summary, local_artifacts) =
                        resolve_local_image_paths(&normalized, &anima_dir);
                    cycle_result.insert("summary".into(), Value::String(summary.clone()));
                    let tool_record_values = cycle_result
                        .get("tool_call_records")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut response_artifacts =
                        extract_image_artifacts_from_tool_records(&tool_record_values);
                    let remaining = 5usize.saturating_sub(response_artifacts.len());
                    response_artifacts.extend(local_artifacts.into_iter().take(remaining));
                    cycle_result.insert("images".into(), Value::Array(response_artifacts.clone()));
                    let response_files = collect_outbound_files(
                        &anima_dir,
                        cycle_result
                            .get("request_id")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        Some(&thread_id),
                        Some(&chat_started_at),
                    );
                    if !response_files.is_empty() {
                        cycle_result.insert("files".into(), Value::Array(response_files.clone()));
                    }
                    let mut display_summary = summary.clone();
                    let mut resp_meta = Map::new();
                    resp_meta.insert("thread_id".into(), Value::String(thread_id.clone()));
                    if interrupted {
                        resp_meta.insert("interrupted".into(), Value::Bool(true));
                    }
                    if !interim_texts.is_empty() {
                        resp_meta.insert(
                            "interim_texts".into(),
                            Value::Array(interim_texts.iter().take(20).cloned().collect()),
                        );
                    }
                    for field in ["session_type", "request_id", "tool_session_id"] {
                        if let Some(value) = cycle_result.get(field)
                            && value_is_truthy(value)
                        {
                            resp_meta.insert(field.into(), value.clone());
                        }
                    }
                    if let Some(resolved) = &external_recipient {
                        let anima_name = anima_dir
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let (notice, delivery_meta) = send_chat_reply_via_resolved(
                            &data_dir,
                            &ctx.spec.extra_env,
                            resolved,
                            &anima_name,
                            &from_person,
                            &summary,
                        )
                        .await;
                        display_summary = notice;
                        for (key, value) in delivery_meta {
                            resp_meta.insert(key, value);
                        }
                    }
                    let tool_records: Vec<ToolRecord> = tool_record_values
                        .iter()
                        .filter_map(Value::as_object)
                        .map(ToolRecord::from_dict)
                        .collect();
                    conv_memory.append_turn(
                        "assistant",
                        &display_summary,
                        None,
                        if tool_records.is_empty() {
                            None
                        } else {
                            Some(tool_records.clone())
                        },
                    );
                    conv_memory.asave().await?;
                    let tool_names: Vec<String> = tool_records
                        .iter()
                        .filter(|record| !record.tool_name.is_empty())
                        .map(|record| record.tool_name.clone())
                        .collect();
                    conv_memory
                        .awrite_transcript(
                            "assistant",
                            &display_summary,
                            "",
                            &thread_id,
                            None,
                            if tool_names.is_empty() {
                                None
                            } else {
                                Some(tool_names.as_slice())
                            },
                        )
                        .await?;
                    if let Some(thinking) =
                        cycle_result.get("thinking_text").and_then(Value::as_str)
                        && !thinking.is_empty()
                    {
                        resp_meta
                            .insert("thinking_text".into(), Value::String(thinking.to_string()));
                    }
                    if !response_artifacts.is_empty() {
                        resp_meta.insert("images".into(), Value::Array(response_artifacts.clone()));
                    }
                    if !response_files.is_empty() {
                        resp_meta.insert("files".into(), Value::Array(response_files.clone()));
                    }
                    activity.log(
                        "response_sent",
                        ActivityFields {
                            content: display_summary.clone(),
                            to_person: from_person.clone(),
                            channel: "chat".to_string(),
                            summary: truncate_chars(&display_summary, 200),
                            meta: resp_meta,
                            ctx: Some("chat".to_string()),
                            ..Default::default()
                        },
                    )?;
                    // v1 1072-1075: sync the interactive bootstrap state after a chat that
                    // started with bootstrap pending.
                    if bootstrap_before {
                        sync_interactive_bootstrap_state(&anima_dir);
                    }
                    let final_summary = truncate_chars(&display_summary, 500);
                    journal_io(&journal, move |j| j.finalize(&final_summary)).await?;
                    for notif in prompt::consume_chat_notifications(&anima_dir) {
                        touch_last_chunk(&last_chunk);
                        let chunk =
                            serde_json::json!({"type": "notification_sent", "data": notif});
                        broadcast_steer_chunk(&steer_subscribers, &chunk);
                        let _ = tx.send(chunk).await;
                    }
                    cycle_result.insert("summary".into(), Value::String(display_summary));
                    chunk["cycle_result"] = Value::Object(cycle_result);
                }
                _ => {}
            }
            // v1 1095-1096: external recipient suppresses `text_delta` forwarding.
            if external_recipient.is_some() && chunk_type == "text_delta" {
                continue;
            }
            touch_last_chunk(&last_chunk);
            broadcast_steer_chunk(&steer_subscribers, &chunk);
            let _ = tx.send(chunk).await;
            if cycle_done {
                break;
            }
        }
        run_task
            .await
            .context("chat cycle task join")?
    }
    .await;
    let processing_result = processing;
    // Goal turns the chat started itself (human messages in a goal thread and direct
    // goal-sender calls) are finished here; runner-managed goal turns are finished by the
    // runner after delivery bookkeeping.
    if (human_goal_turn || (is_goal_sender && goal_turn_started_here))
        && let Some(goal_id) = goal_id_for_turn.as_deref()
    {
        if let Some(goal) = goal_store.get(&anima_name, goal_id).ok() {
            let started_here = goal_turn_started_here;
            if started_here {
                let _ = goal_store.finish_turn(
                    &anima_name,
                    goal_id,
                    None,
                    goal_turn_usage,
                );
                if goal_cycle_done && !goal_brief_message_ids.is_empty() {
                    let _ = goal_store.mark_delivered(
                        &anima_name,
                        goal_id,
                        &goal_brief_message_ids,
                    );
                }
                let ended_iso = goal_store.now_iso();
                let _ = goal_store.update_silent(&anima_name, goal_id, |g| {
                    g.extra.remove("_cut_off");
                    g.extra.remove("_no_report_retry");
                    g.extra.insert("_last_turn_ended_at".into(), json!(ended_iso));
                });
            }
            let _ = goal;
        }
    }
    // v1 1110-1136: a failure inside the run is logged (safe) and answered with an `error`
    // chunk; the stream then ends without `cycle_done`, so the caller answers the partial
    // response (v1 streaming_handler done=False path). v1 classifies ToolError / LLMAPIError /
    // ExecutionError / MemoryIOError; engine failures never reach here in either version (the
    // cycle turns them into its own `error` chunk), and the Rust failures that do (journal,
    // file I/O, task join) are v1's generic `STREAM_ERROR`.
    let mut rethrow = None;
    if let Err(err) = processing_result {
        if sync_compat {
            // v1 1107-1114: the blocking caller logs a different error entry, appends
            // `agent_error` to the conversation, persists, and re-raises.
            let mut meta = Map::new();
            meta.insert("phase".into(), json!("process_message"));
            meta.insert(
                "error".into(),
                Value::String(truncate_chars(&err.to_string(), 200)),
            );
            meta.insert("thread_id".into(), Value::String(thread_id.clone()));
            let _ = activity.log(
                "error",
                ActivityFields {
                    summary: t(
                        "anima.process_message_error",
                        &[("exc", py_exception_name(&err))],
                    ),
                    meta,
                    safe: true,
                    ..Default::default()
                },
            );
            conv_memory.append_turn("assistant", &t("anima.agent_error", &[]), None, None);
            conv_memory.asave().await?;
            rethrow = Some(err);
        } else {
            let mut meta = Map::new();
            meta.insert("phase".into(), json!("process_message_stream"));
            meta.insert("error_code".into(), json!("STREAM_ERROR"));
            meta.insert(
                "error".into(),
                Value::String(truncate_chars(&err.to_string(), 200)),
            );
            meta.insert("thread_id".into(), Value::String(thread_id.clone()));
            let _ = activity.log(
                "error",
                ActivityFields {
                    summary: t(
                        "anima.process_stream_error",
                        &[("exc", py_exception_name(&err))],
                    ),
                    meta,
                    safe: true,
                    ..Default::default()
                },
            );
            touch_last_chunk(&last_chunk);
            let chunk =
                json!({"type": "error", "code": "STREAM_ERROR", "message": "Internal error"});
            broadcast_steer_chunk(&steer_subscribers, &chunk);
            let _ = tx.send(chunk).await;
        }
    }
    // v1 1137-1164 (`finally`).
    if let Some(steer) = &active_steer {
        chat.clear_active_chat_steer(&thread_id).await;
        steer.finish();
    }
    chat.clear_active_conversation(&thread_id).await;
    chat_rewinds::clear_needs_history_if_session_created(&anima_dir, &thread_id);
    if !cycle_done && !sync_compat {
        // v1 1146-1154: an external chat recipient saves `response_interrupted` alone.
        let saved_text = if external_recipient.is_some() {
            t("anima.response_interrupted", &[])
        } else {
            interrupted_assistant_text(&partial_response)
        };
        conv_memory.append_turn("assistant", &saved_text, None, None);
        conv_memory.asave().await?;
    }
    journal_io(&journal, |j| j.close()).await?;
    if let Some(err) = rethrow {
        return Err(err);
    }
    Ok(())
}

type DeliveryMeta = Vec<(String, Value)>;

/// v1 `_resolve_chat_retry_config` (`core/anima/messaging.py` 261-282).
fn resolve_chat_retry_config(
    fallback_ctx: &fallback::FallbackContext,
    activity: &ActivityLogger,
    primary_config: &ModelConfig,
    active_config: &ModelConfig,
    reason: fallback::FailoverReason,
    allow_fallback: bool,
) -> Option<ModelConfig> {
    let message = reason.value().replace('_', " ");
    let (_classified, hint) = fallback::classify_llm_error_message(&message);
    fallback::report_capacity_block(fallback_ctx, active_config, reason, &hint);
    if !allow_fallback {
        return None;
    }
    let retry_config =
        fallback::resolve_effective_model_config(primary_config, fallback_ctx, &HashSet::new());
    if fallback::same_effective_model(&retry_config, active_config) {
        return None;
    }
    fallback::log_model_fallback(
        fallback_ctx,
        activity,
        primary_config,
        &retry_config,
        "chat",
        "runtime_retry",
    );
    Some(retry_config)
}

fn failover_reason_from_str(value: &str) -> Option<fallback::FailoverReason> {
    use fallback::FailoverReason as R;
    Some(match value {
        "auth" => R::Auth,
        "billing" => R::Billing,
        "quota_exhausted" => R::QuotaExhausted,
        "rate_limit" => R::RateLimit,
        "overloaded" => R::Overloaded,
        "context_overflow" => R::ContextOverflow,
        "payload_too_large" => R::PayloadTooLarge,
        "content_policy" => R::ContentPolicy,
        "timeout" => R::Timeout,
        "network" => R::Network,
        "server_error" => R::ServerError,
        "invalid_request" => R::InvalidRequest,
        "model_unavailable" => R::ModelUnavailable,
        "unknown" => R::Unknown,
        _ => return None,
    })
}

/// v1 `_chat_fallback_reason_from_result` (`core/anima/messaging.py` 92-110).
fn chat_fallback_reason_from_result(result: &Value) -> Option<fallback::FailoverReason> {
    if result.get("stop_kind").and_then(Value::as_str) == Some("interrupted") {
        return None;
    }
    if let Some(raw_reason) = result.get("reason").and_then(Value::as_str)
        && let Some(reason) = failover_reason_from_str(raw_reason)
    {
        let summary = result.get("summary").and_then(Value::as_str).unwrap_or("");
        let message = format!("{} {summary}", reason.value().replace('_', " "));
        let (_classified, hint) = fallback::classify_llm_error_message(&message);
        return hint.fallback_ok.then_some(reason);
    }
    let summary = result.get("summary").and_then(Value::as_str).unwrap_or("");
    let (reason, hint) = fallback::classify_llm_error_message(summary);
    if reason == fallback::FailoverReason::Unknown
        && result.get("action").and_then(Value::as_str) != Some("error")
    {
        return None;
    }
    hint.fallback_ok.then_some(reason)
}

/// v1 `_run_chat_stream_with_fallback` (`core/anima/messaging.py` 285-361): stream one chat
/// cycle and swap to a different effective model once on a fallback-safe provider failure
/// that produced no payload yet.
#[allow(clippy::too_many_arguments)]
async fn run_chat_cycle_stream_with_fallback(
    base_spec: CycleSpec,
    deps: CycleDeps,
    fallback_ctx: fallback::FallbackContext,
    primary_config: ModelConfig,
    initial_active_config: ModelConfig,
    activity: ActivityLogger,
    tx: tokio::sync::mpsc::Sender<Value>,
    injection: Option<Arc<MessageInjector>>,
) -> Result<()> {
    let mut current_config = initial_active_config;
    let allow_fallback = crate::rt::runtime::cycle::goal_fallback_allowed(
        &base_spec.data_dir,
        &base_spec.trigger,
    );
    let mut attempted: HashSet<fallback::EffectiveModelKey> = HashSet::new();
    loop {
        attempted.insert(fallback::effective_model_key(&current_config));
        let mut spec = base_spec.clone();
        spec.model_config_override = Some(current_config.clone());
        let (attempt_tx, mut attempt_rx) = tokio::sync::mpsc::channel::<Value>(16);
        let attempt_deps = deps.clone();
        let attempt_injection = injection.clone();
        let attempt_task = tokio::spawn(async move {
            crate::rt::runtime::cycle_stream::run_cycle_streaming_with_injection(
                spec,
                attempt_deps,
                attempt_tx,
                attempt_injection,
            )
            .await
        });
        let mut emitted_payload = false;
        let mut retry_config = None;
        let mut interrupted_attempt = false;
        while let Some(chunk) = attempt_rx.recv().await {
            let chunk_type = chunk.get("type").and_then(Value::as_str).unwrap_or("");
            let reason = if chunk_type == "error" {
                match chunk.get("reason").and_then(Value::as_str) {
                    Some(raw) if !raw.is_empty() => failover_reason_from_str(raw).or_else(|| {
                        let message = chunk.get("message").and_then(Value::as_str).unwrap_or("");
                        let (reason, _hint) = fallback::classify_llm_error_message(message);
                        Some(reason)
                    }),
                    _ => {
                        let message = chunk.get("message").and_then(Value::as_str).unwrap_or("");
                        let (reason, _hint) = fallback::classify_llm_error_message(message);
                        Some(reason)
                    }
                }
            } else if chunk_type == "cycle_done" {
                chunk
                    .get("cycle_result")
                    .and_then(chat_fallback_reason_from_result)
            } else {
                None
            };
            if matches!(chunk_type, "cycle_done")
                && chunk
                    .get("cycle_result")
                    .and_then(|result| result.get("stop_kind"))
                    .and_then(Value::as_str)
                    == Some("interrupted")
            {
                interrupted_attempt = true;
            }
            if !emitted_payload
                && let Some(reason) = reason
                && let Some(candidate) = resolve_chat_retry_config(
                    &fallback_ctx,
                    &activity,
                    &primary_config,
                    &current_config,
                    reason,
                    allow_fallback,
                )
            {
                let key = fallback::effective_model_key(&candidate);
                if !attempted.contains(&key) {
                    retry_config = Some(candidate);
                    break;
                }
            }
            if matches!(chunk_type, "text_delta" | "tool_start" | "tool_end") {
                emitted_payload = true;
            }
            let _ = tx.send(chunk).await;
        }
        let attempt_result = attempt_task
            .await
            .map_err(|err| anyhow::anyhow!("chat cycle task join: {err}"))?;
        if let Some(next) = retry_config {
            current_config = next;
            continue;
        }
        if !interrupted_attempt
            && let Err(err) = &attempt_result
            && !emitted_payload
        {
            let (reason, hint) = fallback::classify_llm_error_message(&err.to_string());
            if hint.fallback_ok
                && let Some(candidate) = resolve_chat_retry_config(
                    &fallback_ctx,
                    &activity,
                    &primary_config,
                    &current_config,
                    reason,
                    allow_fallback,
                )
            {
                let key = fallback::effective_model_key(&candidate);
                if !attempted.contains(&key) {
                    current_config = candidate;
                    continue;
                }
            }
        }
        return attempt_result.map(|_result| ());
    }
}

/// v1 `_resolve_chat_external_recipient` (`core/anima/messaging.py` 540-574).
fn resolve_chat_external_recipient(
    anima_dir: &Path,
    data_dir: &Path,
    config: &crate::rt::config::Config,
    from_person: &str,
    source: &str,
) -> Option<crate::rt::comms::recipients::ResolvedRecipient> {
    let anima_name = anima_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if from_person.is_empty()
        || matches!(from_person, "human" | "user" | "system")
        || from_person == anima_name
    {
        return None;
    }
    if !source.is_empty() && crate::rt::messenger::EXTERNAL_PLATFORM_SOURCES.contains(&source) {
        return None;
    }
    if !config.external_messaging.chat_dm_redirect {
        return None;
    }
    let mut known_animas = std::collections::BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(data_dir.join("animas")) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                known_animas.insert(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    match crate::rt::comms::recipients::resolve_recipient(
        from_person,
        &known_animas,
        &config.external_messaging,
    ) {
        Ok(resolved) if !resolved.is_internal => Some(resolved),
        _ => None,
    }
}

fn delivery_via_label(via: &str) -> String {
    if via == "slack" {
        t("anima.delivery_via_slack", &[])
    } else if via == "chatwork" {
        t("anima.delivery_via_chatwork", &[])
    } else {
        t("anima.delivery_via_external", &[])
    }
}

/// v1 `_send_chat_reply_via_resolved`: deliver via the shared external sender and return the
/// chat-safe display notice plus its delivery metadata.
async fn send_chat_reply_via_resolved(
    data_dir: &Path,
    extra_env: &[(String, String)],
    resolved: &crate::rt::comms::recipients::ResolvedRecipient,
    anima_name: &str,
    to_person: &str,
    content: &str,
) -> (String, DeliveryMeta) {
    let env: std::collections::BTreeMap<String, String> = extra_env.iter().cloned().collect();
    let data_dir = data_dir.to_path_buf();
    let fallback_channel = resolved.channel.clone();
    let resolved = resolved.clone();
    let anima_name = anima_name.to_string();
    let content = content.to_string();
    let raw = tokio::task::spawn_blocking(move || {
        crate::rt::comms::external::send_external(
            &data_dir,
            &env,
            &resolved,
            &content,
            &anima_name,
            &anima_name,
        )
    })
    .await
    .unwrap_or_default();
    let parsed: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
    let channel = parsed
        .get("channel")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            if fallback_channel.is_empty() {
                "external".to_string()
            } else {
                fallback_channel
            }
        })
        .to_lowercase();
    let via_label = delivery_via_label(&channel);
    let sent = parsed.get("status").and_then(Value::as_str) == Some("sent");
    let notice = if sent {
        t(
            "anima.chat_reply_sent_via_external",
            &[("to", to_person), ("via", &via_label)],
        )
    } else {
        t(
            "anima.chat_reply_delivery_failed",
            &[("to", to_person), ("via", &via_label)],
        )
    };
    let meta = vec![
        ("delivery_via".to_string(), Value::String(channel)),
        (
            "delivery_target".to_string(),
            Value::String(to_person.to_string()),
        ),
        (
            "delivery_status".to_string(),
            Value::String(if sent { "sent" } else { "failed" }.to_string()),
        ),
        ("display_only".to_string(), Value::Bool(true)),
    ];
    (notice, meta)
}

/// v1 `_sync_interactive_bootstrap_state`: persist `completed`/`needs_repair` status after
/// chat-driven bootstrap changes, without the derived `needs_*` flags. Errors are swallowed.
fn sync_interactive_bootstrap_state(anima_dir: &Path) {
    let status = crate::rt::settings_store::get_bootstrap_status(anima_dir);
    let state = status.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "completed" || state == "needs_repair" {
        let payload: Map<String, Value> = status
            .into_iter()
            .filter(|(key, _)| !key.starts_with("needs_"))
            .collect();
        let _ = crate::api::write_bootstrap_state(anima_dir, Value::Object(payload));
    }
}

/// Python `str(value or "")` for a JSON value: `None` when the value is falsy.
fn py_truthy_str(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null | Value::Bool(false) => None,
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        Value::Number(n) if n.as_f64() == Some(0.0) => None,
        Value::Array(items) if items.is_empty() => None,
        Value::Object(map) if map.is_empty() => None,
        other => Some(crate::rt::internal_api::validation::py_repr(other)),
    }
}

/// v1 `_chat_cycle_isolated` (messaging.py 424-446): whether a streamed result belongs to
/// this chat turn, with the meta v1 logs when it does not (v1 key order).
fn chat_cycle_isolated(
    cycle_result: &Map<String, Value>,
    expected_trigger: &str,
    thread_id: &str,
) -> (bool, Map<String, Value>) {
    let actual_trigger = py_truthy_str(cycle_result.get("trigger")).unwrap_or_default();
    let actual_session_type =
        py_truthy_str(cycle_result.get("session_type")).unwrap_or_else(|| {
            crate::rt::prompt::priming::engine::resolve_runtime_session_type(&actual_trigger)
                .to_string()
        });
    let actual_thread_id =
        py_truthy_str(cycle_result.get("thread_id")).unwrap_or_else(|| thread_id.to_string());
    let mut meta = Map::new();
    meta.insert("expected_trigger".into(), json!(expected_trigger));
    meta.insert("actual_trigger".into(), json!(actual_trigger));
    meta.insert("actual_session_type".into(), json!(actual_session_type));
    meta.insert("expected_thread_id".into(), json!(thread_id));
    meta.insert("actual_thread_id".into(), json!(actual_thread_id));
    meta.insert(
        "request_id".into(),
        json!(py_truthy_str(cycle_result.get("request_id")).unwrap_or_default()),
    );
    meta.insert(
        "tool_session_id".into(),
        json!(py_truthy_str(cycle_result.get("tool_session_id")).unwrap_or_default()),
    );
    let ok = actual_trigger == expected_trigger
        && actual_session_type == "chat"
        && actual_thread_id == thread_id;
    (ok, meta)
}

/// v1 1149-1154: the assistant turn saved when `cycle_done` never arrived.
fn interrupted_assistant_text(partial_response: &str) -> String {
    if partial_response.is_empty() {
        t("anima.response_interrupted", &[])
    } else {
        format!(
            "{partial_response}{}",
            t("anima.response_interrupted_prefix", &[])
        )
    }
}

/// v1 logs `type(exc).__name__`; the nearest Python class for a Rust failure.
fn py_exception_name(err: &anyhow::Error) -> &'static str {
    if err.chain().any(|cause| cause.is::<std::io::Error>()) {
        "OSError"
    } else if err.chain().any(|cause| cause.is::<serde_json::Error>()) {
        "JSONDecodeError"
    } else {
        "RuntimeError"
    }
}

fn validate_thread_id(thread_id: &str) -> Result<()> {
    let valid_len = (1..=36).contains(&thread_id.chars().count());
    let valid_chars = thread_id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
    if !valid_len || !valid_chars {
        bail!(
            "Invalid thread_id: {}. Must be 1-36 alphanumeric, underscore, or hyphen characters.",
            crate::web_channels::py_repr(thread_id)
        );
    }
    Ok(())
}

/// One journal operation on the blocking pool (v1 `await asyncio.to_thread(journal.…)`).
async fn journal_io<F>(journal: &Arc<std::sync::Mutex<StreamingJournal>>, op: F) -> Result<()>
where
    F: FnOnce(&mut StreamingJournal) -> Result<()> + Send + 'static,
{
    let journal = Arc::clone(journal);
    let (result, captured) = tokio::task::spawn_blocking(move || {
        let result = op(&mut journal.lock().unwrap());
        // The test capture of finalized journals is per thread; hand it back to the caller's.
        #[cfg(test)]
        let captured = crate::rt::runtime::journal::capture::take_finalized();
        #[cfg(not(test))]
        let captured: Vec<String> = Vec::new();
        (result, captured)
    })
    .await
    .context("journal write task")?;
    #[cfg(test)]
    for contents in captured {
        crate::rt::runtime::journal::capture::push_finalized(contents);
    }
    #[cfg(not(test))]
    let _ = captured;
    result
}

pub(crate) fn chat_clock(ctx: &ChatContext) -> Clock {
    if let Some(clock) = ctx.spec.clock.clone() {
        return clock;
    }
    if let Some(now) = ctx.spec.fixed_now {
        return Arc::new(move || now);
    }
    Arc::new(crate::rt::state::now_local)
}

fn value_is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(true),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// v1 `_log_human_conversation`: shared user conversation log under `shared/users/`.
fn log_human_conversation(
    anima_dir: &std::path::Path,
    data_dir: &std::path::Path,
    content: &str,
    from_person: &str,
    thread_id: &str,
    clock: &Clock,
) {
    let anima_name = anima_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if from_person.is_empty() || from_person == "system" || from_person == anima_name {
        return;
    }
    if is_anima_name(data_dir, from_person) {
        return;
    }
    let Some(root) = anima_dir.parent().and_then(|parent| parent.parent()) else {
        return;
    };
    let shared_dir = root
        .join("shared")
        .join("users")
        .join(from_person)
        .join("conversations");
    if std::fs::create_dir_all(&shared_dir).is_err() {
        return;
    }
    let now = (clock)();
    let date = now.date_naive().format("%Y-%m-%d").to_string();
    let log_file = shared_dir.join(format!("{date}.jsonl"));
    let mut record = Map::new();
    record.insert("ts".into(), Value::String(format_iso(&now)));
    record.insert("anima".into(), Value::String(anima_name.to_string()));
    record.insert("content".into(), Value::String(content.to_string()));
    record.insert("thread_id".into(), Value::String(thread_id.to_string()));
    let _ = append_jsonl_locked(&log_file, Some(&Value::Object(record)), None, false, false);
}

/// v1 `is_anima_name` (`core/anima/roster.py`): anima dirs plus config.json keys.
fn is_anima_name(data_dir: &std::path::Path, name: &str) -> bool {
    let animas_dir = data_dir.join("animas");
    if let Ok(entries) = std::fs::read_dir(&animas_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir()
                && !entry.file_name().to_string_lossy().starts_with('.')
                && entry.file_name().to_string_lossy() == name
            {
                return true;
            }
        }
    }
    let config_path = data_dir.join("config.json");
    let Ok(raw) = std::fs::read_to_string(config_path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    value
        .get("animas")
        .and_then(Value::as_object)
        .map(|animas| animas.contains_key(name))
        .unwrap_or(false)
}

/// v1 `process_message` (the blocking caller): runs the stream with `_sync_compat=True`,
/// drains it while capturing the final `cycle_done.cycle_result`, and returns the reply text.
pub async fn process_message(
    chat: &AnimaChat,
    ctx: &ChatContext,
    msg: ChatMessage,
) -> Result<String> {
    let result = process_message_with_deps(chat, ctx, msg, CycleDeps::production()).await?;
    Ok(result
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

/// Non-streaming runtime contract (`task_runner.py` 290-350): returns the whole
/// `cycle_result` dict instead of only its summary (`include_cycle_result=True`).
pub async fn process_message_cycle_result(
    chat: &AnimaChat,
    ctx: &ChatContext,
    msg: ChatMessage,
) -> Result<Value> {
    process_message_with_deps(chat, ctx, msg, CycleDeps::production()).await
}

pub(crate) async fn process_message_with_deps(
    chat: &AnimaChat,
    ctx: &ChatContext,
    msg: ChatMessage,
    deps: CycleDeps,
) -> Result<Value> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
    let mut future = Box::pin(process_message_stream_with(chat, ctx, msg, tx, deps, true));
    let mut cycle_result: Option<Value> = None;
    let stream_result = loop {
        tokio::select! {
            result = &mut future => break result,
            item = rx.recv() => {
                if let Some(chunk) = item {
                    capture_cycle_result(&chunk, &mut cycle_result);
                }
            }
        }
    };
    while let Ok(chunk) = rx.try_recv() {
        capture_cycle_result(&chunk, &mut cycle_result);
    }
    stream_result?;
    cycle_result.ok_or_else(|| anyhow::anyhow!("Chat stream ended without a cycle result"))
}

fn capture_cycle_result(chunk: &Value, cycle_result: &mut Option<Value>) {
    if chunk.get("type").and_then(Value::as_str) == Some("cycle_done")
        && let Some(raw_result) = chunk.get("cycle_result")
        && raw_result.is_object()
    {
        *cycle_result = Some(raw_result.clone());
    }
}

/// v1 `process_greet`: generate one visit/first-meeting greeting without history.
pub async fn process_greet(
    chat: &AnimaChat,
    ctx: &ChatContext,
    mode: &str,
    user_name: &str,
    user_id: &str,
) -> Result<Value> {
    process_greet_with(chat, ctx, mode, user_name, user_id, CycleDeps::production()).await
}

/// `process_greet` with injectable cycle dependencies (tests).
pub(crate) async fn process_greet_with(
    chat: &AnimaChat,
    ctx: &ChatContext,
    mode: &str,
    user_name: &str,
    user_id: &str,
    deps: CycleDeps,
) -> Result<Value> {
    let anima_dir = ctx.spec.anima_dir.clone();
    let data_dir = ctx.spec.data_dir.clone();
    let thread_id = "default";
    let is_first_meeting = mode == "first_meeting";

    let lock = chat.thread_lock(thread_id).await;
    let _thread_guard = lock.lock().await;
    let _active_thread = chat.start_active(thread_id);

    let prev_status = chat.slot_status("conversation:default", "idle");
    let prev_task = chat.slot_task("conversation:default", "");

    // v1 1190-1204: build the greeting prompt from the current primary status/task.
    let prompt = if is_first_meeting {
        let name = if user_name.is_empty() {
            t("anima.first_meeting_default_user", &[])
        } else {
            user_name.to_string()
        };
        crate::rt::assets::prompt("first_meeting", &[("user_name", &name)]).unwrap_or_default()
    } else {
        let primary_status = chat.primary_status();
        let status_text = if primary_status != "idle" {
            primary_status
        } else {
            t("anima.status_idle", &[])
        };
        let primary_task = chat.primary_task();
        let task_text = if primary_task.is_empty() {
            t("anima.task_none", &[])
        } else {
            primary_task
        };
        crate::rt::assets::prompt(
            "greet",
            &[("status", &status_text), ("active_label", &task_text)],
        )
        .unwrap_or_default()
    };

    chat.set_slot_pair("conversation:default", "greeting", "Greeting user");

    let model_config = crate::rt::config::load_model_config_in(&data_dir, &anima_dir)?;
    let clock = chat_clock(ctx);
    let activity = ActivityLogger::with_clock_arc(&anima_dir, clock.clone());
    let helper = crate::web_conversation_ops::production_helper(
        data_dir.clone(),
        ctx.spec.extra_env.clone(),
        anima_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string),
    );
    let conv_memory = ConversationMemory::new(&anima_dir, model_config.clone(), thread_id, helper)
        .with_clock(clock.clone())
        .with_data_dir(&data_dir);

    // v1 1214-1224: a first meeting reuses an existing assistant turn before marking.
    if is_first_meeting {
        let state = conv_memory.load();
        if let Some(existing) = state
            .turns
            .iter()
            .rev()
            .find(|turn| turn.role == "assistant")
        {
            return Ok(json!({
                "response": existing.content,
                "emotion": "neutral",
                "cached": true,
            }));
        }
    }

    // v1 1226-1228: marker turn and persistence happen before the `try` block.
    let marker = if is_first_meeting {
        t("anima.first_meeting_marker", &[])
    } else {
        t("anima.visit_desk", &[])
    };
    conv_memory.append_turn("system", &marker, None, None);
    conv_memory.asave().await?;

    let result: Result<Value> = async {
        chat.interrupt_flag(thread_id)
            .store(false, Ordering::SeqCst);
        let mut spec = ctx.spec.clone();
        spec.prompt = prompt;
        spec.trigger = if is_first_meeting {
            "greet:first_meeting".to_string()
        } else {
            "greet:user".to_string()
        };
        spec.thread_id = thread_id.to_string();
        spec.prior_messages = Vec::new();
        spec.message_intent = String::new();
        spec.model_config_override = Some(model_config);
        spec.interrupt = Some(chat.interrupt_flag(thread_id));
        let cycle_result = crate::rt::runtime::cycle::run_cycle_with(spec, deps).await?;
        let (clean_text, emotion) =
            crate::rt::runtime::chat_media::extract_emotion(&cycle_result.summary);
        conv_memory.append_turn("assistant", &clean_text, None, None);
        conv_memory.asave().await?;
        if is_first_meeting {
            let to_person = if user_id.is_empty() {
                user_name.to_string()
            } else {
                user_id.to_string()
            };
            let mut meta = Map::new();
            meta.insert("thread_id".into(), json!("default"));
            meta.insert("greet_mode".into(), json!("first_meeting"));
            meta.insert("request_id".into(), json!(cycle_result.request_id));
            activity.log(
                "response_sent",
                ActivityFields {
                    content: clean_text.clone(),
                    to_person,
                    channel: "chat".to_string(),
                    summary: truncate_chars(&clean_text, 200),
                    meta,
                    ..Default::default()
                },
            )?;
        }
        Ok(json!({
            "response": clean_text,
            "emotion": emotion,
            "cached": false,
        }))
    }
    .await;

    match result {
        Ok(value) => {
            chat.set_slot_pair("conversation:default", &prev_status, &prev_task);
            Ok(value)
        }
        Err(err) => {
            conv_memory.append_turn("assistant", &t("anima.greeting_error", &[]), None, None);
            let save_result = conv_memory.asave().await;
            chat.set_slot_pair("conversation:default", &prev_status, &prev_task);
            save_result?;
            Err(err)
        }
    }
}

// CY5a-2d: runtime `ChatBackend` wiring (2c) and golden (`scripts/golden/chat_run.py`, 2e).
#[cfg(test)]
#[path = "chat_tests.rs"]
mod chat_tests;

#[cfg(test)]
#[path = "chat_golden_tests.rs"]
mod chat_golden_tests;
