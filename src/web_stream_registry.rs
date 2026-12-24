//! Port of v1 `server/stream_registry.py` for chat SSE replay and progress.
use indexmap::IndexMap;
use serde_json::{Map, Value};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::watch, task::JoinHandle};

pub const MAX_EVENTS: usize = 2000;
pub const STREAM_TTL_SECS: f64 = 3600.0;
pub const CLEANUP_INTERVAL_SECS: u64 = 300;

#[derive(Clone, Debug)]
pub struct SseEvent {
    pub seq: i64,
    pub event: String,
    pub payload: Value,
    pub event_id: String,
}

#[derive(Default)]
struct StreamState {
    events: VecDeque<SseEvent>,
    seq_counter: i64,
    complete: bool,
    done: bool,
    full_text: String,
    active_tool: Option<String>,
    tool_history: Vec<Value>,
    emotion: Option<Value>,
    waiting: bool,
    notify_seq: u64,
}

pub struct ResponseStream {
    response_id: String,
    anima_name: String,
    from_person: String,
    thread_id: String,
    created_at: f64,
    state: Mutex<StreamState>,
    notify: watch::Sender<u64>,
    producer: Mutex<Option<JoinHandle<()>>>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl ResponseStream {
    fn new(
        response_id: String,
        anima_name: String,
        from_person: String,
        thread_id: String,
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    ) -> Self {
        let (notify, _) = watch::channel(0);
        Self {
            response_id,
            anima_name,
            from_person,
            thread_id,
            created_at: clock(),
            state: Mutex::new(StreamState::default()),
            notify,
            producer: Mutex::new(None),
            clock,
        }
    }

    pub fn response_id(&self) -> &str {
        &self.response_id
    }
    pub fn anima_name(&self) -> &str {
        &self.anima_name
    }
    pub fn from_person(&self) -> &str {
        &self.from_person
    }
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }
    pub fn created_at(&self) -> f64 {
        self.created_at
    }
    pub fn complete(&self) -> bool {
        self.state.lock().unwrap().complete
    }
    pub fn done(&self) -> bool {
        self.state.lock().unwrap().done
    }
    pub fn full_text(&self) -> String {
        self.state.lock().unwrap().full_text.clone()
    }
    pub fn active_tool(&self) -> Option<String> {
        self.state.lock().unwrap().active_tool.clone()
    }
    pub fn tool_history(&self) -> Vec<Value> {
        self.state.lock().unwrap().tool_history.clone()
    }
    pub fn emotion(&self) -> Option<Value> {
        self.state.lock().unwrap().emotion.clone()
    }
    /// Whether the chat is waiting because the anima's other threads hold every chat slot.
    pub fn waiting(&self) -> bool {
        self.state.lock().unwrap().waiting
    }
    pub fn last_event_id(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .events
            .back()
            .map(|e| e.event_id.clone())
    }
    pub fn event_count(&self) -> usize {
        self.state.lock().unwrap().events.len()
    }
    pub fn status(&self) -> &'static str {
        if self.complete() {
            "complete"
        } else {
            "streaming"
        }
    }
    pub fn current_seq(&self) -> i64 {
        let s = self.state.lock().unwrap();
        if s.events.is_empty() {
            -1
        } else {
            s.seq_counter - 1
        }
    }

    pub fn events_after(&self, after_seq: i64) -> Vec<SseEvent> {
        self.state
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| e.seq > after_seq)
            .cloned()
            .collect()
    }

    pub fn add_event(&self, event: &str, payload: Value) -> SseEvent {
        let mut s = self.state.lock().unwrap();
        let seq = s.seq_counter;
        s.seq_counter += 1;
        let event_id = format!("{}:{seq}", self.response_id);
        let sse = SseEvent {
            seq,
            event: event.to_string(),
            payload: payload.clone(),
            event_id,
        };
        s.events.push_back(sse.clone());
        while s.events.len() > MAX_EVENTS {
            s.events.pop_front();
        }
        match event {
            "slot_wait" => s.waiting = payload.get("waiting").map(py_truthy).unwrap_or(false),
            "text_delta" => {
                if let Some(t) = payload.get("text").and_then(Value::as_str) {
                    s.full_text.push_str(t);
                }
            }
            "tool_start" => {
                s.active_tool = payload
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let mut entry = Map::new();
                entry.insert(
                    "tool_name".into(),
                    payload
                        .get("tool_name")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
                entry.insert(
                    "tool_id".into(),
                    payload
                        .get("tool_id")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
                let now_ms = ((self.clock)() * 1000.0) as i64;
                entry.insert("started_at".into(), Value::from(now_ms));
                if let Some(v) = payload.get("input_summary").filter(|v| py_truthy(v)) {
                    entry.insert("input_summary".into(), v.clone());
                }
                s.tool_history.push(Value::Object(entry));
            }
            "tool_detail" => {
                let tid = payload
                    .get("tool_id")
                    .cloned()
                    .unwrap_or(Value::String(String::new()));
                for entry in s.tool_history.iter_mut().rev() {
                    let incomplete = entry
                        .get("completed")
                        .map(|v| !py_truthy(v))
                        .unwrap_or(true);
                    if entry.get("tool_id") == Some(&tid) && incomplete {
                        if let Some(obj) = entry.as_object_mut() {
                            obj.insert(
                                "detail".into(),
                                payload
                                    .get("detail")
                                    .cloned()
                                    .unwrap_or(Value::String(String::new())),
                            );
                        }
                        break;
                    }
                }
            }
            "tool_end" => {
                s.active_tool = None;
                let tid = payload
                    .get("tool_id")
                    .cloned()
                    .unwrap_or(Value::String(String::new()));
                let now_ms = ((self.clock)() * 1000.0) as i64;
                for entry in s.tool_history.iter_mut().rev() {
                    let incomplete = entry
                        .get("completed")
                        .map(|v| !py_truthy(v))
                        .unwrap_or(true);
                    if entry.get("tool_id") == Some(&tid) && incomplete {
                        if let Some(obj) = entry.as_object_mut() {
                            obj.insert("completed".into(), Value::Bool(true));
                            let started =
                                obj.get("started_at").and_then(Value::as_i64).unwrap_or(0);
                            obj.insert("duration_ms".into(), Value::from(now_ms - started));
                            if let Some(v) = payload.get("result_summary").filter(|v| py_truthy(v))
                            {
                                obj.insert("result_summary".into(), v.clone());
                            }
                            if let Some(v) = payload.get("input_summary").filter(|v| py_truthy(v)) {
                                obj.insert("input_summary".into(), v.clone());
                            }
                            if payload.get("is_error").map(py_truthy).unwrap_or(false) {
                                obj.insert("is_error".into(), Value::Bool(true));
                            }
                        }
                        break;
                    }
                }
            }
            "done" => {
                s.complete = true;
                if let Some(e) = payload.get("emotion") {
                    s.emotion = Some(e.clone());
                } else {
                    s.emotion = Some(Value::Null);
                }
                if let Some(summary) = payload.get("summary").filter(|v| py_truthy(v)) {
                    s.full_text = match summary {
                        Value::String(x) => x.clone(),
                        other => other.to_string(),
                    };
                }
            }
            _ => {}
        }
        s.notify_seq += 1;
        let n = s.notify_seq;
        drop(s);
        self.notify.send_replace(n);
        sse
    }

    pub async fn wait_new_event(&self, timeout: Duration, after_seq: i64) -> bool {
        let mut rx = self.notify.subscribe();
        let seen = *rx.borrow();
        {
            let s = self.state.lock().unwrap();
            if after_seq >= 0 && s.seq_counter - 1 > after_seq && !s.events.is_empty() {
                return true;
            }
        }
        let changed = async {
            loop {
                if rx.changed().await.is_err() {
                    return false;
                }
                if *rx.borrow() != seen {
                    return true;
                }
            }
        };
        tokio::time::timeout(timeout, changed)
            .await
            .unwrap_or(false)
    }

    pub async fn wait_new_event_buffered(&self, timeout: Duration, after_seq: i64) -> bool {
        let mut rx = self.notify.subscribe();
        let seen = *rx.borrow();
        {
            let s = self.state.lock().unwrap();
            if s.seq_counter - 1 > after_seq && !s.events.is_empty() {
                return true;
            }
        }
        let changed = async {
            loop {
                if rx.changed().await.is_err() {
                    return false;
                }
                if *rx.borrow() != seen {
                    return true;
                }
            }
        };
        tokio::time::timeout(timeout, changed)
            .await
            .unwrap_or(false)
    }

    fn set_producer(&self, handle: JoinHandle<()>) {
        *self.producer.lock().unwrap() = Some(handle);
    }
    fn abort_producer(&self) {
        if let Some(h) = self.producer.lock().unwrap().take() {
            h.abort();
        }
    }
    fn take_producer(&self) -> Option<JoinHandle<()>> {
        self.producer.lock().unwrap().take()
    }
    fn cancel_producer(&self) {
        if let Some(h) = self.producer.lock().unwrap().as_ref()
            && !h.is_finished()
        {
            h.abort();
        }
    }
}

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

struct RegistryData {
    streams: Mutex<IndexMap<String, Arc<ResponseStream>>>,
    anima_active: Mutex<IndexMap<String, IndexMap<String, String>>>,
    cleanup_task: Mutex<Option<JoinHandle<()>>>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    new_id: Arc<dyn Fn() -> String + Send + Sync>,
}

pub struct StreamRegistry {
    inner: Arc<RegistryData>,
}

impl Default for StreamRegistry {
    fn default() -> Self {
        Self::with_hooks(
            Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64()
            }),
            Arc::new(|| uuid::Uuid::new_v4().simple().to_string()),
        )
    }
}

