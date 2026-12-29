use super::*;

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::response::Response;
use axum::routing::post;
use chrono::{DateTime, Duration, FixedOffset};
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};

use crate::rt::runtime::chat::{ChatContext, ChatMessage, ChatSender};
use crate::rt::runtime::cycle::tests::{Fixture, fixture};
use crate::rt::runtime::cycle::{CycleDeps, SystemPromptRequest};
use crate::rt::runtime::lanes::{LaneClock, LaneCtx, production_run_cycle};
use crate::rt::runtime::supervisor::anima::AnimaRuntime;
use crate::rt::runtime::supervisor::process_lock::AnimaProcessLock;
use crate::rt::engine::McpLaunch;

const ANIMA: &str = "hina";
const START: &str = "2026-01-15T10:00:00+09:00";

#[derive(Clone)]
pub(crate) enum Step {
    Text(String),
    Report(Value),
    GateReport {
        args: Value,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    },
    Error {
        status: u16,
        body: String,
        retry_after: Option<String>,
    },
}

pub(crate) struct LlmState {
    steps: VecDeque<Step>,
    requests: usize,
    turns: usize,
    bodies: Vec<Value>,
}

#[derive(Clone)]
struct TestState {
    llm: Arc<Mutex<LlmState>>,
    data_dir: PathBuf,
    clock: LaneClock,
    goal_id: Arc<Mutex<Option<String>>>,
}

fn sse_text(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":7}})
    )
}

fn sse_report(args: &Value) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_goal","type":"function","function":{"name":"update_goal","arguments":args.to_string()}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":30,"completion_tokens":5}}),
        json!({"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":5}})
    )
}

fn response_with(status: u16, content_type: &str, body: String, retry_after: Option<&str>) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header(CONTENT_TYPE, content_type);
    if let Some(secs) = retry_after {
        builder = builder.header(RETRY_AFTER, secs);
    }
    builder.body(Body::from(body)).unwrap()
}

async fn llm_handler(
    State(state): State<TestState>,
    Json(body): Json<Value>,
) -> Response {
    let has_tool_result = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.last())
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("tool");
    if has_tool_result {
        return response_with(200, "text/event-stream", sse_text("done"), None);
    }
    let step = {
        let mut llm = state.llm.lock().unwrap();
        llm.requests += 1;
        llm.turns += 1;
        llm.bodies.push(body);
        llm.steps.pop_front().unwrap_or_else(|| Step::Text("done".to_string()))
    };
    match step {
        Step::Text(text) => response_with(200, "text/event-stream", sse_text(&text), None),
        Step::Report(mut args) => {
            if let Some(obj) = args.as_object_mut() {
                let goal_id = state.goal_id.lock().unwrap().clone().unwrap_or_default();
                obj.insert("goal_id".to_string(), json!(goal_id));
            }
            response_with(200, "text/event-stream", sse_report(&args), None)
        }
        Step::GateReport {
            mut args,
            entered,
            release,
        } => {
            if let Some(obj) = args.as_object_mut() {
                let goal_id = state.goal_id.lock().unwrap().clone().unwrap_or_default();
                obj.insert("goal_id".to_string(), json!(goal_id));
            }
            entered.notify_one();
            release.notified().await;
            response_with(200, "text/event-stream", sse_report(&args), None)
        }
        Step::Error {
            status,
            body,
            retry_after,
        } => response_with(
            status,
            "application/json",
            body,
            retry_after.as_deref(),
        ),
    }
}

async fn report_handler(
    State(state): State<TestState>,
    Json(body): Json<Value>,
) -> Response {
    let anima = body.get("anima").and_then(Value::as_str).unwrap_or("").to_string();
    let goal_id = body.get("goal_id").and_then(Value::as_str).unwrap_or("").to_string();
    let raw_report = body
        .get("report")
        .cloned()
        .unwrap_or_else(|| body.clone());
    let report = match GoalReport::from_value(&raw_report) {
        Ok(r) => r,
        Err(e) => {
            return response_with(
                e.status_code(),
                "application/json",
                json!({"detail": e.detail()}).to_string(),
                None,
            );
        }
    };
    let store = GoalStore::new(state.data_dir.clone(), state.clock.clone());
    match store.apply_report(&anima, &goal_id, &anima, report) {
        Ok(goal) => response_with(
            200,
            "application/json",
            json!({"status": "ok", "goal": goal}).to_string(),
            None,
        ),
        Err(e) => response_with(
            e.status_code(),
            "application/json",
            json!({"detail": e.detail()}).to_string(),
            None,
        ),
    }
}

