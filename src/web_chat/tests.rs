use super::*;
use crate::App;
use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request},
};
use futures_util::StreamExt as _;
use rusqlite::Connection;
use std::{
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tempfile::TempDir;
use tower::ServiceExt;

const HOST: &str = "127.0.0.1:18500";
const CLIENT_PORT: u16 = 50001;

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

fn fixed_local() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-12-20T12:00:00+09:00").unwrap()
}

fn fixed_epoch() -> f64 {
    1_797_735_600.0
}

fn fixed_utc() -> chrono::DateTime<chrono::Utc> {
    fixed_local().with_timezone(&chrono::Utc)
}

/// The runtime's internal API state for tests: explicit env (empty), the server's root role,
/// and `notify-web` broadcasting on the app's event hub, as `run_runtime_server_with` wires it.
fn test_internal_state(a: &Arc<App>) -> crate::rt::internal_api::InternalApiState {
    let notify_events = a.events.clone();
    let clock = a.now;
    let offset = chrono::FixedOffset::east_opt(9 * 3600).expect("valid JST offset");
    crate::rt::internal_api::InternalApiState {
        data_dir: a.root.clone(),
        auth: (*a.internal_auth).clone(),
        auth_mode: "enforce".to_string(),
        wake: Arc::new(|_, _| {}),
        reload: Arc::new(|_| {}),
        notify: Arc::new(move |value| notify_events.emit_notification(value)),
        call_human_keys: Arc::new(Mutex::new(crate::rt::internal_api::CallHumanKeys::new())),
        clock: Arc::new(move || clock().with_timezone(&offset)),
        new_post_id: Arc::new(crate::rt::comms::channels::generate_post_id),
        env: Default::default(),
        process_role: crate::rt::runtime::lanes::PROCESS_ROLE_ROOT.to_string(),
        events: Some(a.events.clone()),
    }
}

pub(super) struct Fixture {
    pub tmp: TempDir,
    pub base: PathBuf,
    pub data: PathBuf,
    pub app: Arc<App>,
    pub browser: Router,
}

impl Fixture {
    pub(super) fn new(backend: Option<ChatBackend>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let data_dir = base.join("data");
        let seed =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_chat/seed/data");
        copy_tree(&seed, &data_dir);
        // Fixture empty dirs are recreated here (git does not carry empty dirs).
        fs::create_dir_all(data_dir.join("shared")).unwrap();
        for anima in ["alice", "bob"] {
            fs::create_dir_all(data_dir.join("animas").join(anima).join("attachments")).unwrap();
        }
        let state = base.join("state");
        fs::create_dir_all(&state).unwrap();
        let data_dir = data_dir.canonicalize().unwrap();
        let state = state.canonicalize().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let new_id =
            Arc::new(move || format!("stream{:018}", counter.fetch_add(1, Ordering::SeqCst) + 1));
        let chat = ChatState::with_hooks(
            backend,
            Arc::new(fixed_epoch),
            new_id,
            Arc::new(fixed_local),
        );
        let app = Arc::new(App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                &(data_dir.clone()),
            )),
            root: data_dir.clone(),
            state,
            people: crate::data::profiles(&data_dir).unwrap(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only: false,
            chat,
            events: Default::default(),
            // Deterministic model discovery: no host CLI or HTTP probes, so the
            // catalog uses the same static fallback as the v1 golden generator.
            cli: Some(Arc::new(crate::rt::cli_env::FakeCli::new("web-chat-test"))),
            now: fixed_utc,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            c1b: Default::default(),
            media_proxy: Default::default(),
            voice: Default::default(),
            system: Default::default(),
        });
        let (browser, _private) = crate::web::routers(app.clone(), 18500, Router::new());
        // Runtime mode merges its internal API router after the guard (`run_runtime_server_with`);
        // do the same with a test state that emits on this app's event hub.
        let browser = browser.merge(crate::rt::internal_api::router(test_internal_state(&app)));
        Self {
            tmp,
            base,
            data: data_dir,
            app,
            browser,
        }
    }

    pub(super) fn clear_attachments(&self) {
        let animas = self.data.join("animas");
        for entry in fs::read_dir(animas).unwrap() {
            let entry = entry.unwrap();
            let dir = entry.path().join("attachments");
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for item in entries {
                let item = item.unwrap();
                if item.file_type().unwrap().is_file() {
                    fs::remove_file(item.path()).unwrap();
                }
            }
        }
    }

    pub(super) fn collect_saved_files(&self) -> Vec<Value> {
        let mut found = Vec::new();
        let animas = self.data.join("animas");
        for entry in fs::read_dir(animas).unwrap() {
            let entry = entry.unwrap();
            let anima_name = entry.file_name().into_string().unwrap();
            let dir = entry.path().join("attachments");
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for item in entries {
                let item = item.unwrap();
                if !item.file_type().unwrap().is_file() {
                    continue;
                }
                let path = format!(
                    "animas/{anima_name}/attachments/{}",
                    item.file_name().into_string().unwrap()
                );
                let text = fs::read_to_string(item.path()).unwrap_or_else(|_| {
                    String::from_utf8_lossy(&fs::read(item.path()).unwrap()).into_owned()
                });
                found.push(json!({"path": path, "text": text}));
            }
        }
        found.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        found
    }

    pub(super) async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(String, String)],
    ) -> Response {
        let method = Method::from_bytes(method.as_bytes()).unwrap();
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(header::HOST, HOST);
        if !matches!(method, Method::GET | Method::HEAD) {
            builder = builder.header(header::ORIGIN, format!("http://{HOST}"));
        }
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        for (key, value) in headers {
            builder = builder.header(key.as_str(), value.as_str());
        }
        let mut req = builder.body(Body::from(body.unwrap_or_default())).unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            CLIENT_PORT,
        )));
        self.browser.clone().oneshot(req).await.unwrap()
    }

    pub(super) async fn response_text(resp: Response) -> (StatusCode, String, String) {
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            content_type,
            String::from_utf8(bytes.to_vec()).unwrap(),
        )
    }
}

