//! Process-wide WebSocket event hub (port of v1 `server/websocket.py`).
use crate::web_stream_registry::py_json_dumps;
use serde_json::{Map, Number, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

pub const MAX_QUEUE_SIZE: usize = 50;
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(60);
/// Uvicorn server ping configuration (`cli/commands/server.py` ws_ping_interval / timeout).
pub const WS_PING_INTERVAL: Duration = Duration::from_secs(25);
pub const WS_PING_TIMEOUT: Duration = Duration::from_secs(5);

struct Client {
    id: u64,
    tx: mpsc::UnboundedSender<String>,
    last_pong: Arc<Mutex<f64>>,
}

#[derive(Default)]
struct State {
    clients: Vec<Client>,
    queue: VecDeque<Value>,
    next_id: u64,
}

struct Inner {
    state: Mutex<State>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    ping_interval: Duration,
    ping_timeout: Duration,
}

#[derive(Clone)]
pub struct EventHub {
    inner: Arc<Inner>,
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn type_data_frame(event_type: &str, data: Value) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), Value::String(event_type.to_string()));
    m.insert("data".into(), data);
    Value::Object(m)
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl EventHub {
    pub fn new() -> Self {
        Self::with_hooks(Arc::new(unix_now), HEARTBEAT_INTERVAL, HEARTBEAT_TIMEOUT)
    }

    /// Build a hub with injectable clock and heartbeat timing (tests/golden).
    pub fn with_hooks(
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
        ping_interval: Duration,
        ping_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                clock,
                ping_interval,
                ping_timeout,
            }),
        }
    }

    pub fn ping_interval(&self) -> Duration {
        self.inner.ping_interval
    }

    pub fn ping_timeout(&self) -> Duration {
        self.inner.ping_timeout
    }

    fn now(&self) -> f64 {
        (self.inner.clock)()
    }

    fn send_to_clients(clients: &mut Vec<Client>, frames: &[String]) {
        if clients.is_empty() {
            return;
        }
        clients.retain(|client| {
            frames
                .iter()
                .all(|frame| client.tx.send(frame.clone()).is_ok())
        });
    }

    /// v1 `WebSocketManager.broadcast`: send `{"type": event_type, "data": data}`
    /// to every connected client. Nothing is queued when no client is connected.
    pub fn emit(&self, event_type: &str, data: Value) {
        let frame = py_json_dumps(&type_data_frame(event_type, data));
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        Self::send_to_clients(&mut state.clients, &[frame]);
    }

    /// v1 `WebSocketManager.broadcast_notification`: send the proactive/notification
    /// pair, or queue both when no client is connected (bounded to 50 frames).
    pub fn emit_notification(&self, data: Value) {
        let proactive = type_data_frame("anima.proactive_message", data.clone());
        let notification = type_data_frame("anima.notification", data);
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.clients.is_empty() {
            state.queue.push_back(proactive);
            state.queue.push_back(notification);
            while state.queue.len() > MAX_QUEUE_SIZE {
                state.queue.pop_front();
            }
            return;
        }
        let frames = [py_json_dumps(&proactive), py_json_dumps(&notification)];
        Self::send_to_clients(&mut state.clients, &frames);
    }

    /// Register a new client (after accept), flush queued notification frames to it,
    /// and return its id. The returned receiver delivers serialized text frames.
    pub fn connect(&self) -> (u64, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let now = self.now();
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let id = state.next_id;
        state.next_id += 1;
        state.clients.push(Client {
            id,
            tx,
            last_pong: Arc::new(Mutex::new(now)),
        });
        while let Some(event) = state.queue.pop_front() {
            let frame = py_json_dumps(&event);
            if state
                .clients
                .iter()
                .find(|c| c.id == id)
                .is_some_and(|c| c.tx.send(frame).is_err())
            {
                break;
            }
        }
        (id, rx)
    }

    pub fn disconnect(&self, id: u64) {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.clients.retain(|client| client.id != id);
    }

    /// v1 `handle_client_message`: only a JSON object with `type == "pong"`
    /// refreshes the client's last-pong timestamp.
    pub fn handle_client_message(&self, id: u64, text: &str) {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if obj.get("type").and_then(Value::as_str) != Some("pong") {
            return;
        }
        let now = self.now();
        let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(client) = state.clients.iter().find(|c| c.id == id) {
            *client.last_pong.lock().unwrap_or_else(|p| p.into_inner()) = now;
        }
    }

    /// One heartbeat iteration: send ping frames and drop clients whose last pong
    /// is older than `ping_timeout`.
    pub fn heartbeat_tick(&self) {
        let now = self.now();
        let ping = {
            let mut m = Map::new();
            m.insert("type".into(), Value::String("ping".into()));
            m.insert(
                "ts".into(),
                Number::from_f64(now)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
            );
            py_json_dumps(&Value::Object(m))
        };
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let clients = std::mem::take(&mut state.clients);
        let timeout = self.inner.ping_timeout.as_secs_f64();
        let mut kept = Vec::with_capacity(clients.len());
        for client in clients {
            let last = *client.last_pong.lock().unwrap_or_else(|p| p.into_inner());
            if now - last > timeout {
                continue;
            }
            if client.tx.send(ping.clone()).is_err() {
                continue;
            }
            kept.push(client);
        }
        state.clients = kept;
    }

    pub fn client_count(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clients
            .len()
    }

    /// Spawn the background heartbeat loop with the configured interval.
    pub fn spawn_heartbeat(&self) -> tokio::task::JoinHandle<()> {
        let hub = self.clone();
        let interval = hub.inner.ping_interval;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                hub.heartbeat_tick();
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fake_clock() -> (Arc<Mutex<f64>>, Arc<dyn Fn() -> f64 + Send + Sync>) {
        let value = Arc::new(Mutex::new(100.0));
        let read = Arc::clone(&value);
        (value, Arc::new(move || *read.lock().unwrap()))
    }

    #[test]
    fn queued_notifications_flush_on_connect_and_stay_bounded() {
        let (_, clock) = fake_clock();
        let hub = EventHub::with_hooks(clock, Duration::from_secs(3), Duration::from_secs(9));
        for i in 0..30 {
            hub.emit_notification(json!({"title": format!("notice-{i}")}));
        }
        let (id, mut rx) = hub.connect();
        assert_eq!(id, 0);
        let mut frames = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            frames.push(frame);
        }
        assert_eq!(frames.len(), MAX_QUEUE_SIZE);
        let first: Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(first["type"], "anima.proactive_message");
        assert_eq!(first["data"]["title"], "notice-5");
        let last: Value = serde_json::from_str(&frames[49]).unwrap();
        assert_eq!(last["type"], "anima.notification");
        assert_eq!(last["data"]["title"], "notice-29");
        hub.disconnect(id);
        hub.emit("anima.status", json!({"name": "alice", "status": "idle"}));
        let (_, mut rx2) = hub.connect();
        assert!(rx2.try_recv().is_err(), "regular events are not queued");
    }

    #[test]
    fn broadcast_reaches_two_clients_and_drops_closed_clients() {
        let (_, clock) = fake_clock();
        let hub = EventHub::with_hooks(clock, Duration::from_secs(3), Duration::from_secs(9));
        let (id1, mut rx1) = hub.connect();
        let (id2, mut rx2) = hub.connect();
        assert_eq!(hub.client_count(), 2);
        hub.emit(
            "board.read",
            json!({"channel": "general", "reader": "human:x"}),
        );
        let expected =
            r#"{"type": "board.read", "data": {"channel": "general", "reader": "human:x"}}"#;
        assert_eq!(rx1.try_recv().unwrap(), expected);
        assert_eq!(rx2.try_recv().unwrap(), expected);
        drop(rx1);
        hub.emit("anima.status", json!({"name": "alice", "status": "idle"}));
        assert!(rx2.try_recv().is_ok());
        assert_eq!(hub.client_count(), 1);
        hub.disconnect(id2);
        assert_eq!(hub.client_count(), 0);
        let _ = id1;
    }

    #[test]
    fn heartbeat_ping_text_and_only_pong_refreshes() {
        let (clock_value, clock) = fake_clock();
        let hub = EventHub::with_hooks(clock, Duration::from_secs(3), Duration::from_secs(60));
        let (pong_client, mut pong_rx) = hub.connect();
        let (silent_client, mut silent_rx) = hub.connect();
        let (other_client, mut other_rx) = hub.connect();

        *clock_value.lock().unwrap() = 150.0;
        hub.handle_client_message(pong_client, r#"{"type": "pong"}"#);
        hub.handle_client_message(other_client, r#"{"type": "pong-extra"}"#);
        *clock_value.lock().unwrap() = 170.0;
        hub.heartbeat_tick();
        let ping = pong_rx.try_recv().unwrap();
        assert_eq!(ping, r#"{"type": "ping", "ts": 170.0}"#);
        assert!(silent_rx.try_recv().is_err());
        assert!(other_rx.try_recv().is_err());

        *clock_value.lock().unwrap() = 209.0;
        hub.heartbeat_tick();
        assert!(pong_rx.try_recv().is_ok());
        assert!(silent_rx.is_closed());
        assert!(other_rx.is_closed());
        assert_eq!(hub.client_count(), 1);
        hub.disconnect(pong_client);
        let _ = (silent_client, other_client);
    }

    #[test]
    fn pong_without_payload_type_is_ignored() {
        let (clock_value, clock) = fake_clock();
        let hub = EventHub::with_hooks(clock, Duration::from_secs(3), Duration::from_secs(5));
        let (id, rx) = hub.connect();
        *clock_value.lock().unwrap() = 108.0;
        hub.handle_client_message(id, r#"{"type": "pong"}"#);
        *clock_value.lock().unwrap() = 110.0;
        hub.handle_client_message(id, "not json");
        *clock_value.lock().unwrap() = 120.0;
        hub.heartbeat_tick();
        // last pong was at 108.0; 120.0 - 108.0 > 5, so stale even after the
        // malformed message at 110.0.
        assert!(rx.is_closed());
    }

    fn drain_frames(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
        let mut frames = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            frames.push(frame);
        }
        frames
    }

    #[test]
    fn golden_web_ws_frames_match_v1() {
        use std::collections::HashMap;
        use std::fs;
        use std::path::PathBuf;

        let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/web_ws/web_ws_frames/expected.json");
        let golden: Value =
            serde_json::from_str(&fs::read_to_string(golden_path).unwrap()).unwrap();
        let expected: HashMap<String, Vec<String>> = golden["cases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|case| {
                let frames = case["frames"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|frame| frame.as_str().unwrap().to_string())
                    .collect();
                (case["id"].as_str().unwrap().to_string(), frames)
            })
            .collect();

        let new_hub = || {
            EventHub::with_hooks(
                Arc::new(|| 1_797_735_600.0),
                HEARTBEAT_INTERVAL,
                HEARTBEAT_TIMEOUT,
            )
        };
        let mut actual: HashMap<String, Vec<String>> = HashMap::new();

        let events = [
            (
                "anima.status",
                json!({"name": "アリス", "status": "thinking", "thread_id": "t-1"}),
            ),
            (
                "anima.bootstrap",
                json!({
                    "name": "alice",
                    "status": "completed",
                    "bootstrap_state": {
                        "step": "done",
                        "nested": {"ok": true},
                        "items": [1, 2, 3],
                    },
                    "errors": null
                }),
            ),
            (
                "anima.assets_updated",
                json!({
                    "name": "alice",
                    "assets": [{"id": "a1", "meta": {"k": "v"}}],
                    "errors": null
                }),
            ),
            (
                "anima.remake_preview_ready",
                json!({
                    "name": "alice",
                    "preview_url": "/preview/x.png",
                    "preview_file": "x.png"
                }),
            ),
            (
                "anima.proactive_message",
                json!({
                    "title": "通知",
                    "body": "こんにちは \"world\"",
                    "data": {"x": 1, "y": null}
                }),
            ),
            (
                "anima.notification",
                json!({"title": "通知", "body": "通知本文", "tags": ["a", "b"]}),
            ),
            (
                "anima.interaction",
                json!({
                    "from_person": "owner",
                    "to_person": "alice",
                    "type": "message",
                    "summary": "こんにちは"
                }),
            ),
            (
                "anima.tool_activity",
                json!({
                    "name": "alice",
                    "event": "tool_detail",
                    "tool_name": "Bash",
                    "tool_id": "call-1",
                    "thread_id": "t-1",
                    "detail": "listing"
                }),
            ),
            (
                "anima.heartbeat",
                json!({
                    "name": "alice",
                    "result": {"status": "ok", "tokens": 42, "ratio": 0.5}
                }),
            ),
            (
                "anima.cron",
                json!({
                    "name": "alice",
                    "task": "daily",
                    "task_type": "cron",
                    "result": {"ok": true, "count": 2},
                    "ran_at": "2026-12-20 12:00:00+09:00"
                }),
            ),
            (
                "board.post",
                json!({
                    "channel": "general",
                    "from": "アリス",
                    "text": "hello",
                    "source": "board",
                    "ts": "2026-12-20T12:00:00+09:00",
                    "id": "post-1",
                    "kind": "message",
                    "reply_to": null,
                    "notified": ["bob"],
                    "not_notified": []
                }),
            ),
            (
                "board.read",
                json!({
                    "channel": "general",
                    "reader": "human:owner",
                    "upto_id": "post-1",
                    "upto_ts": "2026-12-20T12:00:00+09:00",
                    "picked_id": "post-1"
                }),
            ),
            (
                "timeline.item",
                json!({
                    "id": "tl_1",
                    "ts": "2026-12-20T12:00:00+09:00",
                    "from": "owner",
                    "to": "alice",
                    "kind": "human",
                    "text": "こんにちは",
                    "meta": {"nested": [1, 2, null]}
                }),
            ),
        ];
        for (event, data) in events {
            let hub = new_hub();
            let (_, mut rx) = hub.connect();
            hub.emit(event, data);
            actual.insert(format!("broadcast.{event}"), drain_frames(&mut rx));
        }

        let hub = new_hub();
        hub.emit_notification(json!({
            "title": "通知",
            "body": "queued",
            "meta": {"n": 1, "list": ["a", null]}
        }));
        let (_, mut rx) = hub.connect();
        actual.insert("notification-queued-flush".into(), drain_frames(&mut rx));

        let hub = new_hub();
        for i in 0..55 {
            hub.emit_notification(json!({"seq": i, "title": format!("notice-{i}")}));
        }
        let (_, mut rx) = hub.connect();
        actual.insert("notification-queue-cap".into(), drain_frames(&mut rx));

        let hub = new_hub();
        let (_, mut rx1) = hub.connect();
        let (_, mut rx2) = hub.connect();
        hub.emit("board.post", json!({"id": "p1", "text": "こんにちは"}));
        let frames1 = drain_frames(&mut rx1);
        let frames2 = drain_frames(&mut rx2);
        assert_eq!(frames1, frames2);
        actual.insert("broadcast-two-clients.client-1".into(), frames1);
        actual.insert("broadcast-two-clients.client-2".into(), frames2);

        let hub = new_hub();
        let (_, mut rx) = hub.connect();
        hub.heartbeat_tick();
        actual.insert("heartbeat-ping".into(), drain_frames(&mut rx));

        let hub = new_hub();
        let (id, mut rx) = hub.connect();
        hub.handle_client_message(id, r#"{"type":"pong"}"#);
        hub.handle_client_message(id, "[]");
        hub.handle_client_message(id, "{not json");
        actual.insert("client-messages".into(), drain_frames(&mut rx));

        assert_eq!(actual.len(), expected.len());
        let mut actual_sorted: Vec<_> = actual.into_iter().collect();
        actual_sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let mut expected_sorted: Vec<_> = expected.into_iter().collect();
        expected_sorted.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(actual_sorted, expected_sorted);
    }

    #[tokio::test]
    async fn heartbeat_loop_uses_injected_interval() {
        let (_, clock) = fake_clock();
        let hub = EventHub::with_hooks(clock, Duration::from_millis(10), Duration::from_secs(60));
        let handle = hub.spawn_heartbeat();
        let (_, mut rx) = hub.connect();
        let frame = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("injected interval produced ping")
            .expect("hub channel stays open");
        assert!(frame.starts_with(r#"{"type": "ping", "ts": "#));
        handle.abort();
    }
}