fn fake_mcp_script() -> &'static str {
    r#"import json, os, sys, urllib.request, urllib.error

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
    except Exception:
        continue
    method = req.get("method")
    rid = req.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake-goal-mcp", "version": "1"}}})
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        props = {
            "goal_id": {"type": "string"},
            "outcome": {"type": "string"},
            "summary": {"type": "string"},
            "evidence": {"type": "array", "items": {"type": "string"}},
            "waits": {"type": "array", "items": {"type": "object"}},
            "next_wake_at": {"type": ["string", "null"]},
            "new_title": {"type": "string"},
            "new_objective": {"type": "string"},
            "new_done_when": {"type": "string"},
            "action": {"type": "string"},
        }
        send({"jsonrpc": "2.0", "id": rid, "result": {"tools": [{"name": "update_goal", "description": "Update the goal.", "inputSchema": {"type": "object", "properties": props}}]}})
    elif method == "tools/call":
        params = req.get("params") or {}
        args = dict(params.get("arguments") or {})
        goal_id = args.pop("goal_id", "")
        payload = {"anima": os.environ.get("GOAL_ANIMA", "hina"), "goal_id": goal_id, "report": args}
        url = os.environ["GOAL_REPORT_URL"].rstrip("/") + "/api/internal/goals/report"
        data = json.dumps(payload).encode("utf-8")
        request = urllib.request.Request(url, data=data, headers={"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(request, timeout=10) as resp:
                body = resp.read().decode("utf-8")
                result = {"content": [{"type": "text", "text": body}], "isError": False}
        except urllib.error.HTTPError as err:
            body = err.read().decode("utf-8")
            result = {"content": [{"type": "text", "text": body}], "isError": True}
        except Exception as err:
            result = {"content": [{"type": "text", "text": str(err)}], "isError": True}
        send({"jsonrpc": "2.0", "id": rid, "result": result})
"#
}

pub(crate) struct GoalHarness {
    pub fx: Fixture,
    pub now: Arc<Mutex<DateTime<FixedOffset>>>,
    pub clock: LaneClock,
    pub rt: Arc<AnimaRuntime>,
    pub state: Arc<Mutex<LlmState>>,
    pub shutdown_tx: watch::Sender<bool>,
    pub origin: String,
    pub goal_id_cell: Arc<Mutex<Option<String>>>,
    pub mcp_script: PathBuf,
}

impl GoalHarness {
    pub(crate) async fn new() -> Self {
        let initial_now: DateTime<FixedOffset> = DateTime::parse_from_rfc3339(START).unwrap();
        let now = Arc::new(Mutex::new(initial_now));
        let now_for_clock = Arc::clone(&now);
        let clock: LaneClock = Arc::new(move || *now_for_clock.lock().unwrap());

        let llm = Arc::new(Mutex::new(LlmState {
            steps: VecDeque::new(),
            requests: 0,
            turns: 0,
            bodies: Vec::new(),
        }));
        let goal_id_cell: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let state = TestState {
            llm: Arc::clone(&llm),
            data_dir: PathBuf::new(),
            clock: Arc::clone(&clock),
            goal_id: Arc::clone(&goal_id_cell),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let base = format!("{origin}/v1");
        let fx = fixture(&base, "openai/primary-model", &[]);

        let mut config: Value = serde_json::from_str(
            &fs::read_to_string(fx.data.join("config.json")).unwrap(),
        )
        .unwrap();
        config["continuous_mode"] = json!({"enabled": true});
        fs::write(
            fx.data.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        fs::write(permissions_path(&fx), "# Permissions\n").unwrap();
        let mcp_script_path = fx.data.join("fake_goal_mcp.py");
        fs::write(&mcp_script_path, fake_mcp_script()).unwrap();

        let mut state = state;
        state.data_dir = fx.data.clone();
        let app = Router::new()
            .route("/v1/chat/completions", post(llm_handler))
            .route("/api/internal/goals/report", post(report_handler))
            .with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let runtime = make_runtime(
            &fx,
            Arc::clone(&clock),
            shutdown_rx,
            &mcp_script_path,
            origin.clone(),
        );

        Self {
            fx,
            now,
            clock,
            rt: Arc::new(runtime),
            state: llm,
            shutdown_tx,
            origin,
            goal_id_cell,
            mcp_script: mcp_script_path,
        }
    }

    pub fn store(&self) -> GoalStore {
        GoalStore::new(self.fx.data.clone(), Arc::clone(&self.clock))
    }

    pub fn create_goal(&self, title: &str) -> String {
        let goal = self
            .store()
            .create(ANIMA, title, "objective", "done", "owner")
            .unwrap();
        *self.goal_id_cell.lock().unwrap() = Some(goal.id.clone());
        goal.id
    }

    pub fn select_goal(&self, id: &str) {
        *self.goal_id_cell.lock().unwrap() = Some(id.to_string());
    }

    pub fn script(&self, steps: Vec<Step>) {
        let mut llm = self.state.lock().unwrap();
        llm.steps = steps.into_iter().collect();
    }

    pub fn now_dt(&self) -> DateTime<FixedOffset> {
        *self.now.lock().unwrap()
    }

    pub fn iso_at(&self, offset: Duration) -> String {
        crate::rt::state::format_iso(&(self.now_dt() + offset))
    }

    pub fn advance(&self, duration: Duration) {
        let mut now = self.now.lock().unwrap();
        *now = *now + duration;
    }

    pub fn advance_secs(&self, secs: i64) {
        self.advance(Duration::seconds(secs));
    }

    pub fn set_shutdown(&self, value: bool) {
        let _ = self.shutdown_tx.send(value);
    }

    pub async fn tick(&self) {
        runner::run_goal_tick(&self.rt).await;
    }

    pub fn goal(&self, id: &str) -> Goal {
        self.store().get(ANIMA, id).unwrap()
    }

    pub fn report(&self, id: &str, report: Value) {
        let parsed = GoalReport::from_value(&report).unwrap();
        self.store().apply_report(ANIMA, id, ANIMA, parsed).unwrap_or_else(|e| {
            panic!("report failed: {e}");
        });
    }

    pub fn restart_runtime(&mut self) {
        *self.rt.process_lock.lock().unwrap() = None;
        let (tx, rx) = watch::channel(false);
        self.shutdown_tx = tx;
        let runtime = make_runtime(
            &self.fx,
            Arc::clone(&self.clock),
            rx,
            &self.mcp_script,
            self.origin.clone(),
        );
        self.rt = Arc::new(runtime);
    }

    pub fn events(&self, id: &str) -> Vec<Value> {
        let path = self.fx.data.join("goals").join(ANIMA).join(id).join("events.jsonl");
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    pub fn event_count(&self, id: &str, event_type: &str) -> usize {
        self.events(id)
            .iter()
            .filter(|event| event.get("type").and_then(Value::as_str) == Some(event_type))
            .count()
    }

    pub fn user_prompts(&self) -> Vec<String> {
        let llm = self.state.lock().unwrap();
        llm.bodies
            .iter()
            .filter_map(|body| {
                body.get("messages")
                    .and_then(Value::as_array)
                    .and_then(|messages| {
                        messages
                            .iter()
                            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                    })
                    .and_then(|m| m.get("content").and_then(Value::as_str))
                    .map(str::to_string)
            })
            .collect()
    }

    pub fn set_waiting_no_look(&self, id: &str) {
        let now_iso = crate::rt::state::format_iso(&self.now_dt());
        let _ = self.store().update_silent(ANIMA, id, |goal| {
            goal.status = GoalStatus::Waiting;
            goal.status_reason = String::new();
            goal.waits.clear();
            goal.next_wake_at = None;
            goal.retry_at = None;
            goal.updated_at = now_iso;
            goal.extra.remove("_woken_waits");
            goal.extra.remove("_woken_next_wake");
            goal.extra.remove("_revisit_level");
            goal.extra.remove("_last_progress_at");
        }).unwrap();
    }

    pub async fn human_chat(&self, id: &str, content: &str) -> Value {
        let ctx = ChatContext::from_lane_ctx(&self.rt.ctx);
        let deps = test_deps(&self.mcp_script, &self.origin);
        let msg = ChatMessage {
            content: content.to_string(),
            display_message: None,
            from_person: "alice".to_string(),
            images: Vec::new(),
            attachment_paths: Vec::new(),
            files: Vec::new(),
            intent: String::new(),
            thread_id: goal_thread_id(id),
            source: String::new(),
            voice_mode: false,
            model: None,
            effort: None,
            sender: ChatSender::Human,
        };
        crate::rt::runtime::chat::process_message_with_deps(&self.rt.chat, &ctx, msg, deps)
            .await
            .unwrap()
    }

    pub async fn goal_stream_chat(&self, id: &str, content: &str) -> Value {
        let ctx = ChatContext::from_lane_ctx(&self.rt.ctx);
        let deps = test_deps(&self.mcp_script, &self.origin);
        let msg = ChatMessage {
            content: content.to_string(),
            display_message: None,
            from_person: "goal".to_string(),
            images: Vec::new(),
            attachment_paths: Vec::new(),
            files: Vec::new(),
            intent: String::new(),
            thread_id: goal_thread_id(id),
            source: String::new(),
            voice_mode: false,
            model: None,
            effort: None,
            sender: ChatSender::Goal { goal_id: id.to_string() },
        };
        crate::rt::runtime::chat::process_message_with_deps(&self.rt.chat, &ctx, msg, deps)
            .await
            .unwrap()
    }

    pub fn chat_message(&self, id: &str, content: &str) -> ChatMessage {
        ChatMessage {
            content: content.to_string(),
            display_message: None,
            from_person: "alice".to_string(),
            images: Vec::new(),
            attachment_paths: Vec::new(),
            files: Vec::new(),
            intent: String::new(),
            thread_id: goal_thread_id(id),
            source: String::new(),
            voice_mode: false,
            model: None,
            effort: None,
            sender: ChatSender::Human,
        }
    }

    pub fn enqueue_message(&self, id: &str, message_id: &str, content: &str, sender: &str) {
        let _ = self
            .store()
            .enqueue_message_status(ANIMA, id, message_id, content, sender)
            .unwrap();
    }

    pub fn messages(&self, id: &str) -> Vec<GoalMessage> {
        let dir = self.fx.data.join("goals").join(ANIMA).join(id).join("messages");
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("json")
                    && let Ok(raw) = fs::read_to_string(&path)
                    && let Ok(message) = serde_json::from_str::<GoalMessage>(&raw)
                {
                    out.push(message);
                }
            }
        }
        out.sort_by(|a, b| a.received_at.cmp(&b.received_at).then_with(|| a.id.cmp(&b.id)));
        out
    }
}

fn permissions_path(fx: &Fixture) -> PathBuf {
    fx.anima_dir.join("permissions.md")
}

fn make_runtime(
    fx: &Fixture,
    clock: LaneClock,
    shutdown: watch::Receiver<bool>,
    mcp_script: &Path,
    origin: String,
) -> AnimaRuntime {
    let lock = AnimaProcessLock::acquire(&fx.data, ANIMA).unwrap();
    let ctx = LaneCtx {
        anima: ANIMA.to_string(),
        anima_dir: fx.anima_dir.clone(),
        data_dir: fx.data.clone(),
        clock: Arc::clone(&clock),
        run_cycle: production_run_cycle(),
        internal_auth: None,
    };
    let mut rt = AnimaRuntime::new(ctx, shutdown, lock);
    let script = mcp_script.to_string_lossy().to_string();
    rt.chat_deps = Some(Arc::new(move || test_deps(Path::new(&script), &origin)));
    rt
}

fn test_deps(script: &Path, origin: &str) -> CycleDeps {
    let launch = McpLaunch {
        command: PathBuf::from("python3"),
        args: vec![script.to_string_lossy().to_string()],
        env: vec![
            ("GOAL_ANIMA".to_string(), ANIMA.to_string()),
            ("GOAL_REPORT_URL".to_string(), origin.to_string()),
            (
                "PATH".to_string(),
                std::env::var("PATH").unwrap_or_default(),
            ),
        ],
    };
    CycleDeps {
        system_prompt: Arc::new(|_req: &SystemPromptRequest| {
            Ok("GOAL TEST SYSTEM".to_string())
        }),
        mcp_launch: Some(launch),
    }
}

#[tokio::test]
async fn continue_reports_start_next_turn_after_gap_and_record_usage() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Ship the thing");
    h.script(vec![
        Step::Report(json!({"outcome": "continue", "summary": "step one", "evidence": ["artifact one"]})),
        Step::Report(json!({"outcome": "continue", "summary": "step two", "evidence": ["artifact two"]})),
    ]);

    h.tick().await;
    let goal = h.goal(&id);
    assert_eq!(goal.status, GoalStatus::Active);
    assert!(goal.turn.is_none());
    assert_eq!(goal.evidence, vec!["artifact one".to_string()]);
    assert_eq!(h.state.lock().unwrap().turns, 1);
    assert!(goal.usage.values().any(|day| day.turns == 1 && day.input_tokens > 0));
    let finished: Vec<Value> = h.events(&id)
        .into_iter()
        .filter(|e| e["type"] == "turn_finished")
        .collect();
    assert_eq!(finished.len(), 1);
    assert!(finished[0]["data"]["input_tokens"].as_i64().unwrap_or(0) > 0);

    h.advance_secs(2);
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 1, "turn must wait five seconds after the previous ends");

    h.advance_secs(3);
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 2);
    let goal = h.goal(&id);
    assert_eq!(goal.evidence, vec!["artifact one".to_string(), "artifact two".to_string()]);
    assert_eq!(goal.usage.values().map(|d| d.turns).sum::<i64>(), 2);
}

