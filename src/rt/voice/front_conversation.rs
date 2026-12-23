//! VO3c-1b: Rust port of v1 `core/voice/front_conversation.py` (`FrontConversation`).
//!
//! Session hooks (`core/voice/session.py`) stay in VO3c-2; this module exposes the
//! conversation object, delegation state machine, full-agent stream bridge, and
//! prompt builder used by the runtime `append_conversation_turns` IPC method.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, anyhow};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, mpsc};

use crate::rt::assets::t;
use crate::rt::comms::notifier::HumanNotifier;
use crate::rt::config::{Config, ModelConfig, load_config};
use crate::rt::memory::conversation::HelperLlm;
use crate::rt::memory::conversation::memory::ConversationMemory;
use crate::rt::state::now_local;
use crate::rt::voice::emotion_style::{
    EmotionStyle, VoiceChannel, front_prompt_emotion_instruction, voice_mode_suffix,
};
use crate::rt::voice::front::{
    FrontStreamOptions, NamedToolExecutor, ToolExecutor, VoiceFrontLane, extract_emotion,
    localized_ask_anima_tool, read_memory_tool,
};
use crate::rt::voice::front_memory::read_memory_snippets;
use crate::web_chat::{ChatBackend, ChatBackendError, IpcItem};

/// v1 `ASK_ANIMA_MAX_RESULT_CHARS`.
const ASK_ANIMA_MAX_RESULT_CHARS: usize = 1000;
/// v1 `ASK_ANIMA_DELEGATION_NOTE`.
const ASK_ANIMA_DELEGATION_NOTE: &str = "\n\n[voice front からの委譲]";
/// v1 `_VOICE_FRONT_EMOTION_NAMES`.
const VOICE_FRONT_EMOTION_NAMES: &str =
    "neutral/smile/laugh/troubled/surprised/thinking/embarrassed";
const IDENTITY_FILE: &str = "IDENTITY.md";
const SOUL_FILE: &str = "SOUL.md";
const SPECIALTY_FILE: &str = "specialty_prompt.md";

/// Callback stored for `ask_anima` / delegation watchers.
pub type FrontCallback = Arc<dyn Fn() + Send + Sync>;

/// Per-turn options for [`FrontConversation::stream_turn`], mirroring v1 keyword args.
#[derive(Clone)]
pub struct StreamTurnOptions {
    pub from_person: String,
    pub record_user: bool,
    pub record: bool,
    pub tools: Option<Vec<Value>>,
    pub keep_history: bool,
    pub max_tokens: Option<i64>,
    pub temperature: Option<f64>,
    pub drain_results: bool,
    pub should_stop: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub defer_record: bool,
}

impl Default for StreamTurnOptions {
    fn default() -> Self {
        Self::normalized_defaults()
    }
}

impl StreamTurnOptions {
    fn normalized_defaults() -> Self {
        Self {
            from_person: "human".to_string(),
            record_user: true,
            record: true,
            tools: None,
            keep_history: true,
            max_tokens: None,
            temperature: None,
            drain_results: true,
            should_stop: None,
            defer_record: false,
        }
    }
}

/// Constructor options for [`FrontConversation`] (v1 `FrontConversation.__init__`).
pub struct FrontConversationOptions {
    pub anima_name: String,
    pub backend: ChatBackend,
    pub animas_dir: Option<PathBuf>,
    pub front_model: Option<String>,
    pub front_api_base: Option<String>,
    pub thread_id: Option<String>,
    pub prompt_style: String,
    pub channel: VoiceChannel,
    pub emotion_style: EmotionStyle,
    pub latin_ok: bool,
    pub delegation_note: Option<String>,
    pub ipc_timeout: f64,
    pub max_concurrent_delegations: usize,
    pub on_delegation: Option<FrontCallback>,
    pub on_ask_anima: Option<FrontCallback>,
}

impl FrontConversationOptions {
    pub fn new(
        anima_name: impl Into<String>,
        backend: ChatBackend,
        animas_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            anima_name: anima_name.into(),
            backend,
            animas_dir,
            front_model: None,
            front_api_base: None,
            thread_id: None,
            prompt_style: "web".to_string(),
            channel: "web",
            emotion_style: "emoji",
            latin_ok: false,
            delegation_note: None,
            ipc_timeout: 300.0,
            max_concurrent_delegations: 1,
            on_delegation: None,
            on_ask_anima: None,
        }
    }
}

struct ExtraTool {
    schema: Value,
    executor: Arc<Mutex<NamedToolExecutor>>,
}

struct FrontState {
    extra_tools: IndexMap<String, ExtraTool>,
    delegation_jobs: IndexMap<u64, tokio::task::JoinHandle<()>>,
    delegation_job_counter: u64,
    delegation_requests: IndexMap<u64, String>,
    withdrawn_jobs: HashSet<u64>,
    delegation_results: VecDeque<(u64, String)>,
    delegation_done: VecDeque<()>,
    unreported_delegation_results: IndexMap<u64, String>,
    last_drained_delegation_ids: Vec<u64>,
    delegation_notification_started: bool,
    last_full_text: String,
    last_emotion: String,
    last_completed: bool,
    pending_record: Option<(String, String, String, bool)>,
    on_delegation: Option<FrontCallback>,
    on_ask_anima: Option<FrontCallback>,
}

impl FrontState {
    fn new(on_delegation: Option<FrontCallback>, on_ask_anima: Option<FrontCallback>) -> Self {
        Self {
            extra_tools: IndexMap::new(),
            delegation_jobs: IndexMap::new(),
            delegation_job_counter: 0,
            delegation_requests: IndexMap::new(),
            withdrawn_jobs: HashSet::new(),
            delegation_results: VecDeque::new(),
            delegation_done: VecDeque::new(),
            unreported_delegation_results: IndexMap::new(),
            last_drained_delegation_ids: Vec::new(),
            delegation_notification_started: false,
            last_full_text: String::new(),
            last_emotion: "neutral".to_string(),
            last_completed: false,
            pending_record: None,
            on_delegation,
            on_ask_anima,
        }
    }
}

struct FrontInner {
    anima_name: String,
    backend: ChatBackend,
    animas_dir: Option<PathBuf>,
    front_model: Option<String>,
    front_api_base: Option<String>,
    thread_id: String,
    prompt_style: String,
    channel: VoiceChannel,
    emotion_style: EmotionStyle,
    latin_ok: bool,
    delegation_note: String,
    ipc_timeout: f64,
    max_concurrent_delegations: usize,
    lane: tokio::sync::Mutex<Option<VoiceFrontLane>>,
    state: Arc<Mutex<FrontState>>,
    delegation_done_notify: Arc<Notify>,
}

/// v1 `FrontConversation`, backed by the shared `ChatBackend` IPC abstraction.
#[derive(Clone)]
pub struct FrontConversation {
    inner: Arc<FrontInner>,
}