fn expand_repeat(value: &Value) -> Value {
    if let Value::Object(map) = value {
        if map.len() == 1
            && map.contains_key("__repeat__")
            && let Some(pair) = map["__repeat__"].as_array()
            && pair.len() == 2
            && let (Some(text), Some(count)) = (pair[0].as_str(), pair[1].as_u64())
        {
            return Value::String(text.repeat(count as usize));
        }
        let mut out = Map::new();
        for (k, v) in map {
            out.insert(k.clone(), expand_repeat(v));
        }
        return Value::Object(out);
    }
    if let Value::Array(items) = value {
        return Value::Array(items.iter().map(expand_repeat).collect());
    }
    value.clone()
}

fn normalize_str(value: &str, prefixes: &[(String, &str)]) -> String {
    let mut out = value.to_string();
    for (prefix, replacement) in prefixes {
        out = out.replace(prefix, replacement);
    }
    out
}

fn normalize_value(value: &Value, prefixes: &[(String, &str)]) -> Value {
    match value {
        Value::String(s) => Value::String(normalize_str(s, prefixes)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| normalize_value(v, prefixes)).collect())
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k.clone(), normalize_value(v, prefixes));
            }
            Value::Object(out)
        }
        v => v.clone(),
    }
}

fn path_prefixes(fixture: &Fixture) -> Vec<(String, &'static str)> {
    // Longest first: DATA lives under WORK.
    let mut prefixes = vec![
        (fixture.data.to_string_lossy().to_string(), "<DATA>"),
        (fixture.base.to_string_lossy().to_string(), "<WORK>"),
    ];
    prefixes.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
    prefixes
}

fn scripted_backend(script: Arc<Mutex<Vec<Value>>>, calls: Arc<Mutex<Vec<Value>>>) -> ChatBackend {
    Arc::new(move |name, method, params, tx| {
        calls.lock().unwrap().push(json!({
            "anima_name": name,
            "method": method,
            "params": params,
        }));
        let items = script.lock().unwrap().clone();
        Box::pin(async move {
            for item in items {
                let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "chunk" => {
                        if tx
                            .send(IpcItem::Chunk(item["value"].clone()))
                            .await
                            .is_err()
                        {
                            return Ok(());
                        }
                    }
                    "chunk_str" => {
                        let text = item["text"].as_str().unwrap_or("").to_string();
                        if tx.send(IpcItem::Chunk(Value::String(text))).await.is_err() {
                            return Ok(());
                        }
                    }
                    "done" | "result" => {
                        let result = item["result"].clone();
                        let _ = tx.send(IpcItem::Done(result)).await;
                        break;
                    }
                    "error" => {
                        let message = item["message"].as_str().unwrap_or("");
                        let _ = tx.send(IpcItem::Error(json!({"message": message}))).await;
                        break;
                    }
                    "raise_timeout" => {
                        return Err(anyhow::Error::new(ChatBackendError::Timeout));
                    }
                    "raise_runtime" => {
                        return Err(anyhow::Error::new(ChatBackendError::Runtime(
                            item["message"].as_str().unwrap_or("").to_string(),
                        )));
                    }
                    "raise_ipc" | "raise_value" => {
                        return Err(anyhow::Error::new(ChatBackendError::Ipc(
                            item["message"].as_str().unwrap_or("").to_string(),
                        )));
                    }
                    "raise_anima" => {
                        return Err(anyhow::Error::new(ChatBackendError::AnimaNotFound));
                    }
                    "raise_key" => {
                        return Err(anyhow::Error::new(ChatBackendError::AnimaNotFound));
                    }
                    "raise_generic" => {
                        return Err(anyhow::Error::new(ChatBackendError::Other(
                            item["message"].as_str().unwrap_or("").to_string(),
                        )));
                    }
                    other => {
                        return Err(anyhow::Error::new(ChatBackendError::Other(format!(
                            "unknown script kind: {other}"
                        ))));
                    }
                }
            }
            Ok(())
        })
    })
}

#[tokio::test]
async fn golden_web_chat_replay() {
    let golden_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_chat/golden.json");
    let golden: Value = serde_json::from_str(&fs::read_to_string(golden_path).unwrap()).unwrap();
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let prefixes = path_prefixes(&fixture);
    let cases = golden["cases"].as_array().unwrap();
    for case in cases {
        let id = case["id"].as_str().unwrap();
        fixture.clear_attachments();
        calls.lock().unwrap().clear();
        *script.lock().unwrap() = case["script"].as_array().cloned().unwrap_or_default();
        let method = case["method"].as_str().unwrap();
        let path = case["path"].as_str().unwrap();
        let body_value = expand_repeat(&case["body"]);
        let body = if case["body"].is_null() {
            None
        } else {
            Some(serde_json::to_vec(&body_value).unwrap())
        };
        let mut headers = Vec::new();
        if let Some(map) = case["headers"].as_object() {
            for (k, v) in map {
                headers.push((k.clone(), v.as_str().unwrap().to_string()));
            }
        }
        let resp = fixture.request(method, path, body, &headers).await;
        let (status, content_type, actual_body) = Fixture::response_text(resp).await;
        assert_eq!(
            status.as_u16() as u64,
            case["status"].as_u64().unwrap(),
            "status mismatch for {id}"
        );
        assert_eq!(
            content_type,
            case["content_type"].as_str().unwrap(),
            "content_type mismatch for {id}"
        );
        let normalized_body = normalize_str(&actual_body, &prefixes);
        assert_eq!(
            normalized_body,
            case["body_text"].as_str().unwrap(),
            "body mismatch for {id}\nactual: {normalized_body}\nexpected: {}",
            case["body_text"].as_str().unwrap()
        );
        if let Some(raw) = case.get("raw_sse").and_then(Value::as_str) {
            assert_eq!(normalized_body, raw, "raw SSE mismatch for {id}");
        }
        let actual_calls = normalize_value(&Value::Array(calls.lock().unwrap().clone()), &prefixes);
        let expected_calls = case["ipc_calls"].clone();
        assert_eq!(
            serde_json::to_string(&actual_calls).unwrap(),
            serde_json::to_string(&expected_calls).unwrap(),
            "ipc_calls mismatch for {id}"
        );
        let actual_files = case_files(&fixture, &prefixes);
        let expected_files = case["saved_files"].clone();
        assert_eq!(
            serde_json::to_string(&actual_files).unwrap(),
            serde_json::to_string(&expected_files).unwrap(),
            "saved_files mismatch for {id}"
        );
    }
}