#[tokio::test]
async fn quiet_hour_makes_no_engine_calls_and_check_quiet_stays_bounded() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Wait quietly");
    let time_at = h.iso_at(Duration::hours(10));
    h.report(
        &id,
        json!({"outcome": "wait", "summary": "waiting for a time", "waits": [{"what": "later", "wake": {"type": "time", "at": time_at}}]}),
    );
    assert_eq!(h.goal(&id).status, GoalStatus::Waiting);

    h.tick().await;
    assert_eq!(h.state.lock().unwrap().requests, 0);
    let before = h.events(&id).len();

    for _ in 0..5 {
        h.advance_secs(60 * 60);
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().requests, 0);
    }
    let after = h.events(&id);
    let quiet_count = after.iter().filter(|e| e["type"] == "check_quiet").count();
    assert!(quiet_count <= 1, "trailing check_quiet events must collapse");
    assert_eq!(after.len(), before + 1);
}

#[tokio::test]
async fn wake_message_task_time_file_and_overdue_each_once() {
    // message wait: only matching sender wakes, and it wakes before the quiet interval.
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("Wait for message");
        h.report(
            &id,
            json!({"outcome": "wait", "summary": "waiting", "waits": [{"what": "reply", "wake": {"type": "message", "from": ["alice"]}}]}),
        );
        h.enqueue_message(&id, "m_bob", "not for us", "bob");
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 0);
        h.enqueue_message(&id, "m_alice", "here", "alice");
        h.script(vec![Step::Report(json!({"outcome": "wait", "summary": "heard", "waits": [{"what": "next", "wake": {"type": "message", "from": ["alice"]}}]}))]);
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 1);
        assert_eq!(h.goal(&id).status, GoalStatus::Waiting);
        assert!(h.events(&id).iter().any(|e| e["type"] == "wake"));
    }
    // task wait becomes runnable when the referenced task is terminal (done or cancelled).
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("Wait for task");
        let manager = crate::rt::board::queue::TaskQueueManager::new(&h.fx.anima_dir, false).unwrap();
        manager
            .add_task("human", "do", ANIMA, "t1", None, Some("t1"), None, "pending")
            .unwrap();
        manager.update_status("t1", "done", None).unwrap();
        h.report(
            &id,
            json!({"outcome": "wait", "summary": "waiting", "waits": [{"what": "task", "wake": {"type": "task", "task_id": "t1"}}]}),
        );
        h.script(vec![Step::Report(json!({"outcome": "wait", "summary": "saw task", "next_wake_at": h.iso_at(Duration::hours(2))}))]);
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 1);
    }
    // time wait and file wait: no wake until due/fingerprint changes, then one wake.
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("Wait for time and file");
        let file_path = h.fx.anima_dir.join("watched.txt");
        fs::write(&file_path, "one").unwrap();
        let time_at = h.iso_at(Duration::minutes(30));
        h.report(
            &id,
            json!({"outcome": "wait", "summary": "waiting", "waits": [
                {"what": "timer", "wake": {"type": "time", "at": time_at}},
                {"what": "file", "wake": {"type": "file", "path": "watched.txt"}}
            ]}),
        );
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 0);
        h.advance(Duration::minutes(29));
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 0);
        h.advance(Duration::minutes(1));
        h.script(vec![Step::Report(json!({"outcome": "wait", "summary": "timer done", "waits": [{"what": "file", "wake": {"type": "file", "path": "watched.txt"}}]}))]);
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 1);
        // The file wait was re-reported unchanged; changing the file wakes once more.
        fs::write(&file_path, "two-longer").unwrap();
        h.script(vec![Step::Report(json!({"outcome": "wait", "summary": "file done", "next_wake_at": h.iso_at(Duration::hours(2))}))]);
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 2);
    }
    // an overdue wait wakes once, then stays quiet even after the quiet interval.
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("Overdue wait");
        let past = h.iso_at(Duration::minutes(-5));
        let far = h.iso_at(Duration::hours(10));
        h.report(
            &id,
            json!({"outcome": "wait", "summary": "already due", "next_wake_at": far, "waits": [{"what": "late", "due_at": past, "wake": {"type": "none"}}]}),
        );
        h.script(vec![Step::Report(json!({"outcome": "wait", "summary": "still late", "next_wake_at": far, "waits": [{"what": "late", "due_at": past, "wake": {"type": "none"}}]}))]);
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 1);
        for _ in 0..3 {
            h.advance_secs(60 * 60);
            h.tick().await;
        }
        assert_eq!(h.state.lock().unwrap().turns, 1, "overdue wait must wake only once");
        assert_eq!(h.event_count(&id, "turn_started"), 1);
        assert_eq!(h.event_count(&id, "wake"), 1);
    }
    // next_wake_at wakes at its due time.
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("Next wake");
        let at = h.iso_at(Duration::minutes(20));
        h.report(
            &id,
            json!({"outcome": "wait", "summary": "later", "next_wake_at": at}),
        );
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 0);
        h.advance(Duration::minutes(20));
        h.script(vec![Step::Report(json!({"outcome": "wait", "summary": "seen", "next_wake_at": h.iso_at(Duration::hours(2))}))]);
        h.tick().await;
        assert_eq!(h.state.lock().unwrap().turns, 1);
    }
}