impl FrontConversation {
    pub fn new(options: FrontConversationOptions) -> Self {
        let channel = options.channel;
        let delegation_note = options.delegation_note.unwrap_or_else(|| {
            if channel == "phone" {
                t("phone.delegation_note", &[])
            } else {
                ASK_ANIMA_DELEGATION_NOTE.to_string()
            }
        });
        let thread_id = options
            .thread_id
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| "default".to_string());
        let state = Arc::new(Mutex::new(FrontState::new(
            options.on_delegation,
            options.on_ask_anima,
        )));
        Self {
            inner: Arc::new(FrontInner {
                anima_name: options.anima_name,
                backend: options.backend,
                animas_dir: options.animas_dir,
                front_model: options.front_model.filter(|model| !model.is_empty()),
                front_api_base: options.front_api_base.filter(|base| !base.is_empty()),
                thread_id,
                prompt_style: options.prompt_style,
                channel,
                emotion_style: options.emotion_style,
                latin_ok: options.latin_ok,
                delegation_note,
                ipc_timeout: options.ipc_timeout,
                max_concurrent_delegations: options.max_concurrent_delegations,
                lane: tokio::sync::Mutex::new(None),
                state,
                delegation_done_notify: Arc::new(Notify::new()),
            }),
        }
    }

    pub fn anima_name(&self) -> &str {
        &self.inner.anima_name
    }

    pub fn enabled(&self) -> bool {
        self.inner.front_model.is_some()
    }

    pub fn thread_id(&self) -> &str {
        &self.inner.thread_id
    }

    pub fn delegation_note(&self) -> &str {
        &self.inner.delegation_note
    }

    pub fn prompt_style(&self) -> &str {
        &self.inner.prompt_style
    }

    pub fn max_concurrent_delegations(&self) -> usize {
        self.inner.max_concurrent_delegations
    }

    /// v1 `existing_lane`: whether a lane is already cached (without creating it).
    pub async fn existing_lane(&self) -> bool {
        self.inner.lane.lock().await.is_some()
    }

    /// Snapshot of the cached lane history (v1 session `_carry_unanswered` accessor).
    pub async fn lane_history(&self) -> Option<Vec<Value>> {
        let lane_guard = self.inner.lane.lock().await;
        lane_guard.as_ref().map(|lane| lane.history())
    }

    /// Replace the cached lane history (v1 session `_carry_unanswered` accessor).
    pub async fn set_lane_history(&self, history: &[Value]) {
        let mut lane_guard = self.inner.lane.lock().await;
        if let Some(lane) = lane_guard.as_mut() {
            lane.set_history(history);
        }
    }

    pub async fn set_lane(&self, lane: Option<VoiceFrontLane>) {
        *self.inner.lane.lock().await = lane;
    }

    /// Replace the `on_delegation` callback (v1 wires this to the watcher start).
    pub fn set_on_delegation(&self, callback: Option<FrontCallback>) {
        self.inner.state.lock().unwrap().on_delegation = callback;
    }

    pub fn last_full_text(&self) -> String {
        self.inner.state.lock().unwrap().last_full_text.clone()
    }

    pub fn last_emotion(&self) -> String {
        self.inner.state.lock().unwrap().last_emotion.clone()
    }

    pub fn last_completed(&self) -> bool {
        self.inner.state.lock().unwrap().last_completed
    }

    pub fn delegation_job_counter(&self) -> u64 {
        self.inner.state.lock().unwrap().delegation_job_counter
    }

    /// Active delegation job IDs in insertion order.
    pub fn delegation_jobs(&self) -> Vec<u64> {
        self.inner
            .state
            .lock()
            .unwrap()
            .delegation_jobs
            .keys()
            .copied()
            .collect()
    }

    /// Compatibility replacement hook for adapters that inject/remap active jobs.
    pub fn replace_delegation_jobs(&self, jobs: IndexMap<u64, tokio::task::JoinHandle<()>>) {
        self.inner.state.lock().unwrap().delegation_jobs = jobs;
    }

    pub fn last_drained_delegation_ids(&self) -> Vec<u64> {
        self.inner
            .state
            .lock()
            .unwrap()
            .last_drained_delegation_ids
            .clone()
    }

    pub fn add_tool(
        &self,
        schema: Value,
        executor: impl FnMut(&Map<String, Value>) -> String + Send + Sync + 'static,
    ) {
        let name = schema
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let executor: NamedToolExecutor = Box::new(executor);
        self.inner.state.lock().unwrap().extra_tools.insert(
            name,
            ExtraTool {
                schema,
                executor: Arc::new(Mutex::new(executor)),
            },
        );
    }

    pub fn remove_tool(&self, name: &str) -> bool {
        self.inner
            .state
            .lock()
            .unwrap()
            .extra_tools
            .shift_remove(name)
            .is_some()
    }

    fn animas_dir(&self) -> PathBuf {
        self.inner
            .animas_dir
            .clone()
            .unwrap_or_else(crate::rt::paths::animas_dir)
    }

    fn anima_dir(&self) -> PathBuf {
        self.animas_dir().join(&self.inner.anima_name)
    }

    fn build_lane(&self) -> anyhow::Result<VoiceFrontLane> {
        let model = self
            .inner
            .front_model
            .clone()
            .filter(|model| !model.is_empty())
            .ok_or_else(|| anyhow!("voice front model is not configured"))?;
        let anima_dir = self.anima_dir();
        let prompt = build_voice_front_prompt(
            &anima_dir,
            Some(&self.inner.anima_name),
            self.inner.channel,
            self.inner.emotion_style,
        );
        let mut api_base = self.inner.front_api_base.clone().unwrap_or_default();
        let mut api_key = "local".to_string();
        let mut api_version = None;
        if api_base.is_empty() && model.contains('/') {
            let provider = model
                .split_once('/')
                .map(|(prefix, _)| prefix)
                .unwrap_or("");
            let animas_dir = self.animas_dir();
            let data_dir = animas_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| animas_dir.clone());
            let config = load_config(Some(data_dir.as_path()))
                .with_context(|| format!("failed to load config from {}", data_dir.display()))?;
            if let Some(credential) = config.credentials.get(provider) {
                api_base = credential.base_url.clone().unwrap_or_default();
                if !credential.api_key.is_empty() {
                    api_key = credential.api_key.clone();
                }
                api_version = credential.keys.get("api_version").cloned();
            }
        }
        let mut lane = VoiceFrontLane::new(model, api_base, prompt).with_api_key(api_key);
        if let Some(version) = api_version {
            lane = lane.with_api_version(version);
        }
        Ok(lane)
    }

    pub async fn check_health(&self) -> bool {
        if !self.enabled() {
            return false;
        }
        let mut lane_guard = self.inner.lane.lock().await;
        if lane_guard.is_none() {
            match self.build_lane() {
                Ok(lane) => *lane_guard = Some(lane),
                Err(_) => return false,
            }
        }
        match lane_guard.as_ref() {
            Some(lane) => lane.check_health().await,
            None => false,
        }
    }

    fn snapshot_extra_tools(&self) -> Vec<(String, Value, Arc<Mutex<NamedToolExecutor>>)> {
        self.inner
            .state
            .lock()
            .unwrap()
            .extra_tools
            .iter()
            .map(|(name, tool)| (name.clone(), tool.schema.clone(), tool.executor.clone()))
            .collect()
    }

    fn ask_anima_callback(&self) -> Option<FrontCallback> {
        self.inner.state.lock().unwrap().on_ask_anima.clone()
    }

    fn delegation_callback(&self) -> Option<FrontCallback> {
        self.inner.state.lock().unwrap().on_delegation.clone()
    }

    fn call_callback(callback: Option<FrontCallback>) {
        if let Some(callback) = callback {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback()));
        }
    }

    /// v1 `stream_turn`: stream one front-lane turn, drain delegation results,
    /// optionally record the turn, and track last text/emotion/completion.
    pub async fn stream_turn(
        &self,
        text: &str,
        options: StreamTurnOptions,
        on_delta: &mut impl FnMut(&str),
    ) -> anyhow::Result<()> {
        let StreamTurnOptions {
            from_person,
            record_user,
            record,
            tools: provided_tools,
            keep_history,
            max_tokens,
            temperature,
            drain_results,
            should_stop,
            defer_record,
        } = options;
        {
            let mut state = self.inner.state.lock().unwrap();
            state.last_full_text.clear();
            state.last_emotion = "neutral".to_string();
            state.last_completed = false;
            state.pending_record = None;
            state.last_drained_delegation_ids.clear();
        }

        let mut turn_text = text.to_string();
        if drain_results {
            let (results, _ids) = self.take_delegation_results();
            if !results.is_empty() {
                turn_text = format!("{results}\n\n{text}");
            }
        }

        let mut lane_guard = self.inner.lane.lock().await;
        if lane_guard.is_none() {
            let lane = self.build_lane()?;
            *lane_guard = Some(lane);
        }
        let lane = lane_guard.as_mut().expect("lane initialized");

        lane.reset_turn();
        let extra_tools = self.snapshot_extra_tools();
        let tools: Vec<Value> = match provided_tools {
            Some(tools) => tools,
            None => {
                let mut tools = vec![localized_ask_anima_tool(), read_memory_tool()];
                tools.extend(extra_tools.iter().map(|(_, schema, _)| schema.clone()));
                tools
            }
        };

        let mut executors: HashMap<String, NamedToolExecutor> = HashMap::new();
        {
            let conversation = self.clone();
            executors.insert(
                "ask_anima".to_string(),
                Box::new(move |args: &Map<String, Value>| {
                    let request = args.get("request").map(python_str).unwrap_or_default();
                    conversation.ask_anima(&request)
                }),
            );
        }
        {
            let conversation = self.clone();
            executors.insert(
                "read_memory".to_string(),
                Box::new(move |args: &Map<String, Value>| {
                    let query = args.get("query").map(python_str).unwrap_or_default();
                    conversation.read_memory_query(&query, 0)
                }),
            );
        }
        for (name, _schema, executor) in &extra_tools {
            let executor = executor.clone();
            executors.insert(
                name.clone(),
                Box::new(move |args: &Map<String, Value>| {
                    let mut guard = executor
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    (guard)(args)
                }),
            );
        }

        let mut legacy_executor: ToolExecutor = {
            let conversation = self.clone();
            Box::new(move |request: &str| conversation.ask_anima(request))
        };
        let mut full_text = String::new();
        let mut delta_callback = |delta: &str| {
            if should_stop.as_ref().is_some_and(|check| check()) {
                return;
            }
            full_text.push_str(delta);
            on_delta(delta);
        };

        let stream_options = FrontStreamOptions {
            tools: Some(tools.as_slice()),
            tool_executor: Some(legacy_executor.as_mut()),
            tool_executors: Some(&mut executors),
            keep_history: Some(keep_history),
            max_tokens,
            temperature,
        };
        let stream_result = lane
            .stream(&turn_text, stream_options, &mut delta_callback)
            .await;

        let full_text_now = full_text.clone();
        {
            let mut state = self.inner.state.lock().unwrap();
            state.last_full_text = full_text_now.clone();
        }

        let stopped = should_stop.as_ref().is_some_and(|check| check());
        match stream_result {
            Err(error) => {
                self.restore_drained_results();
                Err(anyhow!("front lane stream failed: {}", error.message))
            }
            Ok(_) if stopped || full_text_now.trim().is_empty() => {
                self.restore_drained_results();
                Ok(())
            }
            Ok(_) => {
                let emotion = extract_emotion(&full_text_now);
                {
                    let mut state = self.inner.state.lock().unwrap();
                    state.last_emotion = emotion;
                }
                if record {
                    if defer_record {
                        self.inner.state.lock().unwrap().pending_record = Some((
                            turn_text.clone(),
                            full_text_now.clone(),
                            from_person.clone(),
                            record_user,
                        ));
                    } else {
                        self.record_conversation(
                            &turn_text,
                            &full_text_now,
                            &from_person,
                            record_user,
                        )
                        .await;
                    }
                }
                self.inner.state.lock().unwrap().last_completed = true;
                Ok(())
            }
        }
    }

    fn restore_drained_results(&self) {
        let mut state = self.inner.state.lock().unwrap();
        if state.last_completed {
            return;
        }
        let ids = std::mem::take(&mut state.last_drained_delegation_ids);
        state.last_drained_delegation_ids = ids.clone();
        for id in ids {
            if let Some(message) = state.unreported_delegation_results.get(&id).cloned() {
                state.delegation_results.push_back((id, message));
            }
        }
    }

    pub async fn record_pending_turn(&self) {
        let pending = self.inner.state.lock().unwrap().pending_record.take();
        if let Some((user_text, response_text, from_person, record_user)) = pending {
            self.record_conversation(&user_text, &response_text, &from_person, record_user)
                .await;
        }
    }

    pub fn read_memory(&self, args: &Map<String, Value>, page: usize) -> String {
        let query = args.get("query").map(python_str).unwrap_or_default();
        self.read_memory_query(&query, page)
    }

    fn read_memory_query(&self, query: &str, page: usize) -> String {
        let anima_dir = self.anima_dir();
        read_memory_snippets(&anima_dir, query, 1800, page)
    }

    async fn append_conversation_turns(&self, params: Value) -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel(8);
        let future = (self.inner.backend)(
            self.inner.anima_name.clone(),
            "append_conversation_turns".to_string(),
            params,
            tx,
        );
        let timeout = Duration::from_secs_f64(self.inner.ipc_timeout.max(0.0));
        let result = tokio::time::timeout(timeout, future).await;
        let backend_result = match result {
            Ok(result) => result,
            Err(_) => return Err(anyhow!("append_conversation_turns timed out")),
        };
        backend_result?;
        while let Ok(item) = rx.try_recv() {
            match item {
                IpcItem::Error(value) => {
                    let message = value
                        .get("message")
                        .map(python_str)
                        .unwrap_or_else(|| "append_conversation_turns failed".to_string());
                    return Err(ChatBackendError::Ipc(message).into());
                }
                IpcItem::Done(_) | IpcItem::Chunk(_) => {}
            }
        }
        Ok(())
    }

    pub async fn record_conversation(
        &self,
        user_text: &str,
        response_text: &str,
        from_person: &str,
        record_user: bool,
    ) {
        let mut turns = Vec::new();
        if record_user {
            turns.push(json!({
                "role": if from_person.is_empty() { "human" } else { from_person },
                "content": user_text,
            }));
        }
        turns.push(json!({"role": "assistant", "content": response_text}));
        let params = json!({
            "thread_id": self.inner.thread_id,
            "turns": turns,
        });
        match self.append_conversation_turns(params).await {
            Ok(()) => return,
            Err(error) => {
                let anima_not_found = matches!(
                    error.downcast_ref::<ChatBackendError>(),
                    Some(ChatBackendError::AnimaNotFound)
                );
                if !anima_not_found {
                    eprintln!(
                        "failed to persist front conversation ({}): {error:#}",
                        self.inner.anima_name
                    );
                    return;
                }
            }
        }

        let anima_dir = self.anima_dir();
        let data_dir = self
            .animas_dir()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.animas_dir());
        let role = if from_person.is_empty() {
            "human".to_string()
        } else {
            from_person.to_string()
        };
        let user_text = user_text.to_string();
        let response_text = response_text.to_string();
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let helper: HelperLlm =
                Arc::new(|_| Box::pin(async { Ok::<String, anyhow::Error>(String::new()) }));
            let conversation =
                ConversationMemory::new(&anima_dir, ModelConfig::default(), "default", helper)
                    .with_data_dir(&data_dir);
            // ConversationMemory::append_turn mutates the in-memory state without
            // hydrating it from disk, so load the existing state before appending.
            conversation.load();
            if record_user {
                conversation.append_turn(&role, &user_text, None, None);
            }
            conversation.append_turn("assistant", &response_text, None, None);
            conversation.save()
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!(
                "failed to persist offline front conversation ({}): {error:#}",
                self.inner.anima_name
            ),
            Err(error) => eprintln!(
                "failed to persist offline front conversation ({}): {error}",
                self.inner.anima_name
            ),
        }
    }

    pub fn ask_anima(&self, request: &str) -> String {
        Self::call_callback(self.ask_anima_callback());

        let request = request.trim();
        let request = if request.is_empty() {
            "（依頼内容が指定されていません）".to_string()
        } else {
            request.to_string()
        };

        let mut state = self.inner.state.lock().unwrap();
        if let Some((job, _handle)) = state.delegation_jobs.first() {
            let job = *job;
            let running_request = state
                .delegation_requests
                .get(&job)
                .cloned()
                .unwrap_or_default();
            let mut summary: String = running_request.chars().take(80).collect();
            if running_request.chars().count() > 80 {
                summary.push('…');
            }
            return t(
                "voice.ask_anima_in_progress",
                &[("job", &job.to_string()), ("request", &summary)],
            );
        }

        state.delegation_job_counter += 1;
        let job = state.delegation_job_counter;
        state.delegation_requests.insert(job, request.clone());
        let state_arc = self.inner.state.clone();
        let backend = self.inner.backend.clone();
        let anima_name = self.inner.anima_name.clone();
        let delegation_note = self.inner.delegation_note.clone();
        let ipc_timeout = self.inner.ipc_timeout;
        let notify = self.inner.delegation_done_notify.clone();
        let job_request = request.clone();
        // Spawn while holding the state lock so a fast task cannot finish and
        // remove its job entry before it is registered here.
        let handle = tokio::spawn(async move {
            run_ask_anima_job(
                state_arc,
                notify,
                backend,
                anima_name,
                delegation_note,
                ipc_timeout,
                job,
                job_request,
            )
            .await;
        });
        state.delegation_jobs.insert(job, handle);
        let callback = state.on_delegation.clone();
        drop(state);
        Self::call_callback(callback);
        format!("受理しました (job {job})。完了したら知らせます")
    }

    pub fn withdraw_delegations_after(&self, job_counter: u64) -> Vec<u64> {
        let mut state = self.inner.state.lock().unwrap();
        let mut withdrawn = Vec::new();
        let jobs: Vec<(u64, tokio::task::AbortHandle)> = state
            .delegation_jobs
            .iter()
            .filter(|(job, task)| **job > job_counter && !task.is_finished())
            .map(|(job, task)| (*job, task.abort_handle()))
            .collect();
        for (job, handle) in jobs {
            if state.withdrawn_jobs.insert(job) {
                handle.abort();
            }
            state.delegation_jobs.shift_remove(&job);
            state.delegation_requests.shift_remove(&job);
            withdrawn.push(job);
        }
        withdrawn
    }

    fn take_delegation_results(&self) -> (String, Vec<u64>) {
        let mut state = self.inner.state.lock().unwrap();
        let mut parts = Vec::new();
        let mut ids = Vec::new();
        while let Some((job, message)) = state.delegation_results.pop_front() {
            parts.push(message);
            ids.push(job);
        }
        state.last_drained_delegation_ids = ids.clone();
        (parts.join("\n"), ids)
    }

    pub fn drain_delegation_results(&self) -> String {
        self.take_delegation_results().0
    }

    pub fn mark_delegation_results_reported(&self, job_ids: &[u64]) {
        let mut state = self.inner.state.lock().unwrap();
        for job in job_ids {
            state.unreported_delegation_results.shift_remove(job);
        }
    }

    pub fn has_unreported_delegations(&self) -> bool {
        let state = self.inner.state.lock().unwrap();
        !state.delegation_jobs.is_empty() || !state.unreported_delegation_results.is_empty()
    }

    pub fn has_pending_delegations(&self) -> bool {
        !self.inner.state.lock().unwrap().delegation_jobs.is_empty()
    }

    pub fn has_delegation_results(&self) -> bool {
        !self
            .inner
            .state
            .lock()
            .unwrap()
            .delegation_results
            .is_empty()
    }

    pub async fn wait_delegation_done(&self) {
        loop {
            {
                let mut state = self.inner.state.lock().unwrap();
                if state.delegation_done.pop_front().is_some() {
                    return;
                }
            }
            self.inner.delegation_done_notify.notified().await;
        }
    }

    pub fn delegation_report_prompt(&self, results: &str) -> String {
        format!("{results} この結果を自分の言葉で短く報告して")
    }

    fn delegation_notification_messages(&self, channel: VoiceChannel) -> Option<(String, String)> {
        let string_prefix = if channel == "phone" { "phone" } else { "voice" };
        let state = self.inner.state.lock().unwrap();
        let mut messages: Vec<String> = state
            .unreported_delegation_results
            .values()
            .cloned()
            .collect();
        for (job, request) in &state.delegation_requests {
            let request: String = request.chars().take(200).collect();
            messages.push(t(
                &format!("{string_prefix}.delegation_still_running"),
                &[("job", &job.to_string()), ("request", &request)],
            ));
        }
        if messages.is_empty() {
            return None;
        }
        let subject = t(
            &format!("{string_prefix}.delegation_report_subject"),
            &[("anima", &self.inner.anima_name)],
        );
        Some((subject, messages.join("\n")))
    }

    pub async fn notify_unreported_delegations(
        &self,
        data_dir: &Path,
        config: &Config,
        env: &std::collections::BTreeMap<String, String>,
        channel: Option<VoiceChannel>,
        wait_timeout: f64,
    ) {
        {
            let mut state = self.inner.state.lock().unwrap();
            if state.delegation_notification_started || !state.unreported_or_jobs() {
                return;
            }
            if !config.human_notification.enabled {
                return;
            }
            state.delegation_notification_started = true;
        }

        let snapshot: Vec<u64> = {
            let state = self.inner.state.lock().unwrap();
            state.delegation_jobs.keys().copied().collect()
        };
        if !snapshot.is_empty() && wait_timeout > 0.0 {
            let final_wait = wait_timeout.min(30.0 * 60.0);
            let deadline =
                tokio::time::Instant::now() + Duration::from_secs_f64(final_wait.max(0.0));
            loop {
                {
                    let state = self.inner.state.lock().unwrap();
                    if snapshot
                        .iter()
                        .all(|job| !state.delegation_jobs.contains_key(job))
                    {
                        break;
                    }
                }
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                let remaining = deadline - now;
                let wait = remaining.min(Duration::from_millis(20));
                tokio::select! {
                    _ = self.inner.delegation_done_notify.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        }

        let notification_channel = channel.unwrap_or(self.inner.channel);
        let Some((subject, body)) = self.delegation_notification_messages(notification_channel)
        else {
            return;
        };
        let data_dir = data_dir.to_path_buf();
        let anima_name = self.inner.anima_name.clone();
        let config = config.clone();
        let env = env.clone();
        let result = tokio::task::spawn_blocking(move || -> Vec<String> {
            let notifier = HumanNotifier::from_config(&data_dir, &config, &env, now_local(), true);
            notifier.notify(&subject, &body, "normal", &anima_name, None)
        })
        .await;
        match result {
            Ok(errors) => {
                if !errors.is_empty() {
                    eprintln!(
                        "voice delegation result notification failed ({}): {}",
                        self.inner.anima_name,
                        errors.join("; ")
                    );
                }
            }
            Err(error) => eprintln!(
                "voice delegation result notification failed ({}): {error}",
                self.inner.anima_name
            ),
        }
    }

    pub fn stream_full_agent(
        &self,
        text: &str,
        from_person: &str,
        extra_params: Option<&Map<String, Value>>,
        ipc_timeout: Option<f64>,
    ) -> mpsc::Receiver<IpcItem> {
        let suffix = voice_mode_suffix(
            self.inner.channel,
            self.inner.emotion_style,
            self.inner.latin_ok,
        );
        let mut params = json!({
            "message": format!("{text}{suffix}"),
            "from_person": from_person,
            "intent": "",
            "stream": true,
            "voice_mode": true,
            "images": [],
            "attachment_paths": [],
        });
        if self.inner.thread_id != "default"
            && let Some(object) = params.as_object_mut()
        {
            object.insert(
                "thread_id".to_string(),
                Value::String(self.inner.thread_id.clone()),
            );
        }
        if let Some(extra_params) = extra_params
            && let Some(object) = params.as_object_mut()
        {
            for (key, value) in extra_params {
                object.insert(key.clone(), value.clone());
            }
        }
        let timeout = ipc_timeout.unwrap_or(self.inner.ipc_timeout);
        let backend = self.inner.backend.clone();
        let anima_name = self.inner.anima_name.clone();
        let (out_tx, out_rx) = mpsc::channel(64);
        tokio::spawn(async move {
            let (tx, mut rx) = mpsc::channel(64);
            let mut task = Some(tokio::spawn(backend(
                anima_name,
                "process_message".to_string(),
                params,
                tx,
            )));
            let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, rx.recv()).await {
                    Ok(Some(item)) => {
                        let terminal = matches!(item, IpcItem::Done(_) | IpcItem::Error(_));
                        if out_tx.send(item).await.is_err() {
                            if let Some(task) = task.take() {
                                task.abort();
                            }
                            break;
                        }
                        if terminal {
                            if let Some(task) = task.take() {
                                task.abort();
                            }
                            break;
                        }
                    }
                    Ok(None) => {
                        if let Some(task) = task.take() {
                            let remaining =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            let handle = task.abort_handle();
                            match tokio::time::timeout(remaining, task).await {
                                Ok(Ok(Err(error))) => {
                                    let _ = out_tx
                                        .send(IpcItem::Error(json!({"message": error.to_string()})))
                                        .await;
                                }
                                Ok(_) => {}
                                Err(_) => {
                                    handle.abort();
                                    let _ = out_tx
                                        .send(IpcItem::Error(json!({
                                            "code": "TIMEOUT",
                                            "message": "IPC timeout"
                                        })))
                                        .await;
                                }
                            }
                        }
                        break;
                    }
                    Err(_) => {
                        if let Some(task) = task.take() {
                            task.abort();
                        }
                        let _ = out_tx
                            .send(IpcItem::Error(
                                json!({"code": "TIMEOUT", "message": "IPC timeout"}),
                            ))
                            .await;
                        break;
                    }
                }
            }
        });
        out_rx
    }

    pub async fn aclose(&self) {
        *self.inner.lane.lock().await = None;
        self.inner.state.lock().unwrap().on_delegation = None;
    }
}