#[tokio::test]
async fn golden_web_chat_blocking_matches_v1() {
    let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/web_chat/web_chat_blocking/expected.json");
    let golden: Value = serde_json::from_str(&fs::read_to_string(golden_path).unwrap()).unwrap();
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let prefixes = path_prefixes(&fixture);
    let events = fixture.app.events.clone();
    let (_, mut frames_rx) = events.connect();

    for case in golden["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        fixture.clear_attachments();
        calls.lock().unwrap().clear();
        *script.lock().unwrap() = case["script"].as_array().cloned().unwrap_or_default();
        while frames_rx.try_recv().is_ok() {}

        let method = case["method"].as_str().unwrap();
        let path = case["path"].as_str().unwrap();
        let body = if case["body"].is_null() {
            None
        } else {
            Some(serde_json::to_vec(&case["body"]).unwrap())
        };
        let resp = fixture.request(method, path, body, &[]).await;
        let (status, content_type, actual_body) = Fixture::response_text(resp).await;
        assert_eq!(
            status.as_u16() as u64,
            case["status"].as_u64().unwrap(),
            "status mismatch for {id}"
        );
        assert_eq!(
            content_type,
            case["content_type"].as_str().unwrap(),
            "content_type mismatch for {id}"
        );
        let normalized_body = normalize_str(&actual_body, &prefixes);
        assert_eq!(
            normalized_body,
            case["body_text"].as_str().unwrap(),
            "body mismatch for {id}\nactual: {normalized_body}\nexpected: {}",
            case["body_text"].as_str().unwrap()
        );
        let actual_calls = normalize_value(&Value::Array(calls.lock().unwrap().clone()), &prefixes);
        assert_eq!(
            serde_json::to_string(&actual_calls).unwrap(),
            serde_json::to_string(&case["supervisor_calls"]).unwrap(),
            "supervisor_calls mismatch for {id}"
        );
        let mut actual_frames = Vec::new();
        while let Ok(frame) = frames_rx.try_recv() {
            actual_frames.push(normalize_str(&frame, &prefixes));
        }
        let expected_frames: Vec<String> = case["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| frame.as_str().unwrap().to_string())
            .collect();
        assert_eq!(actual_frames, expected_frames, "frames mismatch for {id}");
    }
}

fn case_files(fixture: &Fixture, prefixes: &[(String, &str)]) -> Value {
    Value::Array(
        fixture
            .collect_saved_files()
            .into_iter()
            .map(|v| normalize_value(&v, prefixes))
            .collect(),
    )
}

mod backend_tests;

fn drain_event_frames(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Vec<Value> {
    let mut frames = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        frames.push(serde_json::from_str(&frame).unwrap());
    }
    frames
}

fn reset_script(script: &Arc<Mutex<Vec<Value>>>, items: Vec<Value>) {
    *script.lock().unwrap() = items;
}

#[tokio::test]
async fn blocking_chat_emits_events_records_timeline_and_returns_compat_fields() {
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let (_, mut event_rx) = fixture.app.events.connect();
    reset_script(
        &script,
        vec![
            json!({"kind": "chunk", "value": {"type": "text_delta", "text": "Hi"}}),
            json!({
                "kind": "done",
                "result": {
                    "response": "Hi<!-- emotion: {\"emotion\": \"smile\"} -->",
                    "notifications": [
                        {"title": "notice", "body": "done"}
                    ],
                    "images": [],
                    "cycle_result": {
                        "images": [{"url": "/img/a.png"}],
                        "artifacts": [{"url": "/img/b.png"}],
                        "files": [{"name": "report.txt", "path": "attachments/report.txt"}]
                    }
                }
            }),
        ],
    );
    let body = json!({
        "message": "  hello there  ",
        "intent": "test-intent",
        "thread_id": "t1",
    });
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat",
            Some(serde_json::to_vec(&body).unwrap()),
            &[("x-animaworks-client".into(), "tui".into())],
        )
        .await;
    let (status, content_type, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/json");
    assert_eq!(
        text,
        r#"{"response":"Hi","anima":"alice","images":[{"url":"/img/a.png"}],"files":[{"name":"report.txt","path":"attachments/report.txt"}]}"#
    );

    let frames = drain_event_frames(&mut event_rx);
    assert_eq!(
        frames,
        vec![
            json!({"type": "anima.status", "data": {"name": "alice", "status": "thinking"}}),
            json!({"type": "anima.proactive_message", "data": {"title": "notice", "body": "done"}}),
            json!({"type": "anima.notification", "data": {"title": "notice", "body": "done"}}),
            json!({"type": "anima.status", "data": {"name": "alice", "status": "idle"}}),
        ]
    );

    let calls = calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["anima_name"], "alice");
    assert_eq!(calls[0]["method"], "process_message");
    assert_eq!(
        serde_json::to_string(&calls[0]["params"]).unwrap(),
        r#"{"message":"  hello there  ","from_person":"owner","intent":"test-intent","images":[],"attachment_paths":[],"thread_id":"t1","model":null}"#
    );

    let timeline = fs::read_to_string(fixture.data.join("shared/timeline/2026-12.jsonl")).unwrap();
    let lines: Vec<Value> = timeline
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["from"], "owner");
    assert_eq!(lines[0]["to"], "alice");
    assert_eq!(lines[0]["kind"], "human");
    assert_eq!(lines[0]["text"], "hello there");
    assert_eq!(lines[0]["via"], "tui");
    assert_eq!(lines[0]["ts"], "2026-12-20T12:00:00+09:00");
    assert_eq!(lines[1]["from"], "alice");
    assert_eq!(lines[1]["to"], "owner");
    assert_eq!(lines[1]["kind"], "answered");
    assert_eq!(lines[1]["text"], "Hi");
    assert_eq!(lines[1]["about"], lines[0]["id"]);
    assert_eq!(lines[1]["source"], "anima");
}