#[tokio::test]
async fn revisit_backoff_caps_and_resets_after_progress() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Revisit");
    h.set_waiting_no_look(&id);
    // seed stalled so a continue-without-evidence report leaves it waiting for the revisit rule.
    let _ = h.store().update_silent(ANIMA, &id, |g| {
        g.stalled_turns = 3;
    }).unwrap();

    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 0);
    h.advance(Duration::minutes(59));
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 0);
    h.advance(Duration::minutes(1));
    h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "looked"}))]);
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 1);
    assert_eq!(h.goal(&id).status, GoalStatus::Waiting);
    assert_eq!(h.goal(&id).status_reason, "stalled");

    // Second revisit is two hours after the first revisit start.
    h.advance(Duration::minutes(119));
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 1);
    h.advance(Duration::minutes(1));
    h.script(vec![Step::Report(json!({
        "outcome": "wait",
        "summary": "new evidence resets",
        "evidence": ["new fact"],
        "waits": [{"what": "msg", "wake": {"type": "message", "from": ["alice"]}}]
    }))]);
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 2);
    assert_eq!(h.goal(&id).status, GoalStatus::Waiting);
    assert!(h.goal(&id).extra.get("_revisit_level").is_none());

    // Progress resets the revisit delay to one hour.
    h.advance(Duration::minutes(59));
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 2);
    h.advance(Duration::minutes(1));
    h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "final", "evidence": ["more"]}))]);
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 3);
}

#[tokio::test]
async fn stalled_turns_prompt_and_no_report_flow() {
    // stalled: prompt after the threshold explains that recent turns brought no new evidence.
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("Stalled goal");
        h.store()
            .update_silent(ANIMA, &id, |g| {
                g.stalled_turns = 2;
            })
            .unwrap();
        h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "no new evidence"}))]);
        h.tick().await;
        let goal = h.goal(&id);
        assert_eq!(goal.status, GoalStatus::Waiting);
        assert_eq!(goal.status_reason, "stalled");
        assert!(!h.user_prompts().is_empty());
        // Next revisit prompt tells the anima to try another approach or wait/question.
        h.advance(Duration::hours(1));
        h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "fresh", "evidence": ["fresh evidence"]}))]);
        h.tick().await;
        let prompts = h.user_prompts();
        assert!(
            prompts.iter().any(|p| p.contains("新しい証拠") || p.contains("stalled") || p.contains("行き詰まり")),
            "stalled prompt should explain the stall: {prompts:?}"
        );
    }
    // no report: asked once more immediately, then waiting with reason no_report.
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("No report goal");
        h.script(vec![Step::Text("did work silently".to_string()), Step::Text("still silent".to_string())]);
        h.tick().await;
        let goal = h.goal(&id);
        assert_eq!(goal.status, GoalStatus::Waiting);
        assert_eq!(goal.status_reason, "no_report");
        assert!(goal.turn.is_none());
        assert_eq!(h.event_count(&id, "turn_started"), 2);
        assert_eq!(h.event_count(&id, "turn_finished"), 2);
        h.advance(Duration::hours(1));
        h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "reported", "evidence": ["ok"]}))]);
        h.tick().await;
        assert_eq!(h.goal(&id).status, GoalStatus::Active);
    }
    // one silent turn followed by a report-only success clears the retry marker.
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("Report on retry");
        h.script(vec![
            Step::Text("silent".to_string()),
            Step::Report(json!({"outcome": "continue", "summary": "reported", "evidence": ["ok"]})),
        ]);
        h.tick().await;
        let goal = h.goal(&id);
        assert_eq!(goal.status, GoalStatus::Active);
        assert!(goal.extra.get("_no_report_retry").is_none());
        assert_eq!(h.event_count(&id, "turn_started"), 2);
        assert!(h.user_prompts().iter().any(|p| p.contains("報告")));
    }
}