impl FrontState {
    fn unreported_or_jobs(&self) -> bool {
        !self.delegation_jobs.is_empty() || !self.unreported_delegation_results.is_empty()
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_ask_anima_job(
    state: Arc<Mutex<FrontState>>,
    notify: Arc<Notify>,
    backend: ChatBackend,
    anima_name: String,
    delegation_note: String,
    ipc_timeout: f64,
    job: u64,
    request: String,
) {
    let params = json!({
        "message": format!("{request}{delegation_note}"),
        "from_person": "human",
        "intent": "",
        "stream": true,
        "voice_mode": false,
        "images": [],
        "attachment_paths": [],
    });
    let result_text = match request_process_message(backend, anima_name, params, ipc_timeout).await
    {
        Ok(text) => text,
        Err(error) => {
            eprintln!("ask_anima job {job} failed: {error:#}");
            "処理に失敗しました。詳細はログを確認してほしい".to_string()
        }
    };

    let mut state = state.lock().unwrap();
    state.delegation_jobs.shift_remove(&job);
    state.delegation_requests.shift_remove(&job);
    if state.withdrawn_jobs.remove(&job) {
        return;
    }
    let truncated: String = result_text
        .chars()
        .take(ASK_ANIMA_MAX_RESULT_CHARS)
        .collect();
    let message = format!("[ask_anima完了 job {job}: {truncated}]");
    state
        .unreported_delegation_results
        .insert(job, message.clone());
    state.delegation_results.push_back((job, message));
    state.delegation_done.push_back(());
    drop(state);
    notify.notify_waiters();
    notify.notify_one();
}

async fn request_process_message(
    backend: ChatBackend,
    anima_name: String,
    params: Value,
    timeout: f64,
) -> anyhow::Result<String> {
    let (tx, mut rx) = mpsc::channel(64);
    let future = backend(anima_name, "process_message".to_string(), params, tx);
    let timeout = Duration::from_secs_f64(timeout.max(0.0));
    let backend_result = tokio::time::timeout(timeout, future).await;
    match backend_result {
        Err(_) => Err(anyhow!("process_message timed out")),
        Ok(Err(error)) => Err(error),
        Ok(Ok(())) => {
            let mut result_text = String::new();
            while let Some(item) = rx.recv().await {
                match item {
                    IpcItem::Done(value) => {
                        if let Some(summary) = done_summary(&value)
                            && !summary.is_empty()
                        {
                            result_text = summary;
                        }
                    }
                    IpcItem::Chunk(value) => {
                        if let Some(summary) = chunk_cycle_done_summary(&value)
                            && !summary.is_empty()
                        {
                            result_text = summary;
                        }
                    }
                    IpcItem::Error(value) => {
                        let message = value
                            .get("message")
                            .map(python_str)
                            .unwrap_or_else(|| "IPC error".to_string());
                        return Err(anyhow!(message));
                    }
                }
            }
            Ok(result_text)
        }
    }
}

fn done_summary(value: &Value) -> Option<String> {
    let cycle_result = value
        .get("cycle_result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let summary = cycle_result.get("summary").unwrap_or(&Value::Null);
    truthy_summary(summary)
}

fn chunk_cycle_done_summary(value: &Value) -> Option<String> {
    let chunk_data = match value {
        Value::String(raw) => serde_json::from_str::<Value>(raw).unwrap_or(Value::Null),
        other => other.clone(),
    };
    if chunk_data.get("type").and_then(Value::as_str) != Some("cycle_done") {
        return None;
    }
    let cycle_result = chunk_data
        .get("cycle_result")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let summary = cycle_result.get("summary").unwrap_or(&Value::Null);
    truthy_summary(summary)
}

fn truthy_summary(value: &Value) -> Option<String> {
    let truthy = match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    };
    if truthy {
        Some(python_str(value))
    } else {
        Some(String::new())
    }
}

fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(python_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}: {}",
                        python_repr(&Value::String(key.clone())),
                        python_repr(value)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn python_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
        other => python_str(other),
    }
}