impl StreamRegistry {
    pub fn with_hooks(
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
        new_id: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        Self {
            inner: Arc::new(RegistryData {
                streams: Mutex::new(IndexMap::new()),
                anima_active: Mutex::new(IndexMap::new()),
                cleanup_task: Mutex::new(None),
                clock,
                new_id,
            }),
        }
    }

    pub fn clock(&self) -> Arc<dyn Fn() -> f64 + Send + Sync> {
        self.inner.clock.clone()
    }

    pub fn register(
        &self,
        anima_name: &str,
        from_person: &str,
        thread_id: &str,
    ) -> Arc<ResponseStream> {
        self.register_with_id(anima_name, from_person, thread_id, (self.inner.new_id)())
    }

    pub fn register_with_id(
        &self,
        anima_name: &str,
        from_person: &str,
        thread_id: &str,
        response_id: String,
    ) -> Arc<ResponseStream> {
        let stream = Arc::new(ResponseStream::new(
            response_id.clone(),
            anima_name.to_string(),
            from_person.to_string(),
            thread_id.to_string(),
            self.inner.clock.clone(),
        ));
        self.inner
            .streams
            .lock()
            .unwrap()
            .insert(response_id.clone(), stream.clone());
        self.inner
            .anima_active
            .lock()
            .unwrap()
            .entry(anima_name.to_string())
            .or_default()
            .insert(thread_id.to_string(), response_id);
        self.spawn_cleanup_if_needed();
        stream
    }