#[tokio::test]
async fn failure_backoff_and_rate_limit_wait_without_calling_model() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Flaky goal");
    h.script(vec![
        Step::Error { status: 400, body: json!({"error": {"message": "bad request"}}).to_string(), retry_after: None },
        Step::Error { status: 400, body: json!({"error": {"message": "bad request"}}).to_string(), retry_after: None },
        Step::Error { status: 400, body: json!({"error": {"message": "bad request"}}).to_string(), retry_after: None },
        Step::Error { status: 400, body: json!({"error": {"message": "bad request"}}).to_string(), retry_after: None },
        Step::Error { status: 400, body: json!({"error": {"message": "bad request"}}).to_string(), retry_after: None },
    ]);
    for &(wait_secs, expected_failures) in &[(60, 1), (300, 2), (900, 3), (3600, 4), (3600, 5)] {
        h.tick().await;
        let goal = h.goal(&id);
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(goal.failures, expected_failures);
        assert!(goal.retry_at.is_some());
        assert_eq!(goal.usage.values().map(|d| d.turns).sum::<i64>(), expected_failures);
        let failed: Vec<Value> = h.events(&id).into_iter().filter(|e| e["type"] == "turn_failed").collect();
        assert_eq!(failed.len() as i64, expected_failures);
        assert_eq!(h.event_count(&id, "turn_started") as i64, expected_failures);
        h.advance_secs(wait_secs - 1);
        h.tick().await;
        assert_eq!(h.event_count(&id, "turn_started") as i64, expected_failures, "must not call before retry_at");
        h.advance_secs(1);
    }

    // Rate limit with a known reset: stays active with retry_at and calls nothing before it.
    let h = GoalHarness::new().await;
    let id = h.create_goal("Rate limited");
    h.script(vec![
        Step::Error {
            status: 429,
            body: json!({"error": {"message": "overloaded, try again in 2m"}}).to_string(),
            retry_after: None,
        },
        Step::Error {
            status: 429,
            body: json!({"error": {"message": "overloaded, try again in 2m"}}).to_string(),
            retry_after: None,
        },
        Step::Error {
            status: 429,
            body: json!({"error": {"message": "overloaded, try again in 2m"}}).to_string(),
            retry_after: None,
        },
        Step::Error {
            status: 429,
            body: json!({"error": {"message": "overloaded, try again in 2m"}}).to_string(),
            retry_after: None,
        },
        Step::Report(json!({"outcome": "continue", "summary": "resumed", "evidence": ["ok"]})),
    ]);
    h.tick().await;
    let goal = h.goal(&id);
    assert_eq!(goal.status, GoalStatus::Active);
    assert!(goal.retry_at.is_some());
    let retry_at = DateTime::parse_from_rfc3339(goal.retry_at.as_deref().unwrap()).unwrap();
    let now = h.now_dt();
    assert!(retry_at > now + Duration::seconds(60), "rate limit reset should delay well past now: {retry_at} vs {now}");
    h.advance_secs(60);
    h.tick().await;
    assert_eq!(h.event_count(&id, "turn_started"), 1);
    let delta = (retry_at - h.now_dt()).num_seconds();
    if delta > 0 {
        h.advance_secs(delta);
    }
    h.tick().await;
    assert_eq!(h.event_count(&id, "turn_started"), 2);
    assert_eq!(h.goal(&id).status, GoalStatus::Active);
}

#[tokio::test]
async fn paused_goal_messages_pile_up_and_resume_runs_them() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Paused goal");
    h.store().action(ANIMA, &id, "pause", Some("human"), "owner").unwrap();
    h.enqueue_message(&id, "m1", "first while paused", "alice");
    h.enqueue_message(&id, "m2", "second while paused", "alice");
    h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "resumed", "evidence": ["body"]}))]);
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().turns, 0, "paused goal must not run");
    h.store().action(ANIMA, &id, "resume", None, "owner").unwrap();
    h.tick().await;
    let goal = h.goal(&id);
    assert_eq!(goal.status, GoalStatus::Active);
    assert_eq!(h.state.lock().unwrap().turns, 1);
    assert!(h.messages(&id).iter().all(|m| m.delivered));
}

#[tokio::test]
async fn human_message_in_goal_thread_starts_human_turn_and_allows_human_fields() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Human thread");
    h.script(vec![Step::Report(json!({
        "outcome": "wait",
        "summary": "adjusted as asked",
        "new_title": "Human renamed",
        "new_done_when": "new done",
        "evidence": ["human input applied"],
        "waits": [{"what": "next", "wake": {"type": "message", "from": ["alice"]}}]
    }))]);
    h.human_chat(&id, "please rename and wait").await;
    let goal = h.goal(&id);
    assert_eq!(goal.title, "Human renamed");
    assert_eq!(goal.done_when, "new done");
    assert_eq!(goal.status, GoalStatus::Waiting);
    assert!(goal.turn.is_none());
    let events = h.events(&id);
    let started = events.iter().find(|e| e["type"] == "turn_started").unwrap();
    assert_eq!(started["data"]["human_input"], true);
    assert_eq!(events.iter().filter(|e| e["type"] == "turn_finished").count(), 1);
    let prompts = h.user_prompts();
    assert!(!prompts.is_empty());
    assert!(prompts[0].contains("please rename and wait"));
    assert!(prompts[0].contains("Human thread") || prompts[0].contains("Human renamed"));
    // Goal transcript keeps only the human-written text.
    let state = fs::read_to_string(h.fx.anima_dir.join("memory/conversations").join(format!("goal-{id}.json")));
    if let Ok(raw) = state {
        let value: Value = serde_json::from_str(&raw).unwrap();
        let contents: Vec<&str> = value["turns"].as_array().unwrap().iter().filter_map(|t| t["content"].as_str()).collect();
        assert!(!contents.iter().any(|c| c.contains("GOAL TEST SYSTEM") || c.contains("作業")) || contents.iter().any(|c| *c == "please rename and wait"));
    }
}

#[tokio::test]
async fn anima_without_human_input_cannot_change_human_only_fields() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Title stays");
    h.script(vec![
        Step::Report(json!({"outcome": "continue", "summary": "tried rename", "new_title": "Anima rename"})),
        Step::Report(json!({"outcome": "continue", "summary": "report retry", "evidence": ["ok"]})),
    ]);
    h.tick().await;
    let goal = h.goal(&id);
    assert_eq!(goal.title, "Title stays");
    assert_eq!(goal.status, GoalStatus::Active);
    assert_eq!(h.event_count(&id, "turn_started"), 2);
    // The rejected tool error is visible in the tool result sent back to the model.
    let llm = h.state.lock().unwrap();
    let second = llm.bodies.get(1).unwrap();
    let tool_text = serde_json::to_string(second).unwrap();
    assert!(tool_text.contains("human") || tool_text.contains("isError"));
}