#[tokio::test]
async fn blocking_chat_error_mapping_and_validation() {
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let cases: Vec<(Vec<Value>, &str, StatusCode, &str)> = vec![
        (
            vec![json!({"kind": "raise_timeout"})],
            r#"{"message":"hi"}"#,
            StatusCode::GATEWAY_TIMEOUT,
            r#"{"error":"Request timed out"}"#,
        ),
        (
            vec![json!({"kind": "raise_ipc", "message": "ipc boom"})],
            r#"{"message":"hi"}"#,
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"detail":"ipc boom"}"#,
        ),
        (
            vec![json!({"kind": "raise_runtime", "message": "runtime boom"})],
            r#"{"message":"hi"}"#,
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"Internal server error: runtime boom"}"#,
        ),
        (
            vec![json!({"kind": "raise_anima"})],
            r#"{"message":"hi"}"#,
            StatusCode::NOT_FOUND,
            r#"{"detail":"Anima not found: alice"}"#,
        ),
        (
            vec![json!({"kind": "error", "message": "bad cycle"})],
            r#"{"message":"hi"}"#,
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"detail":"Request failed: bad cycle"}"#,
        ),
        (
            vec![json!({"kind": "done", "result": {}})],
            r#"{"message":"hi","model":"openai/unknown-model"}"#,
            StatusCode::UNPROCESSABLE_ENTITY,
            r#"{"detail":"unknown model override 'openai/unknown-model'"}"#,
        ),
        (
            vec![json!({"kind": "done", "result": {}})],
            r#"{"message":"hi","images":[{"data":"aGk=","media_type":"image/bmp"}]}"#,
            StatusCode::PAYLOAD_TOO_LARGE,
            r#"{"detail":"未対応の画像形式です: image/bmp"}"#,
        ),
        (
            vec![json!({"kind": "done", "result": {}})],
            r#"{"message":"hi","files":[{"name":"bad.bin","data":"***","media_type":"application/octet-stream"}]}"#,
            StatusCode::BAD_REQUEST,
            r#"{"error":"ファイル「bad.bin」のデータを読み取れませんでした"}"#,
        ),
    ];
    for (items, body, expected_status, expected_text) in cases {
        reset_script(&script, items);
        calls.lock().unwrap().clear();
        let resp = fixture
            .request(
                "POST",
                "/api/animas/alice/chat",
                Some(body.as_bytes().to_vec()),
                &[],
            )
            .await;
        let (status, _, text) = Fixture::response_text(resp).await;
        assert_eq!(status, expected_status, "body {body}");
        assert_eq!(text, expected_text, "body {body}");
    }
    // Too-large messages are checked before model/image/file validation.
    reset_script(&script, vec![json!({"kind": "done", "result": {}})]);
    let huge = json!({"message": "a".repeat(10 * 1024 * 1024 + 1)});
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat",
            Some(serde_json::to_vec(&huge).unwrap()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        text,
        r#"{"detail":"メッセージが大きすぎます（10MB / 上限10MB）"}"#
    );

    // Unknown anima returns 404 before any backend call.
    calls.lock().unwrap().clear();
    let resp = fixture
        .request(
            "POST",
            "/api/animas/nobody/chat",
            Some(br#"{"message":"hi"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, r#"{"detail":"Anima not found: nobody"}"#);

    // No wired backend: the enabled anima looks like a stopped process.
    let no_backend = Fixture::new(None);
    let (_, mut event_rx) = no_backend.app.events.connect();
    let resp = no_backend
        .request(
            "POST",
            "/api/animas/alice/chat",
            Some(br#"{"message":"hi"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, r#"{"detail":"Anima not found: alice"}"#);
    assert_eq!(
        drain_event_frames(&mut event_rx),
        vec![json!({"type": "anima.status", "data": {"name": "alice", "status": "thinking"}})]
    );
}

#[tokio::test]
async fn chat_routes_answer_bootstrap_busy_when_bootstrapping() {
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    fixture
        .app
        .chat
        .install_is_bootstrapping(Arc::new(|name| name == "alice"));

    // Blocking chat: v1 `server/routes/chat.py` 120-124 -> 503 JSON error, no backend call.
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat",
            Some(br#"{"message":"hi","thread_id":"boot"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, content_type, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(content_type, "application/json");
    assert_eq!(
        text,
        r#"{"error":"現在キャラクターを作成中です。完了までお待ちください。"}"#
    );

    // Greet: v1 `server/routes/chat.py` 249-253 -> the same 503 JSON error.
    let resp = fixture
        .request("POST", "/api/animas/alice/greet", None, &[])
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        text,
        r#"{"error":"現在キャラクターを作成中です。完了までお待ちください。"}"#
    );

    // Stream: v1 `server/routes/chat.py` 352-360 -> one `bootstrap` SSE event, no stream.
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            Some(br#"{"message":"hi","thread_id":"boot-stream"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, content_type, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "text/event-stream; charset=utf-8");
    assert_eq!(
        text,
        "event: bootstrap\ndata: {\"status\": \"busy\", \"message\": \"現在キャラクターを作成中です。完了までお待ちください。\"}\n\n"
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "no backend call while bootstrapping"
    );

    // The hook is per anima: bob is not bootstrapping and still reaches the backend.
    reset_script(
        &script,
        vec![json!({"kind": "done", "result": {"response": "Hello"}})],
    );
    let resp = fixture
        .request("POST", "/api/animas/bob/greet", None, &[])
        .await;
    let (status, _, _) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn greet_defaults_mode_and_maps_errors() {
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));

    reset_script(
        &script,
        vec![json!({"kind": "done", "result": {"response": "Welcome", "emotion": "happy"}})],
    );
    let resp = fixture
        .request("POST", "/api/animas/alice/greet", None, &[])
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text,
        r#"{"response":"Welcome","emotion":"happy","cached":false,"anima":"alice"}"#
    );
    let calls_now = calls.lock().unwrap().clone();
    assert_eq!(calls_now.len(), 1);
    assert_eq!(calls_now[0]["method"], "greet");
    assert_eq!(
        serde_json::to_string(&calls_now[0]["params"]).unwrap(),
        r#"{"mode":"visit","user_name":"Owner User","user_id":"owner"}"#
    );

    calls.lock().unwrap().clear();
    reset_script(&script, vec![json!({"kind": "done", "result": {}})]);
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/greet",
            Some(b"null".to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text,
        r#"{"response":"","emotion":"neutral","cached":false,"anima":"alice"}"#
    );
    assert_eq!(
        calls.lock().unwrap()[0]["params"]["mode"],
        "visit",
        "explicit null body defaults to visit"
    );

    reset_script(
        &script,
        vec![json!({"kind": "done", "result": {"response": "Hello", "emotion": "neutral"}})],
    );
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/greet",
            Some(br#"{"mode":"first_meeting"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text,
        r#"{"response":"Hello","emotion":"neutral","cached":false,"anima":"alice"}"#
    );
    assert_eq!(
        calls.lock().unwrap().last().unwrap()["params"]["mode"],
        "first_meeting"
    );

    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/greet",
            Some(br#"{"mode":"other"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.contains(r#""type":"literal_error""#), "{text}");
    assert!(text.contains(r#""loc":["body","mode"]"#), "{text}");

    for (items, expected_status, expected_text) in [
        (
            vec![json!({"kind": "raise_timeout"})],
            StatusCode::GATEWAY_TIMEOUT,
            r#"{"error":"Request timed out"}"#,
        ),
        (
            vec![json!({"kind": "raise_ipc", "message": "ipc boom"})],
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"detail":"ipc boom"}"#,
        ),
        (
            vec![json!({"kind": "raise_runtime", "message": "runtime boom"})],
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"Internal server error: runtime boom"}"#,
        ),
        (
            vec![json!({"kind": "raise_anima"})],
            StatusCode::NOT_FOUND,
            r#"{"detail":"Anima not found: alice"}"#,
        ),
    ] {
        reset_script(&script, items);
        let resp = fixture
            .request("POST", "/api/animas/alice/greet", None, &[])
            .await;
        let (status, _, text) = Fixture::response_text(resp).await;
        assert_eq!(status, expected_status);
        assert_eq!(text, expected_text);
    }
    let resp = fixture
        .request("POST", "/api/animas/nobody/greet", None, &[])
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, r#"{"detail":"Anima not found: nobody"}"#);
}

#[tokio::test]
async fn compact_uses_thread_defaults_conflict_and_error_mapping() {
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));

    reset_script(
        &script,
        vec![json!({"kind": "done", "result": {"compacted": true, "before": 10, "after": 2}})],
    );
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/compact",
            Some(br#"{}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, r#"{"compacted":true,"before":10,"after":2}"#);
    let calls_now = calls.lock().unwrap().clone();
    assert_eq!(calls_now[0]["method"], "compact_session");
    assert_eq!(
        serde_json::to_string(&calls_now[0]["params"]).unwrap(),
        r#"{"thread_id":"default"}"#
    );

    calls.lock().unwrap().clear();
    reset_script(
        &script,
        vec![json!({"kind": "done", "result": {"compacted": true}})],
    );
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/compact",
            Some(br#"{"thread_id":"t2"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, _) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(calls.lock().unwrap()[0]["params"]["thread_id"], "t2");

    let _stream = fixture
        .app
        .chat
        .registry
        .register("alice", "owner", "default");
    calls.lock().unwrap().clear();
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/compact",
            Some(br#"{}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(text, r#"{"detail":"chat in progress"}"#);
    assert!(calls.lock().unwrap().is_empty());

    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/compact",
            Some(br#"{"thread_id":"other"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, r#"{"compacted":true}"#);

    for (items, expected_status, expected_text) in [
        (
            vec![json!({"kind": "raise_timeout"})],
            StatusCode::GATEWAY_TIMEOUT,
            r#"{"detail":"Request timed out"}"#,
        ),
        (
            vec![json!({"kind": "raise_ipc", "message": "ipc boom"})],
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"detail":"ipc boom"}"#,
        ),
        (
            vec![json!({"kind": "raise_runtime", "message": "runtime boom"})],
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"detail":"runtime boom"}"#,
        ),
    ] {
        reset_script(&script, items);
        let resp = fixture
            .request(
                "POST",
                "/api/animas/alice/chat/compact",
                Some(br#"{"thread_id":"error"}"#.to_vec()),
                &[],
            )
            .await;
        let (status, _, text) = Fixture::response_text(resp).await;
        assert_eq!(status, expected_status);
        assert_eq!(text, expected_text);
    }

    let resp = fixture
        .request("POST", "/api/animas/alice/chat/compact", None, &[])
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.contains(r#""loc":["body"]"#), "{text}");

    let resp = fixture
        .request(
            "POST",
            "/api/animas/nobody/chat/compact",
            Some(br#"{}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, r#"{"detail":"Anima not found: nobody"}"#);
}

#[tokio::test]
async fn streaming_chat_emits_ws_activity_bootstrap_and_notifications() {
    let script = Arc::new(Mutex::new(vec![
        json!({"kind": "chunk", "value": {"type": "bootstrap_start"}}),
        json!({"kind": "chunk", "value": {"type": "bootstrap_complete"}}),
        json!({"kind": "chunk", "value": {"type": "notification_sent", "data": {"title": "n", "body": "b"}}}),
        json!({"kind": "chunk", "value": {"type": "tool_start", "tool_name": "Bash", "tool_id": "t1"}}),
        json!({"kind": "chunk", "value": {"type": "tool_detail", "tool_name": "Bash", "tool_id": "t1", "detail": "ls -la"}}),
        json!({"kind": "chunk", "value": {"type": "tool_end", "tool_name": "Bash", "tool_id": "t1", "record": {"is_error": true}}}),
        json!({"kind": "chunk", "value": {"type": "cycle_done", "cycle_result": {"summary": "Done"}}}),
    ]));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let (_, mut event_rx) = fixture.app.events.connect();
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            Some(br#"{"message":"hi","thread_id":"t1"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, body) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("event: done"));

    let frames = drain_event_frames(&mut event_rx);
    assert_eq!(
        frames,
        vec![
            json!({"type": "anima.status", "data": {"name": "alice", "status": "thinking", "thread_id": "t1"}}),
            json!({"type": "anima.bootstrap", "data": {"name": "alice", "status": "started"}}),
            json!({"type": "anima.bootstrap", "data": {"name": "alice", "status": "completed"}}),
            json!({"type": "anima.proactive_message", "data": {"title": "n", "body": "b"}}),
            json!({"type": "anima.notification", "data": {"title": "n", "body": "b"}}),
            json!({"type": "anima.tool_activity", "data": {"name": "alice", "event": "tool_start", "tool_name": "Bash", "tool_id": "t1", "thread_id": "t1"}}),
            json!({"type": "anima.tool_activity", "data": {"name": "alice", "event": "tool_detail", "tool_name": "Bash", "tool_id": "t1", "thread_id": "t1", "detail": "ls -la"}}),
            json!({"type": "anima.tool_activity", "data": {"name": "alice", "event": "tool_end", "tool_name": "Bash", "tool_id": "t1", "thread_id": "t1", "is_error": true}}),
            json!({"type": "anima.status", "data": {"name": "alice", "status": "idle", "thread_id": "t1"}}),
        ]
    );
}

#[tokio::test]
async fn internal_notify_web_and_board_routes_emit_ws_frames() {
    let fixture = Fixture::new(None);
    let token = fixture.app.internal_auth.token_for_anima("alice");
    let (_, mut event_rx) = fixture.app.events.connect();
    let resp = fixture
        .request(
            "POST",
            "/api/internal/notify-web",
            Some(
                serde_json::to_vec(&json!({
                    "anima": "alice",
                    "subject": "s",
                    "body": "b",
                    "timestamp": "2026-12-20T12:00:00+09:00"
                }))
                .unwrap(),
            ),
            &[("X-AnimaWorks-Internal-Auth".into(), token.clone())],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, r#"{"ok":true}"#);
    let frames = drain_event_frames(&mut event_rx);
    assert_eq!(
        frames,
        vec![
            json!({"type": "anima.proactive_message", "data": {"anima": "alice", "subject": "s", "body": "b", "priority": "normal", "timestamp": "2026-12-20T12:00:00+09:00"}}),
            json!({"type": "anima.notification", "data": {"anima": "alice", "subject": "s", "body": "b", "priority": "normal", "timestamp": "2026-12-20T12:00:00+09:00"}}),
        ]
    );
    // Invalid internal header fails authentication when the default mode is enforce.
    let resp = fixture
        .request(
            "POST",
            "/api/internal/notify-web",
            Some(br#"{"anima":"alice","subject":"s","body":"b"}"#.to_vec()),
            &[("X-AnimaWorks-Internal-Auth".into(), "bogus".into())],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(text, r#"{"detail":"内部 API の認証に失敗しました"}"#);

    // Board routes: create an existing channel with a stored post.
    let channels_dir = fixture.data.join("shared/channels");
    fs::create_dir_all(&channels_dir).unwrap();
    let existing_post = r#"{"ts":"2026-12-20T03:00:00+00:00","from":"alice","text":"old","source":"anima","id":"0123456789abcdef","kind":"anima"}"#;
    fs::write(
        channels_dir.join("general.jsonl"),
        format!("{existing_post}\n"),
    )
    .unwrap();
    let resp = fixture
        .request(
            "POST",
            "/api/channels/general",
            Some(br#"{"text":"hello board"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    let created: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(created["status"], "ok");
    assert_eq!(created["channel"], "general");
    assert_eq!(created["post"]["committed"], true);
    assert_eq!(created["post"]["duplicate"], false);
    assert_eq!(created["post"]["error"], Value::Null);
    assert_eq!(created["post"]["notified"], json!([]));
    assert_eq!(created["post"]["not_notified"], json!({}));
    assert_eq!(created["post"]["hooks"]["ws_event"], "sent");
    let post_id = created["post"]["id"].as_str().unwrap().to_string();
    assert_eq!(post_id.len(), 16);
    let frame_text = event_rx.try_recv().expect("board.post frame");
    assert_eq!(
        frame_text,
        format!(
            r#"{{"type": "board.post", "data": {{"channel": "general", "from": "owner", "text": "hello board", "source": "human", "ts": "2026-12-20T12:00:00+09:00", "id": "{post_id}", "kind": "human"}}}}"#
        )
    );

    let resp = fixture
        .request(
            "POST",
            "/api/channels/general/read",
            Some(br#"{"upto_id":"0123456789abcdef"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text,
        r#"{"changed":true,"upto_id":"0123456789abcdef","upto_ts":"2026-12-20T03:00:00+00:00"}"#
    );
    let frame_text = event_rx.try_recv().expect("board.read frame");
    assert_eq!(
        frame_text,
        r#"{"type": "board.read", "data": {"channel": "general", "reader": "human:owner", "upto_id": "0123456789abcdef", "upto_ts": "2026-12-20T03:00:00+00:00", "picked_id": ""}}"#
    );

    let resp = fixture
        .request(
            "POST",
            "/api/channels/general/read",
            Some(br#"{"upto_id":"0123456789abcdef"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text,
        r#"{"changed":false,"upto_id":"0123456789abcdef","upto_ts":"2026-12-20T03:00:00+00:00"}"#
    );
    assert!(
        event_rx.try_recv().is_err(),
        "unchanged read emits no frame"
    );
}

fn parse_sse_events(body: &str) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for frame in body.split("\n\n") {
        let mut event = String::new();
        let mut data = None;
        for line in frame.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                event = value.trim().to_string();
            } else if let Some(value) = line.strip_prefix("data:") {
                data = Some(serde_json::from_str(value.trim()).unwrap());
            }
        }
        if let Some(data) = data {
            out.push((event, data));
        }
    }
    out
}

#[tokio::test]
async fn chat_steer_statuses_forward_params_and_save_nothing_until_accepted() {
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    fixture.clear_attachments();

    let bodies = [
        (
            json!({"thread_id": "default", "message": "steer", "intent": "follow-up", "images": [{"data": "aGk=", "media_type": "image/png"}], "files": [{"name": "bad.bin", "data": "***", "media_type": "application/octet-stream"}]}),
            json!({"status": "steered", "ts": "2026-12-20T12:00:00+09:00"}),
        ),
        (
            json!({"thread_id": "default", "message": "steer codex"}),
            json!({"status": "unsupported"}),
        ),
        (
            json!({"thread_id": "default", "message": "steer idle"}),
            json!({"status": "idle"}),
        ),
    ];
    for (body, result) in bodies {
        reset_script(
            &script,
            vec![json!({"kind": "done", "result": result.clone()})],
        );
        calls.lock().unwrap().clear();
        let resp = fixture
            .request(
                "POST",
                "/api/animas/alice/chat/steer",
                Some(serde_json::to_vec(&body).unwrap()),
                &[],
            )
            .await;
        let (status, content_type, text) = Fixture::response_text(resp).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, "application/json");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), result);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["anima_name"], "alice");
        assert_eq!(calls[0]["method"], "steer");
        let params = calls[0]["params"].as_object().unwrap();
        assert_eq!(params["message"], body["message"]);
        assert_eq!(params["thread_id"], body["thread_id"]);
        assert_eq!(params["intent"], body.get("intent").cloned().unwrap_or(json!("")));
        assert_eq!(params["from_person"], "owner");
        assert_eq!(
            params["images"],
            body.get("images").cloned().unwrap_or(json!([]))
        );
        assert!(!params.contains_key("files"), "{params:?}");
        assert_eq!(params.len(), 5, "{params:?}");
    }
    assert!(
        fixture.collect_saved_files().is_empty(),
        "steer route must not save images or files itself"
    );
}

#[tokio::test]
async fn chat_steer_validation_errors_match_chat_stream_and_skip_backend() {
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    reset_script(
        &script,
        vec![json!({"kind": "done", "result": {"status": "idle"}})],
    );

    let cases: Vec<(&str, Vec<u8>, StatusCode, Option<&str>)> = vec![
        (
            "/api/animas/nobody/chat/steer",
            br#"{"message":"hi"}"#.to_vec(),
            StatusCode::NOT_FOUND,
            Some(r#"{"detail":"Anima not found: nobody"}"#),
        ),
        (
            "/api/animas/alice/chat/steer",
            b"not json".to_vec(),
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
        ),
        (
            "/api/animas/alice/chat/steer",
            br#"{"thread_id":"default"}"#.to_vec(),
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
        ),
        (
            "/api/animas/alice/chat/steer",
            br#"{"message":"hi","model":"openai/unknown-model"}"#.to_vec(),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some(r#"{"detail":"unknown model override 'openai/unknown-model'"}"#),
        ),
        (
            "/api/animas/alice/chat/steer",
            br#"{"message":"hi","images":[{"data":"aGk=","media_type":"image/bmp"}]}"#.to_vec(),
            StatusCode::PAYLOAD_TOO_LARGE,
            Some(r#"{"detail":"未対応の画像形式です: image/bmp"}"#),
        ),
    ];
    for (path, body, expected_status, expected_text) in cases {
        calls.lock().unwrap().clear();
        let resp = fixture
            .request("POST", path, Some(body), &[])
            .await;
        let (status, _, text) = Fixture::response_text(resp).await;
        assert_eq!(status, expected_status, "path {path} text {text}");
        if let Some(expected) = expected_text {
            assert_eq!(text, expected, "path {path}");
        } else {
            assert!(text.contains(r#""detail":"#), "{text}");
        }
        assert!(
            calls.lock().unwrap().is_empty(),
            "validation error must not call backend: {path}"
        );
    }

    calls.lock().unwrap().clear();
    let huge = json!({"message": "a".repeat(10 * 1024 * 1024 + 1)});
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/steer",
            Some(serde_json::to_vec(&huge).unwrap()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        text,
        r#"{"detail":"メッセージが大きすぎます（10MB / 上限10MB）"}"#
    );
    assert!(calls.lock().unwrap().is_empty());

    let no_backend = Fixture::new(None);
    let resp = no_backend
        .request(
            "POST",
            "/api/animas/alice/chat/steer",
            Some(br#"{"message":"hi"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, r#"{"detail":"Anima not found: alice"}"#);
}

#[tokio::test]
async fn streaming_chat_passes_steer_events_and_marks_only_interrupted_done() {
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    reset_script(
        &script,
        vec![
            json!({"kind": "chunk", "value": {"type": "steered", "message": "steer", "ts": "2026-12-20T12:00:00+09:00"}}),
            json!({"kind": "chunk", "value": {"type": "steer_read", "ts": "2026-12-20T12:00:00+09:00"}}),
            json!({"kind": "chunk", "value": {"type": "steer_lost", "ts": "2026-12-20T12:00:00+09:00", "message": "steer"}}),
            json!({"kind": "chunk", "value": {"type": "text_delta", "text": "partial"}}),
            json!({"kind": "chunk", "value": {
                "type": "cycle_done",
                "cycle_result": {
                    "stop_kind": "interrupted",
                    "summary": "partial",
                    "request_id": "req-1",
                    "tool_call_records": [{"tool_name": "Bash"}]
                }
            }}),
        ],
    );
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            Some(br#"{"message":"hi","thread_id":"steer-sse"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, body) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    let events = parse_sse_events(&body);
    let find = |name: &str| {
        events
            .iter()
            .find(|(event, _)| event == name)
            .map(|(_, data)| data.clone())
            .unwrap_or_else(|| panic!("missing SSE event {name}: {events:?}"))
    };
    assert_eq!(
        find("steered"),
        json!({"message": "steer", "ts": "2026-12-20T12:00:00+09:00"})
    );
    assert_eq!(
        find("steer_read"),
        json!({"ts": "2026-12-20T12:00:00+09:00"})
    );
    assert_eq!(
        find("steer_lost"),
        json!({"ts": "2026-12-20T12:00:00+09:00", "message": "steer"})
    );
    assert_eq!(find("text_delta"), json!({"text": "partial"}));
    let done = find("done");
    assert_eq!(done["stop_kind"], "interrupted");
    assert_eq!(done["summary"], "partial");
    assert_eq!(done["interrupted"], true);
    assert!(done.get("tool_call_records").is_none());
    assert_eq!(done["thinking_summary"], Value::Null);

    reset_script(
        &script,
        vec![
            json!({"kind": "chunk", "value": {"type": "text_delta", "text": "finished"}}),
            json!({"kind": "chunk", "value": {
                "type": "cycle_done",
                "cycle_result": {"stop_kind": "normal", "summary": "finished"}
            }}),
        ],
    );
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            Some(br#"{"message":"hi","thread_id":"normal-sse"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, body) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    let events = parse_sse_events(&body);
    let done = events
        .iter()
        .find(|(event, _)| event == "done")
        .map(|(_, data)| data.clone())
        .expect("done event");
    assert_eq!(done["stop_kind"], "normal");
    assert_eq!(done["summary"], "finished");
    assert!(done.get("interrupted").is_none(), "{done}");
}

#[tokio::test]
async fn rewind_validates_input_and_maps_status_and_errors() {
    let script = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));

    reset_script(
        &script,
        vec![json!({"kind": "done", "result": {"status": "ok", "removed": 3}})],
    );
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/rewind",
            Some(
                br#"{"ts":"2026-12-20T09:00:00+09:00","text":"hello"}"#.to_vec(),
            ),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, r#"{"status":"ok","removed":3}"#);
    let calls_now = calls.lock().unwrap().clone();
    assert_eq!(calls_now.len(), 1);
    assert_eq!(calls_now[0]["method"], "rewind");
    assert_eq!(calls_now[0]["params"]["thread_id"], "default");
    assert_eq!(calls_now[0]["params"]["ts"], "2026-12-20T09:00:00+09:00");
    assert_eq!(calls_now[0]["params"]["text"], "hello");

    calls.lock().unwrap().clear();
    reset_script(
        &script,
        vec![json!({"kind": "done", "result": {"status": "ok", "removed": 1}})],
    );
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/rewind",
            Some(
                br#"{"thread_id":"t2","ts":"2026-12-20T09:00:00+09:00","text":"hi"}"#.to_vec(),
            ),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, r#"{"status":"ok","removed":1}"#);
    assert_eq!(calls.lock().unwrap()[0]["params"]["thread_id"], "t2");

    let stream = fixture
        .app
        .chat
        .registry
        .register("alice", "owner", "default");
    calls.lock().unwrap().clear();
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/rewind",
            Some(
                br#"{"ts":"2026-12-20T09:00:00+09:00","text":"hello"}"#.to_vec(),
            ),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(text, r#"{"code":"busy"}"#);
    assert!(calls.lock().unwrap().is_empty());

    reset_script(
        &script,
        vec![json!({"kind": "done", "result": {"status": "ok", "removed": 0}})],
    );
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/rewind",
            Some(
                br#"{"thread_id":"other","ts":"2026-12-20T09:00:00+09:00","text":"hi"}"#.to_vec(),
            ),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, r#"{"status":"ok","removed":0}"#);
    drop(stream);

    for (result, expected_status, expected_text) in [
        (
            json!({"code": "busy"}),
            StatusCode::CONFLICT,
            r#"{"code":"busy"}"#,
        ),
        (
            json!({"code": "too_old"}),
            StatusCode::CONFLICT,
            r#"{"code":"too_old"}"#,
        ),
        (
            json!({"code": "not_found"}),
            StatusCode::NOT_FOUND,
            r#"{"code":"not_found"}"#,
        ),
    ] {
        reset_script(&script, vec![json!({"kind": "done", "result": result})]);
        let resp = fixture
            .request(
                "POST",
                "/api/animas/alice/chat/rewind",
                Some(br#"{"thread_id":"map","ts":"2026-12-20T09:00:00+09:00","text":"hello"}"#.to_vec()),
                &[],
            )
            .await;
        let (status, _, text) = Fixture::response_text(resp).await;
        assert_eq!(status, expected_status);
        assert_eq!(text, expected_text);
    }

    for (items, expected_status, expected_text) in [
        (
            vec![json!({"kind": "raise_timeout"})],
            StatusCode::GATEWAY_TIMEOUT,
            r#"{"detail":"Request timed out"}"#,
        ),
        (
            vec![json!({"kind": "raise_ipc", "message": "ipc boom"})],
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"detail":"ipc boom"}"#,
        ),
        (
            vec![json!({"kind": "raise_runtime", "message": "runtime boom"})],
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"detail":"runtime boom"}"#,
        ),
    ] {
        reset_script(&script, items);
        let resp = fixture
            .request(
                "POST",
                "/api/animas/alice/chat/rewind",
                Some(br#"{"thread_id":"map","ts":"2026-12-20T09:00:00+09:00","text":"hello"}"#.to_vec()),
                &[],
            )
            .await;
        let (status, _, text) = Fixture::response_text(resp).await;
        assert_eq!(status, expected_status);
        assert_eq!(text, expected_text);
    }

    let resp = fixture
        .request(
            "POST",
            "/api/animas/nobody/chat/rewind",
            Some(br#"{"thread_id":"map","ts":"2026-12-20T09:00:00+09:00","text":"hello"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, r#"{"detail":"Anima not found: nobody"}"#);

    let resp = fixture
        .request("POST", "/api/animas/alice/chat/rewind", None, &[])
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.contains(r#""loc":["body"]"#), "{text}");

    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/rewind",
            Some(b"{bad json".to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.contains("json_invalid"), "{text}");

    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/rewind",
            Some(br#"{"text":"hello"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.contains(r#""loc":["body","ts"]"#), "{text}");

    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/rewind",
            Some(br#"{"ts":"2026-12-20T09:00:00+09:00"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.contains(r#""loc":["body","text"]"#), "{text}");

    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/rewind",
            Some(br#"{"ts":123,"text":"hello"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.contains("string_type"), "{text}");

    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/rewind",
            Some(br#"{"thread_id":7,"ts":"2026-12-20T09:00:00+09:00","text":"hello"}"#.to_vec()),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text.contains(r#""loc":["body","thread_id"]"#), "{text}");
}

#[test]
fn a_send_repeated_with_its_id_starts_once() {
    let sends = ReceivedSends::default();
    let key = |id: &str| Some(("bob".to_string(), "owner".to_string(), id.to_string()));
    let starts = std::cell::Cell::new(0);
    let send = |key| {
        sends.start(
            key,
            || {
                starts.set(starts.get() + 1);
                format!("stream-{}", starts.get())
            },
            |id| id.clone(),
        )
    };
    assert_eq!(send(key("a")), Ok("stream-1".to_string()));
    assert_eq!(send(key("a")), Err("stream-1".to_string()));
    assert_eq!(send(key("b")), Ok("stream-2".to_string()));
    // Without an ID every send is a new one.
    assert_eq!(send(None), Ok("stream-3".to_string()));
    assert_eq!(send(None), Ok("stream-4".to_string()));
}