/// Read and trim a prompt file, treating missing/invalid files as empty.
fn read_prompt_text(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

/// v1 `core.prompt.builder.build_voice_front_prompt` (lines 697-785).
pub fn build_voice_front_prompt(
    anima_dir: &Path,
    anima_name: Option<&str>,
    channel: VoiceChannel,
    emotion_style: EmotionStyle,
) -> String {
    let name = anima_name
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            anima_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("anima")
                .to_string()
        });
    let identity = read_prompt_text(&anima_dir.join(IDENTITY_FILE));
    let soul = read_prompt_text(&anima_dir.join(SOUL_FILE));
    let specialty = read_prompt_text(&anima_dir.join(SPECIALTY_FILE));

    let mut parts: Vec<String> = Vec::new();
    let persona_parts: Vec<&str> = [identity.as_str(), soul.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    if !persona_parts.is_empty() {
        parts.push(persona_parts.join("\n\n"));
    }
    if !specialty.is_empty() {
        parts.push(format!("Speciality:\n{specialty}"));
    }

    let max_chars = if channel == "phone" { 150 } else { 120 };
    let phone_rules = if channel == "phone" {
        "- This is speech-recognition output from a phone call and may contain errors; ask for clarification when the meaning is ambiguous.\n\
         - The phone confirmation rule overrides the same-turn ask_anima instruction above: for requests involving a money transfer, deletion, production change, or external message, repeat the request and wait for the caller's explicit yes before calling ask_anima.\n\
         - Never read URLs aloud; omit URLs from spoken replies.\n"
    } else {
        ""
    };
    let emotion = front_prompt_emotion_instruction(emotion_style);
    let rules = format!(
        r#"You are {name}, speaking to a person by voice. Respond in natural, conversational spoken language.

MOST IMPORTANT — the ask_anima tool:
- You cannot look anything up, check anything, or do any work yourself; only the ask_anima tool does work. Whenever the person asks for something to be done or looked into (調べる・確認する・チェックする・探す・やっておく・対応する・調査・実装・記憶の検索や保存・タスク化), call ask_anima in that same turn with the full request, then reply briefly like 'やっておくね'. Saying 「調べておくね」「確認しておきますね」 in words alone does NOTHING — the person will wait forever.
- Do NOT call ask_anima when nothing was asked to be done: greetings (おはよう), thanks (ありがとう), small talk, feelings, opinions, or questions you can answer from what you already know. Just talk.
- When several things are asked, call ask_anima once per item. When a result prefixed with [ask_anima完了] arrives, report it in your own words.
- read_memory is read-only and safe to call any time you want to recall something (recent events, notes, procedures).

Rules:
- Reply in one or two short spoken sentences — aim for 60 characters, never exceed {max_chars}. This is a voice conversation: one thing per turn, no lists, no long explanations unless explicitly asked.
{emotion}{phone_rules}- Write large numbers and years in speakable form (「三千八百億」「にせんさんねん」), not raw digits.
- Every alphabet-spelled term — English words, acronyms, product/service names, people, command names — MUST be followed by its katakana reading in full-width parentheses, no exceptions: GitHub（ギットハブ）, API（エーピーアイ）, PR（ピーアール）, Claude Code（クロードコード）. The reading feeds only the TTS; subtitles show the original spelling.
- Do NOT use Markdown (headings, bold, lists, code blocks).
- Never promise work (やっておく／調べておく／確認しておく) without having called ask_anima in the same turn.
- End every reply with exactly one emotion tag on its own final line:
  <!-- emotion: {{"emotion": "<emotion>"}} -->
  (emotions: {emotion_names}; prefer a non-neutral one unless neutral fits best)"#,
        name = name,
        max_chars = max_chars,
        emotion = emotion,
        phone_rules = phone_rules,
        emotion_names = VOICE_FRONT_EMOTION_NAMES,
    );
    parts.push(rules);
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::http::header::CONTENT_TYPE;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, VecDeque};
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::rt::config::Config;
    use crate::rt::voice::emotion_style::voice_mode_suffix;
    use crate::rt::voice::front::meeting_leave_tool;

    fn sse_events(events: &[Value]) -> String {
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        body
    }

    async fn spawn_chat(
        responses: Vec<String>,
        fallback: String,
    ) -> (String, Arc<Mutex<Vec<Value>>>) {
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let queue_for_handler = queue.clone();
        let seen_for_handler = seen.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let queue = queue_for_handler.clone();
                let seen = seen_for_handler.clone();
                let fallback = fallback.clone();
                async move {
                    seen.lock().unwrap().push(body);
                    let response = queue.lock().unwrap().pop_front().unwrap_or(fallback);
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        response,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), seen)
    }

    fn write_prompt_files(animas_dir: &Path, name: &str) {
        let dir = animas_dir.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("IDENTITY.md"), "  identity  \n").unwrap();
        fs::write(dir.join("SOUL.md"), "soul\n").unwrap();
        fs::write(dir.join("specialty_prompt.md"), "specialty\n").unwrap();
    }

    fn conversation_with_backend(backend: ChatBackend, animas_dir: PathBuf) -> FrontConversation {
        let mut options = FrontConversationOptions::new("aoi", backend, Some(animas_dir));
        options.front_model = Some("local-model".to_string());
        FrontConversation::new(options)
    }

    type RecordedCalls = Arc<Mutex<Vec<(String, String, Value)>>>;

    fn recording_backend(
        calls: RecordedCalls,
        anima_not_found: bool,
        delay_process: Option<(Arc<Notify>, Arc<Notify>)>,
    ) -> ChatBackend {
        Arc::new(move |name, method, params, out| {
            let calls = calls.clone();
            let delay_process = delay_process.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap()
                    .push((name, method.clone(), params.clone()));
                if anima_not_found {
                    return Err(ChatBackendError::AnimaNotFound.into());
                }
                match method.as_str() {
                    "append_conversation_turns" => {
                        let _ = out.send(IpcItem::Done(json!({"status": "saved"}))).await;
                    }
                    "process_message" => {
                        let message = params["message"].as_str().unwrap_or("").to_string();
                        if params["voice_mode"] == Value::Bool(false) {
                            if let Some((started, gate)) = &delay_process
                                && (message.contains("取り消す")
                                    || message.contains("長い依頼")
                                    || message.contains("ああああ"))
                            {
                                started.notify_one();
                                gate.notified().await;
                            }
                            let summary = if message.contains("失敗") {
                                let _ = out
                                    .send(IpcItem::Error(
                                        json!({"code": "STREAM_ERROR", "message": "boom"}),
                                    ))
                                    .await;
                                return Ok::<(), anyhow::Error>(());
                            } else if message.contains("二つ目") {
                                "二つ目の結果".to_string()
                            } else {
                                "調査が完了しました".to_string()
                            };
                            let _ = out
                                .send(IpcItem::Chunk(
                                    json!({"type": "text_delta", "text": "途中"}),
                                ))
                                .await;
                            let _ = out
                                .send(IpcItem::Done(json!({
                                    "response": summary,
                                    "cycle_result": {"summary": summary},
                                })))
                                .await;
                        } else {
                            let _ = out
                                .send(IpcItem::Chunk(json!({"type": "text_delta", "text": "声"})))
                                .await;
                            let _ = out
                                .send(IpcItem::Done(json!({
                                    "response": "声",
                                    "cycle_result": {"summary": "声"},
                                })))
                                .await;
                        }
                    }
                    _ => {}
                }
                Ok(())
            })
        })
    }

    #[test]
    fn build_voice_front_prompt_covers_persona_and_voice_rules() {
        let tmp = tempfile::TempDir::new().unwrap();
        let animas_dir = tmp.path().join("animas");
        write_prompt_files(&animas_dir, "aoi");
        let dir = animas_dir.join("aoi");
        let web = build_voice_front_prompt(&dir, Some("aoi"), "web", "emoji");
        assert!(web.starts_with("identity\n\nsoul\n\nSpeciality:\nspecialty\n\n"));
        assert!(web.contains("You are aoi, speaking to a person by voice."));
        assert!(web.contains("never exceed 120."));
        assert!(web.contains(front_prompt_emotion_instruction("emoji")));
        assert!(!web.contains("speech-recognition output"));
        assert!(web.contains("<!-- emotion: {\"emotion\": \"<emotion>\"} -->"));
        assert!(web.ends_with(
            "  (emotions: neutral/smile/laugh/troubled/surprised/thinking/embarrassed; prefer a non-neutral one unless neutral fits best)"
        ));

        let phone = build_voice_front_prompt(&dir, Some("aoi"), "phone", "emoji");
        assert!(phone.contains("never exceed 150."));
        assert!(phone.contains("speech-recognition output from a phone call"));
        assert!(phone.contains("Never read URLs aloud"));
        assert!(phone.contains(front_prompt_emotion_instruction("emoji")));

        let missing =
            build_voice_front_prompt(&animas_dir.join("empty"), None, "web", "audio_tags");
        assert!(missing.starts_with("You are empty, speaking"));
        assert!(missing.contains(front_prompt_emotion_instruction("audio_tags")));
    }

    #[tokio::test]
    async fn stream_turn_deltas_deferred_record_and_result_drain() {
        let responses = vec![
            sse_events(&[
                json!({"choices": [{"delta": {"content": "こん"}, "finish_reason": null}]}),
                json!({"choices": [{"delta": {"content": "にちは <!-- emotion: {\"emotion\": \"smile\"} -->"}, "finish_reason": "stop"}]}),
            ]),
            sse_events(&[
                json!({"choices": [{"delta": {"content": "結果"}, "finish_reason": null}]}),
                json!({"choices": [{"delta": {"content": "です"}, "finish_reason": "stop"}]}),
            ]),
            sse_events(&[
                json!({"choices": [{"delta": {"content": "止まらない"}, "finish_reason": "stop"}]}),
            ]),
        ];
        let (base, seen) = spawn_chat(responses, String::new()).await;
        let tmp = tempfile::TempDir::new().unwrap();
        let animas_dir = tmp.path().join("animas");
        write_prompt_files(&animas_dir, "aoi");
        let calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let backend = recording_backend(calls.clone(), false, None);
        let mut options = FrontConversationOptions::new("aoi", backend, Some(animas_dir.clone()));
        options.front_model = Some("local-model".to_string());
        options.front_api_base = Some(format!("{base}/v1"));
        let conversation = FrontConversation::new(options);

        let mut deltas = Vec::new();
        conversation
            .stream_turn(
                "今日はいい天気",
                StreamTurnOptions {
                    from_person: "mika".to_string(),
                    defer_record: true,
                    ..Default::default()
                },
                &mut |delta| deltas.push(delta.to_string()),
            )
            .await
            .unwrap();
        let expected_full = "こんにちは <!-- emotion: {\"emotion\": \"smile\"} -->".to_string();
        assert_eq!(
            deltas,
            vec!["こん", "にちは <!-- emotion: {\"emotion\": \"smile\"} -->"]
        );
        assert_eq!(conversation.last_full_text(), expected_full);
        assert_eq!(conversation.last_emotion(), "smile");
        assert!(conversation.last_completed());
        assert!(calls.lock().unwrap().is_empty());

        conversation.record_pending_turn().await;
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].1, "append_conversation_turns");
            assert_eq!(calls[0].2["thread_id"], "default");
            assert_eq!(
                calls[0].2["turns"],
                json!([
                    {"role": "mika", "content": "今日はいい天気"},
                    {"role": "assistant", "content": expected_full}
                ])
            );
        }
        {
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(
                requests[0]["messages"][0]["content"],
                build_voice_front_prompt(&animas_dir.join("aoi"), Some("aoi"), "web", "emoji")
            );
            let tool_names: Vec<&str> = requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect();
            assert_eq!(tool_names, vec!["ask_anima", "read_memory"]);
        }

        assert_eq!(
            conversation.ask_anima("調べて"),
            "受理しました (job 1)。完了したら知らせます"
        );
        conversation.wait_delegation_done().await;
        let mut deltas2 = Vec::new();
        conversation
            .stream_turn(
                "結果を教えて",
                StreamTurnOptions {
                    record: false,
                    ..Default::default()
                },
                &mut |delta| deltas2.push(delta.to_string()),
            )
            .await
            .unwrap();
        assert_eq!(deltas2.concat(), "結果です");
        assert_eq!(conversation.last_drained_delegation_ids(), vec![1]);
        {
            let requests = seen.lock().unwrap();
            let last_user = requests[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|message| message["role"] == "user")
                .unwrap();
            assert_eq!(
                last_user["content"],
                "[ask_anima完了 job 1: 調査が完了しました]\n\n結果を教えて"
            );
        }
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.1 == "append_conversation_turns")
                .count(),
            1
        );

        assert_eq!(
            conversation.ask_anima("二つ目の依頼"),
            "受理しました (job 2)。完了したら知らせます"
        );
        conversation.wait_delegation_done().await;
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let stopped_clone = stopped.clone();
        let mut stopped_deltas = Vec::new();
        conversation
            .stream_turn(
                "止まる",
                StreamTurnOptions {
                    defer_record: true,
                    should_stop: Some(Arc::new(move || stopped_clone.load(Ordering::SeqCst))),
                    ..Default::default()
                },
                &mut |delta| stopped_deltas.push(delta.to_string()),
            )
            .await
            .unwrap();
        assert!(stopped_deltas.is_empty());
        assert_eq!(conversation.last_full_text(), "");
        assert!(!conversation.last_completed());
        assert_eq!(conversation.last_drained_delegation_ids(), vec![2]);
        assert_eq!(
            conversation.drain_delegation_results(),
            "[ask_anima完了 job 2: 二つ目の結果]"
        );
        assert_eq!(conversation.last_drained_delegation_ids(), vec![2]);
    }

    #[tokio::test]
    async fn record_conversation_offline_and_running_shapes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let animas_dir = tmp.path().join("animas");
        fs::create_dir_all(animas_dir.join("aoi")).unwrap();
        let failing_backend = recording_backend(Arc::new(Mutex::new(Vec::new())), true, None);
        let conversation = conversation_with_backend(failing_backend, animas_dir.clone());
        conversation
            .record_conversation("こんにちは", "やあ", "human", true)
            .await;
        conversation
            .record_conversation("無視される", "アシスタントだけ", "mika", false)
            .await;
        let state_path = animas_dir.join("aoi/state/conversation.json");
        let saved: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(saved["turns"].as_array().unwrap().len(), 3);
        assert_eq!(saved["turns"][0]["role"], "human");
        assert_eq!(saved["turns"][0]["content"], "こんにちは");
        assert_eq!(saved["turns"][1]["role"], "assistant");
        assert_eq!(saved["turns"][1]["content"], "やあ");
        assert_eq!(saved["turns"][2]["role"], "assistant");
        assert_eq!(saved["turns"][2]["content"], "アシスタントだけ");

        let calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let backend = recording_backend(calls.clone(), false, None);
        let conversation = conversation_with_backend(backend, animas_dir);
        conversation
            .record_conversation("ユーザー", "応答", "mika", false)
            .await;
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].2["turns"],
            json!([{"role": "assistant", "content": "応答"}])
        );
    }

    #[tokio::test]
    async fn ask_anima_concurrency_results_failure_and_withdraw() {
        let tmp = tempfile::TempDir::new().unwrap();
        let animas_dir = tmp.path().join("animas");
        let calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Notify::new());
        let started = Arc::new(Notify::new());
        let backend =
            recording_backend(calls.clone(), false, Some((started.clone(), gate.clone())));
        let on_delegation = Arc::new(AtomicUsize::new(0));
        let on_ask = Arc::new(AtomicUsize::new(0));
        let on_delegation_clone = on_delegation.clone();
        let on_ask_clone = on_ask.clone();
        let mut options = FrontConversationOptions::new("aoi", backend, Some(animas_dir));
        options.on_delegation = Some(Arc::new(move || {
            on_delegation_clone.fetch_add(1, Ordering::SeqCst);
        }));
        options.on_ask_anima = Some(Arc::new(move || {
            on_ask_clone.fetch_add(1, Ordering::SeqCst);
        }));
        let conversation = FrontConversation::new(options);

        let long_request = format!("{}長い依頼", "あ".repeat(80));
        assert_eq!(
            conversation.ask_anima(&long_request),
            "受理しました (job 1)。完了したら知らせます"
        );
        assert_eq!(on_ask.load(Ordering::SeqCst), 1);
        assert_eq!(on_delegation.load(Ordering::SeqCst), 1);
        assert_eq!(conversation.delegation_jobs(), vec![1]);
        assert!(conversation.has_pending_delegations());
        assert!(conversation.has_unreported_delegations());

        let summary = format!("{}…", "あ".repeat(80));
        let expected_progress = t(
            "voice.ask_anima_in_progress",
            &[("job", "1"), ("request", &summary)],
        );
        assert_eq!(conversation.ask_anima("次の依頼"), expected_progress);
        assert_eq!(on_ask.load(Ordering::SeqCst), 2);
        assert_eq!(on_delegation.load(Ordering::SeqCst), 1);

        tokio::time::timeout(Duration::from_secs(2), async {
            while calls.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].1, "process_message");
            assert_eq!(
                calls[0].2["message"],
                format!("{long_request}\n\n[voice front からの委譲]")
            );
            assert_eq!(calls[0].2["from_person"], "human");
            assert_eq!(calls[0].2["intent"], "");
            assert_eq!(calls[0].2["stream"], true);
            assert_eq!(calls[0].2["voice_mode"], false);
            assert_eq!(calls[0].2["images"], json!([]));
            assert_eq!(calls[0].2["attachment_paths"], json!([]));
        }

        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(2), conversation.wait_delegation_done())
            .await
            .unwrap();
        assert!(!conversation.has_pending_delegations());
        assert!(conversation.has_delegation_results());
        assert_eq!(
            conversation.drain_delegation_results(),
            "[ask_anima完了 job 1: 調査が完了しました]"
        );
        assert_eq!(conversation.last_drained_delegation_ids(), vec![1]);
        assert_eq!(
            conversation.delegation_report_prompt("結果"),
            "結果 この結果を自分の言葉で短く報告して"
        );
        conversation.mark_delegation_results_reported(&[1]);
        assert!(!conversation.has_unreported_delegations());
        assert!(!conversation.has_delegation_results());

        // Ask another job that deliberately blocks; withdraw tests threshold and cancellation.
        let calls_before = calls.lock().unwrap().len();
        assert_eq!(
            conversation.ask_anima("取り消す依頼"),
            "受理しました (job 2)。完了したら知らせます"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if calls.lock().unwrap().len() > calls_before {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(conversation.delegation_jobs(), vec![2]);
        assert_eq!(
            conversation.withdraw_delegations_after(2),
            Vec::<u64>::new()
        );
        assert_eq!(conversation.withdraw_delegations_after(1), vec![2]);
        assert!(conversation.delegation_jobs().is_empty());
        assert!(!conversation.has_pending_delegations());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!conversation.has_delegation_results());
        assert_eq!(conversation.drain_delegation_results(), "");

        assert_eq!(
            conversation.ask_anima("失敗して"),
            "受理しました (job 3)。完了したら知らせます"
        );
        tokio::time::timeout(Duration::from_secs(2), conversation.wait_delegation_done())
            .await
            .unwrap();
        assert_eq!(
            conversation.drain_delegation_results(),
            "[ask_anima完了 job 3: 処理に失敗しました。詳細はログを確認してほしい]"
        );
    }

    #[tokio::test]
    async fn full_agent_params_thread_id_and_timeout() {
        let tmp = tempfile::TempDir::new().unwrap();
        let animas_dir = tmp.path().join("animas");
        let calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let backend = recording_backend(calls.clone(), false, None);
        let mut options = FrontConversationOptions::new("aoi", backend, Some(animas_dir.clone()));
        options.channel = "phone";
        options.emotion_style = "emoji";
        options.latin_ok = true;
        options.thread_id = Some("thread-xyz".to_string());
        options.ipc_timeout = 5.0;
        let conversation = FrontConversation::new(options);
        let extra = json!({"intent": "chat", "custom": 1});
        let mut rx =
            conversation.stream_full_agent("こんにちは", "human", extra.as_object(), Some(42.0));
        let first = rx.recv().await.unwrap();
        assert!(matches!(first, IpcItem::Chunk(_)));
        let second = rx.recv().await.unwrap();
        assert!(matches!(second, IpcItem::Done(_)));
        assert!(rx.recv().await.is_none());
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].1, "process_message");
            let params = &calls[0].2;
            assert_eq!(
                params["message"],
                format!("こんにちは{}", voice_mode_suffix("phone", "emoji", true))
            );
            assert_eq!(params["from_person"], "human");
            assert_eq!(params["intent"], "chat");
            assert_eq!(params["custom"], 1);
            assert_eq!(params["voice_mode"], true);
            assert_eq!(params["stream"], true);
            assert_eq!(params["thread_id"], "thread-xyz");
            assert_eq!(params["images"], json!([]));
            assert_eq!(params["attachment_paths"], json!([]));
        }

        let calls2: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let backend2 = recording_backend(calls2.clone(), false, None);
        let conversation2 = conversation_with_backend(backend2, animas_dir);
        let mut rx = conversation2.stream_full_agent("普通", "mika", None, None);
        assert!(matches!(rx.recv().await.unwrap(), IpcItem::Chunk(_)));
        assert!(matches!(rx.recv().await.unwrap(), IpcItem::Done(_)));
        {
            let calls = calls2.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(calls[0].2.get("thread_id").is_none());
            assert_eq!(
                calls[0].2["message"],
                format!("普通{}", voice_mode_suffix("web", "emoji", false))
            );
        }

        let slow_backend: ChatBackend = Arc::new(move |_name, _method, _params, _out| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                Ok::<(), anyhow::Error>(())
            })
        });
        let mut options =
            FrontConversationOptions::new("aoi", slow_backend, Some(tmp.path().join("animas")));
        options.ipc_timeout = 0.05;
        let conversation3 = FrontConversation::new(options);
        let started = Instant::now();
        let mut rx = conversation3.stream_full_agent("遅い", "human", None, None);
        let item = rx.recv().await.unwrap();
        assert!(matches!(item, IpcItem::Error(value) if value["code"] == "TIMEOUT"));
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn extra_tools_add_remove_and_read_memory() {
        let tool_call = sse_events(&[
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "meeting_leave", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}]}),
        ]);
        let final_answer = sse_events(&[
            json!({"choices": [{"delta": {"content": "退室します"}, "finish_reason": "stop"}]}),
        ]);
        let plain = sse_events(&[
            json!({"choices": [{"delta": {"content": "普通"}, "finish_reason": "stop"}]}),
        ]);
        let (base, seen) = spawn_chat(vec![tool_call, final_answer, plain], String::new()).await;
        let tmp = tempfile::TempDir::new().unwrap();
        let animas_dir = tmp.path().join("animas");
        write_prompt_files(&animas_dir, "aoi");
        fs::create_dir_all(animas_dir.join("aoi/episodes")).unwrap();
        fs::write(
            animas_dir.join("aoi/episodes/2026-12-20.md"),
            "alpha episode content\n",
        )
        .unwrap();
        let calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let backend = recording_backend(calls, false, None);
        let mut options = FrontConversationOptions::new("aoi", backend, Some(animas_dir.clone()));
        options.front_model = Some("local-model".to_string());
        options.front_api_base = Some(format!("{base}/v1"));
        let conversation = FrontConversation::new(options);
        let called = Arc::new(AtomicUsize::new(0));
        let called_clone = called.clone();
        conversation.add_tool(meeting_leave_tool(), move |args| {
            assert!(args.is_empty());
            called_clone.fetch_add(1, Ordering::SeqCst);
            "left".to_string()
        });
        let mut deltas = Vec::new();
        conversation
            .stream_turn(
                "会議を抜けて",
                StreamTurnOptions {
                    record: false,
                    ..Default::default()
                },
                &mut |delta| deltas.push(delta.to_string()),
            )
            .await
            .unwrap();
        assert_eq!(deltas.concat(), "退室します");
        assert_eq!(called.load(Ordering::SeqCst), 1);
        {
            let requests = seen.lock().unwrap();
            let tool_names: Vec<&str> = requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect();
            assert_eq!(
                tool_names,
                vec!["ask_anima", "read_memory", "meeting_leave"]
            );
            let messages = requests[1]["messages"].as_array().unwrap();
            assert_eq!(messages[3]["role"], "tool");
            assert_eq!(messages[3]["content"], "left");
        }
        assert!(conversation.remove_tool("meeting_leave"));
        assert!(!conversation.remove_tool("meeting_leave"));
        conversation
            .stream_turn(
                "普通に話して",
                StreamTurnOptions {
                    record: false,
                    ..Default::default()
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        {
            let requests = seen.lock().unwrap();
            let tool_names: Vec<&str> = requests[2]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect();
            assert_eq!(tool_names, vec!["ask_anima", "read_memory"]);
        }

        let anima_dir = animas_dir.join("aoi");
        let missing = Map::new();
        assert_eq!(
            conversation.read_memory(&missing, 0),
            read_memory_snippets(&anima_dir, "", 1800, 0)
        );
        let null_args = json!({"query": Value::Null}).as_object().unwrap().clone();
        assert_eq!(
            conversation.read_memory(&null_args, 1),
            read_memory_snippets(&anima_dir, "None", 1800, 1)
        );
        let query_args = json!({"query": "alpha"}).as_object().unwrap().clone();
        assert_eq!(
            conversation.read_memory(&query_args, 0),
            read_memory_snippets(&anima_dir, "alpha", 1800, 0)
        );
    }

    #[tokio::test]
    async fn notify_unreported_delegations_builds_messages_and_is_idempotent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let animas_dir = tmp.path().join("animas");
        let calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Notify::new());
        let started = Arc::new(Notify::new());
        let backend =
            recording_backend(calls.clone(), false, Some((started.clone(), gate.clone())));
        let mut options = FrontConversationOptions::new("aoi", backend, Some(animas_dir.clone()));
        options.channel = "web";
        // Fixture timeout, not the bound under test: give the backend room to start under load.
        options.ipc_timeout = 30.0;
        let conversation = FrontConversation::new(options);
        let request = "あ".repeat(250);
        assert_eq!(
            conversation.ask_anima(&request),
            "受理しました (job 1)。完了したら知らせます"
        );
        let expected_still = t(
            "voice.delegation_still_running",
            &[("job", "1"), ("request", &"あ".repeat(200))],
        );
        let expected_subject = t("voice.delegation_report_subject", &[("anima", "aoi")]);
        let (subject, body) = conversation
            .delegation_notification_messages("web")
            .unwrap();
        assert_eq!(subject, expected_subject);
        assert_eq!(body, expected_still);
        let phone_still = t(
            "phone.delegation_still_running",
            &[("job", "1"), ("request", &"あ".repeat(200))],
        );
        assert_eq!(
            conversation
                .delegation_notification_messages("phone")
                .unwrap()
                .1,
            phone_still
        );

        let mut config = Config::default();
        config.human_notification.enabled = true;
        config.human_notification.web_ui = true;
        config.human_notification.channels.clear();
        let env = BTreeMap::new();
        let data_dir = tmp.path();
        let started_at = Instant::now();
        // Bound for the whole notify path (0.12 s wait + notifier spawn); wide enough for a
        // loaded machine while still catching a call that hangs.
        tokio::time::timeout(
            Duration::from_secs(30),
            conversation.notify_unreported_delegations(data_dir, &config, &env, None, 0.12),
        )
        .await
        .unwrap();
        assert!(started_at.elapsed() >= Duration::from_millis(90));
        assert!(
            conversation
                .inner
                .state
                .lock()
                .unwrap()
                .delegation_notification_started
        );
        // Second call returns immediately due to the idempotence guard.
        conversation
            .notify_unreported_delegations(data_dir, &config, &env, None, 0.12)
            .await;
        gate.notify_waiters();
        gate.notify_one();
        let _ = conversation.wait_delegation_done().await;

        let calls2: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let backend2 = recording_backend(calls2, false, None);
        let mut options2 = FrontConversationOptions::new("aoi", backend2, Some(animas_dir));
        options2.on_ask_anima = None;
        let conversation2 = FrontConversation::new(options2);
        conversation2.ask_anima("完了する依頼");
        tokio::time::timeout(
            Duration::from_secs(30),
            conversation2.wait_delegation_done(),
        )
        .await
        .unwrap();
        assert!(conversation2.has_unreported_delegations());
        let disabled = Config::default();
        conversation2
            .notify_unreported_delegations(data_dir, &disabled, &env, None, 0.0)
            .await;
        assert!(
            !conversation2
                .inner
                .state
                .lock()
                .unwrap()
                .delegation_notification_started
        );
    }

    #[tokio::test]
    async fn voice_front_b_golden_replay() {
        let golden: Value = serde_json::from_str(
            &fs::read_to_string("tests/fixtures/rt/voice_front_b/golden.json").unwrap(),
        )
        .unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let animas_dir = tmp.path().join("animas");
        write_prompt_files(&animas_dir, "aoi");
        let anima_dir = animas_dir.join("aoi");
        // Match the golden script's persona files exactly.
        fs::write(
            anima_dir.join("IDENTITY.md"),
            "identity line 1\nidentity line 2\n",
        )
        .unwrap();
        fs::write(anima_dir.join("SOUL.md"), "soul line\n").unwrap();
        fs::write(anima_dir.join("specialty_prompt.md"), "specialty line\n").unwrap();

        let golden_workflow = &golden["workflow"];
        for case in golden["prompt_cases"].as_array().unwrap() {
            let channel: VoiceChannel = if case["channel"] == "phone" {
                "phone"
            } else {
                "web"
            };
            let emotion_style: EmotionStyle = if case["emotion_style"] == "audio_tags" {
                "audio_tags"
            } else {
                "emoji"
            };
            let target = if case["label"].as_str().unwrap().starts_with("missing") {
                animas_dir.join("missing")
            } else {
                anima_dir.clone()
            };
            assert_eq!(
                build_voice_front_prompt(&target, Some("aoi"), channel, emotion_style),
                case["system_prompt"].as_str().unwrap(),
                "prompt case {}",
                case["label"].as_str().unwrap()
            );
        }

        let responses = vec![
            sse_events(&[
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "meeting_leave", "arguments": "{\"room\":\"A\"}"}}]}, "finish_reason": "tool_calls"}]}),
            ]),
            sse_events(&[
                json!({"choices": [{"delta": {"content": "退室します"}, "finish_reason": "stop"}]}),
            ]),
            sse_events(&[
                json!({"choices": [{"delta": {"content": "こん"}, "finish_reason": null}]}),
                json!({"choices": [{"delta": {"content": "にちは <!-- emotion: {\"emotion\": \"smile\"} -->"}, "finish_reason": "stop"}]}),
            ]),
            sse_events(&[
                json!({"choices": [{"delta": {"content": "結果"}, "finish_reason": null}]}),
                json!({"choices": [{"delta": {"content": "です"}, "finish_reason": "stop"}]}),
            ]),
        ];
        let (base, seen) = spawn_chat(responses, String::new()).await;
        let append_calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let process_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let withdraw_started = Arc::new(Notify::new());
        let withdraw_gate = Arc::new(Notify::new());
        let backend: ChatBackend = {
            let append_calls = append_calls.clone();
            let process_calls = process_calls.clone();
            let started = started.clone();
            let gate = gate.clone();
            let withdraw_started = withdraw_started.clone();
            let withdraw_gate = withdraw_gate.clone();
            Arc::new(move |name, method, params, out| {
                let append_calls = append_calls.clone();
                let process_calls = process_calls.clone();
                let started = started.clone();
                let gate = gate.clone();
                let withdraw_started = withdraw_started.clone();
                let withdraw_gate = withdraw_gate.clone();
                Box::pin(async move {
                    match method.as_str() {
                        "append_conversation_turns" => {
                            append_calls
                                .lock()
                                .unwrap()
                                .push((name, method, params.clone()));
                            let _ = out.send(IpcItem::Done(json!({"status": "saved"}))).await;
                        }
                        "process_message" => {
                            process_calls.lock().unwrap().push(params.clone());
                            let message = params["message"].as_str().unwrap_or("").to_string();
                            let voice_mode = params["voice_mode"].as_bool().unwrap_or(false);
                            if !voice_mode {
                                if message.contains("待機") {
                                    started.notify_one();
                                    gate.notified().await;
                                    let _ = out
                                        .send(IpcItem::Done(json!({
                                            "cycle_result": {"summary": "調査が完了しました"}
                                        })))
                                        .await;
                                } else if message.contains("取り消す") {
                                    withdraw_started.notify_one();
                                    withdraw_gate.notified().await;
                                    let _ = out
                                        .send(IpcItem::Done(json!({
                                            "cycle_result": {"summary": "取り消された"}
                                        })))
                                        .await;
                                } else if message.contains("二つ目") {
                                    let _ = out
                                        .send(IpcItem::Chunk(Value::String(
                                            json!({
                                                "type": "cycle_done",
                                                "cycle_result": {"summary": "二つ目の結果"}
                                            })
                                            .to_string(),
                                        )))
                                        .await;
                                } else if message.contains("失敗") {
                                    return Err(anyhow::anyhow!("boom"));
                                } else {
                                    let _ = out
                                        .send(IpcItem::Done(json!({
                                            "cycle_result": {"summary": "調査が完了しました"}
                                        })))
                                        .await;
                                }
                            } else {
                                let _ = out
                                    .send(IpcItem::Chunk(Value::String(
                                        json!({"type": "text_delta", "text": "声"}).to_string(),
                                    )))
                                    .await;
                                let _ = out
                                    .send(IpcItem::Done(json!({
                                        "cycle_result": {"summary": "声"}
                                    })))
                                    .await;
                            }
                        }
                        _ => {}
                    }
                    Ok::<(), anyhow::Error>(())
                })
            })
        };
        let on_delegation = Arc::new(AtomicUsize::new(0));
        let on_ask = Arc::new(AtomicUsize::new(0));
        let on_delegation_clone = on_delegation.clone();
        let on_ask_clone = on_ask.clone();
        let mut options = FrontConversationOptions::new("aoi", backend, Some(animas_dir.clone()));
        options.front_model = Some("local-model".to_string());
        options.front_api_base = Some(format!("{base}/v1"));
        options.ipc_timeout = 2.0;
        options.on_delegation = Some(Arc::new(move || {
            on_delegation_clone.fetch_add(1, Ordering::SeqCst);
        }));
        options.on_ask_anima = Some(Arc::new(move || {
            on_ask_clone.fetch_add(1, Ordering::SeqCst);
        }));
        let conversation = FrontConversation::new(options);
        assert_eq!(
            conversation.delegation_note(),
            golden["delegation_notes"]["web_default"].as_str().unwrap()
        );

        let called = Arc::new(AtomicUsize::new(0));
        let called_clone = called.clone();
        conversation.add_tool(meeting_leave_tool(), move |args| {
            called_clone.fetch_add(1, Ordering::SeqCst);
            format!(
                "left:{}",
                args.get("room").and_then(Value::as_str).unwrap_or("")
            )
        });

        let mut deltas = Vec::new();
        conversation
            .stream_turn(
                "会議を抜けて",
                StreamTurnOptions {
                    max_tokens: Some(123),
                    temperature: Some(0.4),
                    ..Default::default()
                },
                &mut |delta| deltas.push(delta.to_string()),
            )
            .await
            .unwrap();
        let tool_turn = &golden_workflow["tool_turn"];
        assert_eq!(
            deltas,
            tool_turn["deltas"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            conversation.last_full_text(),
            tool_turn["last_full_text"].as_str().unwrap()
        );
        assert_eq!(
            conversation.last_emotion(),
            tool_turn["last_emotion"].as_str().unwrap()
        );
        assert_eq!(
            conversation.last_completed(),
            tool_turn["last_completed"].as_bool().unwrap()
        );
        assert!(conversation.last_drained_delegation_ids().is_empty());
        assert_eq!(called.load(Ordering::SeqCst), 1);

        let mut deltas = Vec::new();
        conversation
            .stream_turn(
                "こんにちは",
                StreamTurnOptions {
                    keep_history: false,
                    ..Default::default()
                },
                &mut |delta| deltas.push(delta.to_string()),
            )
            .await
            .unwrap();
        let greeting = &golden_workflow["greeting_turn"];
        assert_eq!(
            deltas.concat(),
            greeting["last_full_text"].as_str().unwrap()
        );
        assert_eq!(
            conversation.last_emotion(),
            greeting["last_emotion"].as_str().unwrap()
        );
        assert!(conversation.last_completed());

        {
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 3);
            let expected_tools: Vec<Value> =
                tool_turn["lane_call"]["tools"].as_array().unwrap().to_vec();
            let actual_tools: Vec<Value> = requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].clone())
                .collect();
            assert_eq!(actual_tools, expected_tools);
            assert_eq!(requests[0]["model"], "local-model");
            assert_eq!(requests[0]["max_tokens"], 123);
            assert_eq!(requests[0]["temperature"], 0.4);
            assert_eq!(
                requests[0]["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "user")
                    .unwrap()["content"],
                tool_turn["lane_call"]["turn_text"].as_str().unwrap()
            );
            assert_eq!(
                requests[1]["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["role"] == "tool")
                    .unwrap()["content"],
                "left:A"
            );
            assert_eq!(
                requests[2]["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "user")
                    .unwrap()["content"],
                greeting["lane_call"]["turn_text"].as_str().unwrap()
            );
            // Optional lane settings are omitted by the caller when None; the
            // HTTP layer may still supply its own model defaults.
        }

        let long_request = format!("待機して長い依頼 {}", "あ".repeat(90));
        assert_eq!(
            conversation.ask_anima(&long_request),
            golden_workflow["concurrency"]["first_ack"]
                .as_str()
                .unwrap()
        );
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        assert_eq!(
            conversation.ask_anima("次の依頼"),
            golden_workflow["concurrency"]["concurrent_ack"]
                .as_str()
                .unwrap()
        );
        let concurrency = &golden_workflow["concurrency"];
        assert_eq!(
            conversation.delegation_job_counter() as u64,
            concurrency["job_counter"].as_u64().unwrap()
        );
        assert_eq!(
            conversation.delegation_jobs(),
            concurrency["job_ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_u64().unwrap())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            conversation.has_pending_delegations(),
            concurrency["has_pending"].as_bool().unwrap()
        );
        assert_eq!(
            conversation.has_delegation_results(),
            concurrency["has_result"].as_bool().unwrap()
        );
        assert_eq!(
            conversation.has_unreported_delegations(),
            concurrency["has_unreported"].as_bool().unwrap()
        );

        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(2), conversation.wait_delegation_done())
            .await
            .unwrap();
        let mut deltas = Vec::new();
        conversation
            .stream_turn(
                "結果を教えて",
                StreamTurnOptions {
                    defer_record: true,
                    ..Default::default()
                },
                &mut |delta| deltas.push(delta.to_string()),
            )
            .await
            .unwrap();
        let drain_turn = &golden_workflow["drain_turn"];
        assert_eq!(
            deltas.concat(),
            drain_turn["last_full_text"].as_str().unwrap()
        );
        assert_eq!(
            conversation.last_emotion(),
            drain_turn["last_emotion"].as_str().unwrap()
        );
        assert_eq!(
            conversation.last_completed(),
            drain_turn["last_completed"].as_bool().unwrap()
        );
        assert_eq!(
            conversation.last_drained_delegation_ids(),
            drain_turn["last_drained_ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_u64().unwrap())
                .collect::<Vec<_>>()
        );
        {
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 4);
            assert_eq!(
                requests[3]["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "user")
                    .unwrap()["content"],
                drain_turn["lane_call"]["turn_text"].as_str().unwrap()
            );
        }
        conversation.record_pending_turn().await;
        assert_eq!(
            conversation.delegation_report_prompt("結果"),
            golden_workflow["report_prompt"].as_str().unwrap()
        );
        conversation.mark_delegation_results_reported(&[1]);
        assert_eq!(
            conversation.has_unreported_delegations(),
            golden_workflow["after_report"]["has_unreported"]
                .as_bool()
                .unwrap()
        );
        assert_eq!(
            conversation.has_delegation_results(),
            golden_workflow["after_report"]["has_result"]
                .as_bool()
                .unwrap()
        );

        assert_eq!(
            conversation.ask_anima("二つ目の依頼"),
            golden_workflow["second_ack"].as_str().unwrap()
        );
        tokio::time::timeout(Duration::from_secs(2), conversation.wait_delegation_done())
            .await
            .unwrap();
        assert_eq!(
            conversation.drain_delegation_results(),
            golden_workflow["second_result"].as_str().unwrap()
        );
        conversation.mark_delegation_results_reported(&[2]);
        assert_eq!(
            conversation.has_unreported_delegations(),
            golden_workflow["after_second_report"]["has_unreported"]
                .as_bool()
                .unwrap()
        );
        assert_eq!(
            conversation.has_delegation_results(),
            golden_workflow["after_second_report"]["has_result"]
                .as_bool()
                .unwrap()
        );

        assert_eq!(
            conversation.ask_anima("失敗して"),
            golden_workflow["failure_ack"].as_str().unwrap()
        );
        tokio::time::timeout(Duration::from_secs(2), conversation.wait_delegation_done())
            .await
            .unwrap();
        assert_eq!(
            conversation.drain_delegation_results(),
            golden_workflow["failure_result"].as_str().unwrap()
        );
        conversation.mark_delegation_results_reported(&[3]);
        assert_eq!(
            conversation.has_unreported_delegations(),
            golden_workflow["after_failure_report"]["has_unreported"]
                .as_bool()
                .unwrap()
        );
        assert_eq!(
            conversation.has_delegation_results(),
            golden_workflow["after_failure_report"]["has_result"]
                .as_bool()
                .unwrap()
        );

        let withdraw = &golden_workflow["withdraw"];
        assert_eq!(
            conversation.ask_anima("取り消す依頼"),
            withdraw["ack"].as_str().unwrap()
        );
        tokio::time::timeout(Duration::from_secs(2), withdraw_started.notified())
            .await
            .unwrap();
        assert_eq!(
            conversation.withdraw_delegations_after(2),
            withdraw["after_2"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_u64().unwrap())
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(conversation.delegation_jobs().is_empty());
        assert_eq!(
            conversation.has_pending_delegations(),
            withdraw["has_pending"].as_bool().unwrap()
        );
        assert_eq!(
            conversation.has_delegation_results(),
            withdraw["has_result"].as_bool().unwrap()
        );
        assert_eq!(
            conversation.has_unreported_delegations(),
            withdraw["has_unreported"].as_bool().unwrap()
        );
        withdraw_gate.notify_one();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(conversation.delegation_jobs().is_empty());

        conversation
            .record_conversation("ユーザー", "応答", "mika", false)
            .await;

        let extra = golden_workflow["full_agent"]["params"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| *key == "intent" || *key == "custom")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Map<String, Value>>();
        let expected_items = golden_workflow["full_agent"]["items"].as_array().unwrap();
        let mut rx = conversation.stream_full_agent(
            "こんにちは",
            "human",
            Some(&extra),
            Some(golden_workflow["full_agent"]["timeout"].as_f64().unwrap()),
        );
        let mut actual_items: Vec<Value> = Vec::new();
        while let Some(item) = rx.recv().await {
            match item {
                IpcItem::Chunk(Value::String(raw)) => {
                    actual_items
                        .push(json!({"chunk": serde_json::from_str::<Value>(&raw).unwrap()}));
                }
                IpcItem::Chunk(value) => actual_items.push(json!({"chunk": value})),
                IpcItem::Done(value) => actual_items.push(json!({"done": value})),
                IpcItem::Error(value) => panic!("unexpected error item: {value}"),
            }
        }
        assert_eq!(actual_items.len(), expected_items.len());
        for (actual, expected) in actual_items.iter().zip(expected_items) {
            if let Some(chunk) = expected.get("chunk").and_then(Value::as_str) {
                let parsed_expected: Value = serde_json::from_str(chunk).unwrap();
                assert_eq!(actual["chunk"], parsed_expected);
            } else {
                assert_eq!(actual["done"], expected["done"]);
            }
        }
        {
            let calls = process_calls.lock().unwrap();
            let full_call = calls
                .iter()
                .rev()
                .find(|params| params["voice_mode"] == true)
                .unwrap();
            assert_eq!(full_call, &golden_workflow["full_agent"]["params"]);
        }

        let phone_append: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let phone_process: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let phone_backend = recording_backend(phone_append, false, None);
        let phone_backend_calls = phone_process.clone();
        let phone_backend: ChatBackend = {
            let inner = phone_backend.clone();
            let calls = phone_backend_calls.clone();
            Arc::new(move |name, method, params, out| {
                if method == "process_message" {
                    calls.lock().unwrap().push(params.clone());
                }
                if method == "process_message" && params["voice_mode"] == true {
                    let out_clone = out.clone();
                    Box::pin(async move {
                        let _ = out_clone
                            .send(IpcItem::Chunk(Value::String(
                                json!({"type": "text_delta", "text": "声"}).to_string(),
                            )))
                            .await;
                        let _ = out_clone
                            .send(IpcItem::Done(json!({
                                "cycle_result": {"summary": "声"}
                            })))
                            .await;
                        Ok::<(), anyhow::Error>(())
                    })
                } else {
                    inner(name, method, params, out)
                }
            })
        };
        let mut phone_options =
            FrontConversationOptions::new("aoi", phone_backend, Some(animas_dir.clone()));
        phone_options.channel = "phone";
        phone_options.emotion_style = "audio_tags";
        phone_options.latin_ok = true;
        phone_options.thread_id = Some("thread-xyz".to_string());
        phone_options.ipc_timeout = golden_workflow["phone_full_agent"]["timeout"]
            .as_f64()
            .unwrap();
        let phone = FrontConversation::new(phone_options);
        assert_eq!(
            phone.delegation_note(),
            golden["delegation_notes"]["phone_default"]
                .as_str()
                .unwrap()
        );
        let mut rx = phone.stream_full_agent("こんにちは", "mika", None, None);
        let mut phone_items: Vec<Value> = Vec::new();
        while let Some(item) = rx.recv().await {
            match item {
                IpcItem::Chunk(Value::String(raw)) => {
                    phone_items
                        .push(json!({"chunk": serde_json::from_str::<Value>(&raw).unwrap()}));
                }
                IpcItem::Chunk(value) => phone_items.push(json!({"chunk": value})),
                IpcItem::Done(value) => phone_items.push(json!({"done": value})),
                IpcItem::Error(value) => panic!("unexpected error item: {value}"),
            }
        }
        let expected_phone_items = golden_workflow["phone_full_agent"]["items"]
            .as_array()
            .unwrap();
        assert_eq!(phone_items.len(), expected_phone_items.len());
        for (actual, expected) in phone_items.iter().zip(expected_phone_items) {
            if let Some(chunk) = expected.get("chunk").and_then(Value::as_str) {
                let parsed_expected: Value = serde_json::from_str(chunk).unwrap();
                assert_eq!(actual["chunk"], parsed_expected);
            } else {
                assert_eq!(actual["done"], expected["done"]);
            }
        }
        {
            let calls = phone_process.lock().unwrap();
            assert_eq!(
                calls.last().unwrap(),
                &golden_workflow["phone_full_agent"]["params"]
            );
        }

        let mut custom_options = FrontConversationOptions::new(
            "aoi",
            recording_backend(Arc::new(Mutex::new(Vec::new())), false, None),
            Some(animas_dir.clone()),
        );
        custom_options.delegation_note = Some("custom note".to_string());
        let custom_conv = FrontConversation::new(custom_options);
        assert_eq!(
            custom_conv.delegation_note(),
            golden["delegation_notes"]["custom"].as_str().unwrap()
        );

        assert_eq!(
            on_delegation.load(Ordering::SeqCst) as u64,
            golden_workflow["callbacks"]["delegation"].as_u64().unwrap()
        );
        assert_eq!(
            on_ask.load(Ordering::SeqCst) as u64,
            golden_workflow["callbacks"]["ask_anima"].as_u64().unwrap()
        );

        let captured: Vec<Value> = append_calls
            .lock()
            .unwrap()
            .iter()
            .map(|(name, method, params)| {
                json!({"anima_name": name, "method": method, "params": params})
            })
            .collect();
        assert_eq!(json!(captured), golden_workflow["append_calls"]);
    }
}