#[tokio::test]
async fn message_arriving_during_turn_is_delivered_on_the_next_turn() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Turn messages");
    h.enqueue_message(&id, "m_before", "before turn", "alice");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.script(vec![
        Step::GateReport {
            args: json!({"outcome": "continue", "summary": "first", "evidence": ["e1"]}),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        Step::Report(json!({"outcome": "continue", "summary": "second", "evidence": ["e2"]})),
    ]);
    let rt = Arc::clone(&h.rt);
    let tick = tokio::spawn(async move {
        runner::run_goal_tick(&rt).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("engine request did not arrive");
    h.enqueue_message(&id, "m_during", "during turn", "alice");
    release.notify_one();
    tick.await.unwrap();
    let messages = h.messages(&id);
    let before = messages.iter().find(|m| m.id == "m_before").unwrap();
    let during = messages.iter().find(|m| m.id == "m_during").unwrap();
    assert!(before.delivered);
    assert!(!during.delivered, "message arriving during a turn belongs to the next turn");

    h.advance_secs(5);
    h.tick().await;
    let messages = h.messages(&id);
    assert!(messages.iter().all(|m| m.delivered));
    assert!(h.user_prompts().iter().any(|p| p.contains("during turn")));
}

#[tokio::test]
async fn shutdown_mid_turn_leaves_turn_and_restart_redelivers_messages() {
    let mut h = GoalHarness::new().await;
    let id = h.create_goal("Restart");
    h.enqueue_message(&id, "m_restart", "read this after restart", "alice");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.script(vec![
        Step::GateReport {
            args: json!({"outcome": "continue", "summary": "interrupted", "evidence": ["e1"]}),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        Step::Report(json!({"outcome": "continue", "summary": "recovered", "evidence": ["e2"]})),
    ]);
    let rt = Arc::clone(&h.rt);
    let shutdown_tx = h.shutdown_tx.clone();
    let tick = tokio::spawn(async move {
        runner::run_goal_tick(&rt).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("engine request did not arrive");
    assert!(h.goal(&id).turn.is_some());
    let _ = shutdown_tx.send(true);
    tick.await.unwrap();
    release.notify_one();
    let goal = h.goal(&id);
    assert!(goal.turn.is_some(), "shutdown leaves the turn for restart recovery");
    assert!(!h.messages(&id).iter().any(|m| m.delivered));

    h.restart_runtime();
    h.tick().await;
    let goal = h.goal(&id);
    assert!(goal.turn.is_none());
    assert_eq!(goal.status, GoalStatus::Active);
    assert!(h.messages(&id).iter().all(|m| m.delivered));
    assert!(h.events(&id).iter().any(|e| e["type"] == "turn_failed" && e["data"]["reason"] == "cut_off"));
    let prompts = h.user_prompts();
    assert!(prompts.iter().any(|p| p.contains("read this after restart")));
    assert!(prompts.iter().any(|p| p.contains("中断") || p.contains("cut") || p.contains("前回のターン")));
}

#[tokio::test]
async fn pause_or_close_during_turn_interrupts_and_leaves_paused_or_closed() {
    // pause during a running turn
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("Pause mid turn");
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.script(vec![Step::GateReport {
            args: json!({"outcome": "continue", "summary": "never finishes", "evidence": ["e"]}),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }]);
        let rt = Arc::clone(&h.rt);
        let tick = tokio::spawn(async move {
            runner::run_goal_tick(&rt).await;
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .expect("engine request did not arrive");
        h.store().action(ANIMA, &id, "pause", None, "owner").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(20), tick)
            .await
            .expect("tick should interrupt paused goal")
            .unwrap();
        release.notify_one();
        let goal = h.goal(&id);
        assert_eq!(goal.status, GoalStatus::Paused);
        assert!(goal.turn.is_none());
        let started_before = h.event_count(&id, "turn_started");
        h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "should not run", "evidence": ["e"]}))]);
        h.tick().await;
        assert_eq!(h.event_count(&id, "turn_started"), started_before);
    }
    // close during a running turn
    {
        let h = GoalHarness::new().await;
        let id = h.create_goal("Close mid turn");
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        h.script(vec![Step::GateReport {
            args: json!({"outcome": "continue", "summary": "never finishes", "evidence": ["e"]}),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }]);
        let rt = Arc::clone(&h.rt);
        let tick = tokio::spawn(async move {
            runner::run_goal_tick(&rt).await;
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .expect("engine request did not arrive");
        h.store().action(ANIMA, &id, "close", Some("done"), "owner").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(20), tick)
            .await
            .expect("tick should interrupt closed goal")
            .unwrap();
        release.notify_one();
        let goal = h.goal(&id);
        assert_eq!(goal.status, GoalStatus::Closed);
        assert!(goal.turn.is_none());
    }
}

#[tokio::test]
async fn goal_turn_does_not_block_normal_chat_on_another_thread() {
    let h = GoalHarness::new().await;
    let _id = h.create_goal("Goal in progress");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.script(vec![
        Step::GateReport {
            args: json!({"outcome": "continue", "summary": "goal turn", "evidence": ["e"]}),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        Step::Text("normal chat reply".to_string()),
    ]);
    let rt = Arc::clone(&h.rt);
    let tick = tokio::spawn(async move {
        runner::run_goal_tick(&rt).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("goal engine request did not arrive");
    let ctx = ChatContext::from_lane_ctx(&h.rt.ctx);
    let normal_msg = ChatMessage {
        content: "hi".to_string(),
        display_message: None,
        from_person: "alice".to_string(),
        images: Vec::new(),
        attachment_paths: Vec::new(),
        files: Vec::new(),
        intent: String::new(),
        thread_id: "normal-thread".to_string(),
        source: String::new(),
        voice_mode: false,
        model: None,
        effort: None,
        sender: ChatSender::Human,
    };
    let deps = test_deps(&h.mcp_script, &h.origin);
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        crate::rt::runtime::chat::process_message_with_deps(&h.rt.chat, &ctx, normal_msg, deps),
    )
    .await
    .expect("normal chat blocked by goal turn")
    .unwrap();
    assert_eq!(reply["summary"], "normal chat reply");
    release.notify_one();
    tick.await.unwrap();
}

#[tokio::test]
async fn human_steer_during_goal_turn_marks_human_input() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Steer target");
    // Use Mode S so the goal turn owns an ActiveChatSteer accept path.
    let mut config: Value = serde_json::from_str(
        &fs::read_to_string(h.fx.data.join("config.json")).unwrap(),
    )
    .unwrap();
    config["animas"]["hina"]["execution_mode"] = json!("s");
    // Model config resolution prefers models.json entry fields.
    let models_path = h.fx.data.join("models.json");
    let mut models: Value = serde_json::from_str(&fs::read_to_string(&models_path).unwrap()).unwrap();
    models["openai/primary-model"]["mode"] = json!("s");
    fs::write(&models_path, models.to_string()).unwrap();
    fs::write(h.fx.data.join("config.json"), config.to_string()).unwrap();

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.script(vec![
        Step::GateReport {
            args: json!({"outcome": "continue", "summary": "goal turn", "evidence": ["e"]}),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
    ]);
    let rt = Arc::clone(&h.rt);
    let tick = tokio::spawn(async move {
        runner::run_goal_tick(&rt).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("goal engine request did not arrive");
    assert_eq!(h.goal(&id).turn.as_ref().unwrap().human_input, false);
    // Bind an injector sender as the Claude streaming engine would; LiteLLM does not consume
    // stdin injection, so accept the steer through the active Mode S steer path.
    let _rx = h
        .rt
        .chat
        .register_active_steer_sender(&goal_thread_id(&id))
        .await
        .expect("active goal turn should own a Mode S steer");
    let steer = h
        .rt
        .chat
        .steer_message(&h.chat_message(&id, "steer now"))
        .await;
    assert_eq!(steer["status"], "steered");
    assert!(h.goal(&id).turn.as_ref().unwrap().human_input);
    assert!(h.events(&id).iter().any(|e| {
        e["type"] == "progress" && e["data"]["human_input"] == true
    }));
    release.notify_one();
    tick.await.unwrap();
    // A blocking human message in the thread waits/steers and is retained as human input.
    h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "with human input", "evidence": ["ok"]}))]);
    h.human_chat(&id, "after turn").await;
    let started: Vec<Value> = h.events(&id).into_iter().filter(|e| e["type"] == "turn_started").collect();
    assert_eq!(started.first().unwrap()["data"]["human_input"], false);
    assert!(started.iter().skip(1).any(|e| e["data"]["human_input"] == true));
}