    pub fn set_producer_task(&self, response_id: &str, handle: JoinHandle<()>) {
        if let Some(s) = self.get(response_id) {
            s.set_producer(handle);
        }
    }

    pub fn get(&self, response_id: &str) -> Option<Arc<ResponseStream>> {
        self.inner.streams.lock().unwrap().get(response_id).cloned()
    }

    pub fn get_active(
        &self,
        anima_name: &str,
        thread_id: Option<&str>,
    ) -> Option<Arc<ResponseStream>> {
        let active = self.inner.anima_active.lock().unwrap();
        let threads = active.get(anima_name)?;
        let rid = match thread_id {
            Some(tid) => threads.get(tid)?,
            None => threads.get("default").or_else(|| threads.values().next())?,
        };
        let streams = self.inner.streams.lock().unwrap();
        streams.get(rid).cloned()
    }

    pub fn count_active(&self, anima_name: &str) -> usize {
        let active = self.inner.anima_active.lock().unwrap();
        let Some(threads) = active.get(anima_name) else {
            return 0;
        };
        let streams = self.inner.streams.lock().unwrap();
        threads
            .values()
            .filter(|rid| streams.get(*rid).map(|s| !s.complete()).unwrap_or(false))
            .count()
    }

    pub fn mark_complete(&self, response_id: &str, done: bool) {
        let Some(stream) = self.get(response_id) else {
            return;
        };
        let n = {
            let mut s = stream.state.lock().unwrap();
            s.complete = true;
            s.done = done;
            s.notify_seq += 1;
            s.notify_seq
        };
        stream.notify.send_replace(n);
        self.remove_active(&stream, response_id);
    }