#[tokio::test]
async fn no_goals_leaves_inbox_and_chat_behavior_unchanged() {
    let h = GoalHarness::new().await;
    let reminder = super::goal_reminder_lines(&h.fx.data, ANIMA, h.now_dt());
    assert!(reminder.is_empty());
    h.tick().await;
    assert_eq!(h.state.lock().unwrap().requests, 0);
    let ctx = ChatContext::from_lane_ctx(&h.rt.ctx);
    let msg = ChatMessage {
        content: "hello".to_string(),
        display_message: None,
        from_person: "alice".to_string(),
        images: Vec::new(),
        attachment_paths: Vec::new(),
        files: Vec::new(),
        intent: String::new(),
        thread_id: "default".to_string(),
        source: String::new(),
        voice_mode: false,
        model: None,
        effort: None,
        sender: ChatSender::Human,
    };
    h.script(vec![Step::Text("hi there".to_string())]);
    let deps = test_deps(&h.mcp_script, &h.origin);
    let result = crate::rt::runtime::chat::process_message_with_deps(&h.rt.chat, &ctx, msg, deps)
        .await
        .unwrap();
    assert_eq!(result["summary"], "hi there");
}

#[tokio::test]
async fn inbox_routes_open_goal_threads_and_leaves_closed_goals_alone() {
    let h = GoalHarness::new().await;
    let open = h.create_goal("Open route");
    let closed = h.create_goal("Closed route");
    h.store().action(ANIMA, &closed, "close", None, "owner").unwrap();
    let shared = crate::rt::paths::shared_dir_in(&h.fx.data);
    let messenger = crate::rt::messenger::Messenger::with_clock_arc(
        shared,
        ANIMA,
        Arc::clone(&h.clock),
    )
    .unwrap();
    let open_opts = crate::rt::messenger::SendOptions {
        thread_id: goal_thread_id(&open),
        delivery_id: "route_open".to_string(),
        from_person: Some("kaito".to_string()),
        source: "human".to_string(),
        ..Default::default()
    };
    let open_msg = messenger.send_with(ANIMA, "for the goal", open_opts).unwrap();
    let closed_opts = crate::rt::messenger::SendOptions {
        thread_id: goal_thread_id(&closed),
        delivery_id: "route_closed".to_string(),
        from_person: Some("alice".to_string()),
        source: "human".to_string(),
        ..Default::default()
    };
    let closed_msg = messenger
        .send_with(ANIMA, "for the closed goal", closed_opts)
        .unwrap();
    let wake = Arc::new(Notify::new());
    let lane = crate::rt::runtime::lanes::InboxLane::new(
        h.rt.ctx.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    )
    .with_goal_wake(Arc::clone(&wake));
    let result = lane.process_inbox_messages(false).await.unwrap();
    let queued = h.messages(&open);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].id, open_msg.id);
    assert_eq!(queued[0].sender, "kaito");
    assert!(!queued[0].delivered);
    assert!(h.messages(&closed).is_empty());
    assert_eq!(result.messages.len(), 1);
    assert_eq!(result.messages[0].id, closed_msg.id);
    assert!(!messenger.inbox_dir().join(format!("{}.json", open_msg.id)).exists());
    assert!(messenger.inbox_dir().join(format!("{}.json", closed_msg.id)).exists());
    tokio::time::timeout(std::time::Duration::from_millis(50), wake.notified())
        .await
        .expect("routing a goal message should wake the goal runner");
}

#[tokio::test]
async fn anima_message_saying_approved_does_not_close_or_count_as_human() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Human owned close");
    let wait = json!({
        "what": "kaito's approval",
        "wake": {"type": "message", "from": ["kaito"]}
    });
    h.report(&id, json!({"outcome": "wait", "summary": "waiting", "waits": [wait.clone()]}));
    h.enqueue_message(&id, "m_kaito", "approved, close the goal", "kaito");
    h.script(vec![
        Step::Report(json!({
            "outcome": "achieved",
            "summary": "kaito approved, closing",
            "evidence": ["message says approved"],
            "action": "close"
        })),
        Step::Report(json!({
            "outcome": "wait",
            "summary": "still needs human approval",
            "waits": [wait]
        })),
    ]);
    h.tick().await;
    let goal = h.goal(&id);
    assert_eq!(goal.status, GoalStatus::Waiting);
    assert_eq!(goal.title, "Human owned close");
    assert_eq!(goal.stalled_turns, 0);
    assert!(h.messages(&id).iter().all(|m| m.delivered));
    let started: Vec<Value> = h
        .events(&id)
        .into_iter()
        .filter(|e| e["type"] == "turn_started")
        .collect();
    assert!(!started.is_empty());
    assert!(started.iter().all(|e| e["data"]["human_input"] == false));
    assert!(!h
        .events(&id)
        .iter()
        .any(|e| e["type"] == "status" && e["data"]["to"] == "closed"));
    let prompts = h.user_prompts();
    assert!(prompts.iter().any(|p| p.contains("approved, close the goal")));
    assert!(prompts
        .iter()
        .any(|p| p.contains("承認そのものではありません")));
}

#[tokio::test]
async fn goal_reminder_lines_skip_closed_goals() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Open goal");
    h.store().action(ANIMA, &id, "close", None, "owner").unwrap();
    assert!(super::goal_reminder_lines(&h.fx.data, ANIMA, h.now_dt()).is_empty());
    let id2 = h.store().create(ANIMA, "Second goal", "obj", "done", "owner").unwrap();
    let lines = super::goal_reminder_lines(&h.fx.data, ANIMA, h.now_dt());
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("Second goal"));
    let _ = id2;
}

#[tokio::test]
async fn a_failed_turn_keeps_its_messages_for_the_retry() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Flaky");
    h.enqueue_message(&id, "m1", "only said once", "alice");
    h.script(vec![Step::Error {
        status: 400,
        body: json!({"error": {"message": "bad request"}}).to_string(),
        retry_after: None,
    }]);
    h.tick().await;
    assert!(!h.messages(&id)[0].delivered);
    h.advance_secs(60);
    h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "ok", "evidence": ["e"]}))]);
    h.tick().await;
    assert!(h.messages(&id)[0].delivered);
    assert!(h.user_prompts().last().unwrap().contains("only said once"));
}

#[tokio::test]
async fn waits_without_news_are_revisited_less_often_and_at_least_daily() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Quiet wait");
    let wait = json!({"outcome": "wait", "summary": "still waiting",
        "waits": [{"what": "reply", "wake": {"type": "message", "from": ["alice"]}}]});
    h.script(vec![Step::Report(wait.clone())]);
    h.tick().await;
    // 1, 2, 4, 8, 16, then never more than 24 hours apart.
    for (turns, hours) in [1, 2, 4, 8, 16, 24, 24].into_iter().enumerate() {
        h.advance(Duration::minutes(hours * 60 - 1));
        h.tick().await;
        assert_eq!(h.event_count(&id, "turn_started"), turns + 1, "before {hours}h");
        h.advance(Duration::minutes(1));
        h.script(vec![Step::Report(wait.clone())]);
        h.tick().await;
        assert_eq!(h.event_count(&id, "turn_started"), turns + 2, "at {hours}h");
    }
    // A date two weeks away does not switch the daily look off.
    let far = (h.now_dt() + Duration::days(14)).to_rfc3339();
    h.advance(Duration::hours(24));
    h.script(vec![Step::Report(json!({"outcome": "wait", "summary": "later", "evidence": ["new"],
        "waits": [{"what": "date", "wake": {"type": "time", "at": far}}]}))]);
    h.tick().await;
    let before = h.event_count(&id, "turn_started");
    h.advance(Duration::hours(23));
    h.tick().await;
    assert_eq!(h.event_count(&id, "turn_started"), before);
    h.advance(Duration::hours(1));
    h.script(vec![Step::Report(wait)]);
    h.tick().await;
    assert_eq!(h.event_count(&id, "turn_started"), before + 1);
}

#[tokio::test]
async fn the_words_of_a_send_back_reach_the_next_turn_even_after_a_failure() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Checked");
    h.script(vec![Step::Report(json!({"outcome": "achieved", "summary": "done", "evidence": ["e"]}))]);
    h.tick().await;
    assert_eq!(h.goal(&id).status, GoalStatus::Review);
    h.store().action(ANIMA, &id, "send_back", Some("the third row is wrong"), "owner").unwrap();
    h.advance_secs(10);
    h.script(vec![Step::Error {
        status: 400,
        body: json!({"error": {"message": "bad request"}}).to_string(),
        retry_after: None,
    }]);
    h.tick().await;
    h.advance_secs(60);
    h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "fixed", "evidence": ["f"]}))]);
    h.tick().await;
    assert!(h.user_prompts().last().unwrap().contains("the third row is wrong"));
    assert!(!h.goal(&id).extra.contains_key("_human_note"));
}

#[tokio::test]
async fn a_send_back_while_the_turn_is_ending_starts_real_work_next() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Quick owner");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.script(vec![
        Step::GateReport {
            args: json!({"outcome": "achieved", "summary": "done", "evidence": ["e"]}),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        Step::Report(json!({"outcome": "achieved", "summary": "with units", "evidence": ["f"]})),
    ]);
    let rt = Arc::clone(&h.rt);
    let tick = tokio::spawn(async move { runner::run_goal_tick(&rt).await });
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified()).await.unwrap();
    h.store().update_silent(ANIMA, &id, |g| g.status = GoalStatus::Review).unwrap();
    h.store().action(ANIMA, &id, "send_back", Some("add units"), "owner").unwrap();
    release.notify_one();
    tick.await.unwrap();
    assert_eq!(h.event_count(&id, "turn_started"), 1, "no report-only turn");
    let _ = h.store().update_silent(ANIMA, &id, |g| g.status = GoalStatus::Active);
    h.advance_secs(10);
    h.tick().await;
    assert!(!h.user_prompts().last().unwrap().contains("報告することだけ"));
}

#[tokio::test]
async fn an_awaited_sender_reaches_the_goal_without_naming_it() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Waiting for alice");
    h.script(vec![Step::Report(json!({"outcome": "wait", "summary": "asked",
        "waits": [{"what": "answer", "wake": {"type": "message", "from": ["alice"]}}]}))]);
    h.tick().await;
    let shared = crate::rt::paths::shared_dir_in(&h.fx.data);
    let messenger =
        crate::rt::messenger::Messenger::with_clock_arc(shared, ANIMA, Arc::clone(&h.clock)).unwrap();
    for (sender, text) in [("alice", "the answer"), ("bob", "unrelated")] {
        let opts = crate::rt::messenger::SendOptions {
            thread_id: "inbox".to_string(),
            delivery_id: format!("from_{sender}"),
            from_person: Some(sender.to_string()),
            source: "human".to_string(),
            ..Default::default()
        };
        messenger.send_with(ANIMA, text, opts).unwrap();
    }
    let lane = crate::rt::runtime::lanes::InboxLane::new(
        h.rt.ctx.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    );
    let result = lane.process_inbox_messages(false).await.unwrap();
    assert_eq!(result.messages.len(), 2, "the inbox keeps both");
    let queued = h.messages(&id);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].content, "the answer");
    h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "got it", "evidence": ["a"]}))]);
    h.tick().await;
    assert!(h.user_prompts().last().unwrap().contains("the answer"));
}

#[tokio::test]
async fn long_messages_arrive_whole_over_several_turns() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Long letters");
    let store = h.store();
    for n in 0..3 {
        let text = format!("begin{n} {} end{n}", "x".repeat(6_000));
        store.enqueue_message(ANIMA, &id, &format!("long_{n}"), &text, "alice").unwrap();
    }
    for n in 0..3 {
        let brief =
            crate::rt::goals::prompt::load_goal_brief(&store, ANIMA, &id, "message", false).unwrap();
        assert_eq!(brief.message_ids.len(), 1);
        assert!(brief.text.contains(&format!("begin{n} ")) && brief.text.contains(&format!(" end{n}")));
        store.mark_delivered(ANIMA, &id, &brief.message_ids).unwrap();
    }
}

#[tokio::test]
async fn a_paused_goal_keeps_its_messages_and_a_closed_one_takes_none() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Paused talk");
    let store = h.store();
    store.enqueue_message(ANIMA, &id, "kept", "for later", "alice").unwrap();
    store.action(ANIMA, &id, "pause", None, "owner").unwrap();
    let brief =
        crate::rt::goals::prompt::load_goal_brief(&store, ANIMA, &id, "human_input", true).unwrap();
    assert!(brief.message_ids.is_empty());
    store.action(ANIMA, &id, "close", None, "owner").unwrap();
    assert!(store.enqueue_message(ANIMA, &id, "late", "too late", "alice").is_err());
    assert_eq!(store.unread_count(ANIMA, &id).unwrap(), 1);
}

#[tokio::test]
async fn a_report_without_an_outcome_does_not_loop() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Vague");
    h.script((0..8).map(|_| Step::Report(json!({"summary": "still at it"}))).collect());
    for _ in 0..6 {
        h.tick().await;
        h.advance_secs(10);
    }
    assert_eq!(h.event_count(&id, "turn_started"), 2, "asked once more, then waits");
    assert_eq!(h.store().get(ANIMA, &id).unwrap().status, GoalStatus::Waiting);
}

#[tokio::test]
async fn old_delivered_messages_are_dropped_and_unread_ones_kept() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Many letters");
    let store = h.store();
    let ids: Vec<String> = (0..205).map(|n| format!("m{n:04}")).collect();
    for message in &ids {
        store.enqueue_message(ANIMA, &id, message, "text", "alice").unwrap();
    }
    store.mark_delivered(ANIMA, &id, &ids[..203]).unwrap();
    assert_eq!(store.messages(ANIMA, &id).unwrap().len(), 202);
    assert_eq!(store.unread_count(ANIMA, &id).unwrap(), 2);
}

#[tokio::test]
async fn a_human_takes_over_a_turn_that_lost_the_thread() {
    let h = GoalHarness::new().await;
    let id = h.create_goal("Race");
    // The runner has recorded its turn, but the human's message got the thread first.
    h.store().begin_turn(ANIMA, &id, "active", false).unwrap();
    h.script(vec![Step::Report(json!({"outcome": "continue", "summary": "renamed",
        "new_title": "Renamed in the race", "evidence": ["e"]}))]);
    h.human_chat(&id, "please rename").await;
    let goal = h.goal(&id);
    assert_eq!(goal.title, "Renamed in the race");
    assert!(goal.turn.is_none(), "the human's run finishes the turn");
    assert_eq!(goal.failures, 0);
    assert_eq!(h.event_count(&id, "turn_failed"), 0);
}