    fn remove_active(&self, stream: &Arc<ResponseStream>, response_id: &str) {
        let mut active = self.inner.anima_active.lock().unwrap();
        if let Some(threads) = active.get_mut(stream.anima_name()) {
            if let Some(tid) = threads
                .iter()
                .find_map(|(tid, rid)| (rid == response_id).then(|| tid.clone()))
            {
                threads.shift_remove(&tid);
            }
            if threads.is_empty() {
                active.shift_remove(stream.anima_name());
            }
        }
    }

    pub fn cancel_producer(&self, response_id: &str) {
        if let Some(s) = self.get(response_id) {
            s.cancel_producer();
        }
    }

    pub fn cancel_all_producers(&self) {
        let streams: Vec<_> = self
            .inner
            .streams
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for s in streams {
            s.cancel_producer();
        }
    }

    pub async fn await_all_producers(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        let streams: Vec<_> = self
            .inner
            .streams
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for s in streams {
            if let Some(h) = s.take_producer() {
                let _ = tokio::time::timeout_at(deadline, h).await;
            }
        }
    }

    pub fn cleanup(&self) {
        let now = (self.inner.clock)();
        let removed: Vec<Arc<ResponseStream>> = {
            let mut streams = self.inner.streams.lock().unwrap();
            let ids: Vec<String> = streams
                .iter()
                .filter(|(_, s)| now - s.created_at() > STREAM_TTL_SECS)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| streams.shift_remove(&id))
                .collect()
        };
        if removed.is_empty() {
            return;
        }
        let mut active = self.inner.anima_active.lock().unwrap();
        for s in &removed {
            s.abort_producer();
            if let Some(threads) = active.get_mut(s.anima_name()) {
                let matching: Vec<String> = threads
                    .iter()
                    .filter(|(_, rid)| rid.as_str() == s.response_id())
                    .map(|(tid, _)| tid.clone())
                    .collect();
                for tid in matching {
                    threads.shift_remove(&tid);
                }
                if threads.is_empty() {
                    active.shift_remove(s.anima_name());
                }
            }
        }
    }

    fn spawn_cleanup_if_needed(&self) {
        let Ok(_handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut task = self.inner.cleanup_task.lock().unwrap();
        if task.is_some() {
            return;
        }
        let weak: Weak<RegistryData> = Arc::downgrade(&self.inner);
        let spawned = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(CLEANUP_INTERVAL_SECS));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let Some(data) = weak.upgrade() else {
                    break;
                };
                let reg = StreamRegistry { inner: data };
                reg.cleanup();
            }
        });
        *task = Some(spawned);
    }
}

/// Python `json.dumps(value, ensure_ascii=False)` default separators.
pub fn py_json_dumps(value: &Value) -> String {
    let mut out = String::new();
    write_py_json(value, &mut out);
    out
}

fn write_py_json(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_py_string(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json(item, out);
            }
            out.push(']');
        }
        Value::Object(o) => {
            out.push('{');
            for (i, (k, val)) in o.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_string(k, out);
                out.push_str(": ");
                write_py_json(val, out);
            }
            out.push('}');
        }
    }
}

fn write_py_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn format_sse_with_id(event_id: &str, event: &str, payload: &Value) -> String {
    format!(
        "id: {event_id}\nevent: {event}\ndata: {}\n\n",
        py_json_dumps(payload)
    )
}

pub fn format_sse(stream: &ResponseStream, event: &str, payload: Value) -> String {
    let sse = stream.add_event(event, payload);
    format_sse_with_id(&sse.event_id, event, &sse.payload)
}

/// Format an SSE frame without an event id (used for synthetic error/bootstrap frames).
pub fn format_sse_no_id(event: &str, payload: &Value) -> String {
    format!("event: {event}\ndata: {}\n\n", py_json_dumps(payload))
}
