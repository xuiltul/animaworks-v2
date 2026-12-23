use super::*;
use axum::response::IntoResponse;
use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, header},
};
use base64::Engine as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use tower::ServiceExt;

const HOST: &str = "127.0.0.1:18500";

const PENDING: &[&str] = &[];

/// The v1 golden freezes `datetime.now` in `server.routes.channels` to this instant
/// (`scripts/golden/web_api.py`), so `/api/channels` activity_14d buckets compare exactly.
fn golden_recorded_now() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00+09:00")
        .expect("rfc3339")
        .with_timezone(&chrono::Utc)
}

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let file_type = entry.file_type().unwrap();
        if file_type.is_symlink() {
            let target = fs::read_link(&from).unwrap();
            std::os::unix::fs::symlink(target, &to).unwrap();
        } else if file_type.is_dir() {
            copy_tree(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

/// Restore the golden DATA tree from the seed and rebuild the task-board DB (write cases).
fn reset_golden_data(seed: &Path, data: &Path, data_prefix: &str) {
    if data.exists() {
        fs::remove_dir_all(data).unwrap();
    }
    copy_tree(seed, data);
    let permissions_path = data.join("animas/alice/permissions.json");
    if permissions_path.exists() {
        let permissions = fs::read_to_string(&permissions_path).unwrap();
        fs::write(
            &permissions_path,
            permissions.replace("__DATA_ROOT__", data_prefix),
        )
        .unwrap();
    }
    let taskboard = data.join("shared/taskboard.sqlite3");
    if taskboard.exists() {
        fs::remove_file(&taskboard).unwrap();
    }
    let conn = Connection::open(&taskboard).unwrap();
    conn.execute_batch(&fs::read_to_string(data.join("shared/taskboard.sql")).unwrap())
        .unwrap();
}

fn collect_snapshot_files(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let file_type = entry.file_type().unwrap();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_snapshot_files(root, &path, out);
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, fs::read(&path).unwrap());
        }
    }
}

fn snapshot_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    collect_snapshot_files(root, root, &mut out);
    out
}

fn mask_uuid(text: &str) -> String {
    let timeline = regex::Regex::new(r"tl_[0-9a-f]{16}").unwrap();
    let text = timeline.replace_all(text, "tl_<HEX>");
    let live_event = regex::Regex::new(r"ta_[0-9a-f]{8}\.json").unwrap();
    let text = live_event.replace_all(&text, "ta_<HEX>.json");
    let re = regex::Regex::new(r"[0-9a-f]+").unwrap();
    re.replace_all(&text, |caps: &regex::Captures| {
        let s = &caps[0];
        if s.len() == 32 {
            "<UUID>".to_string()
        } else {
            s.to_string()
        }
    })
    .into_owned()
}

fn normalize_file_text(path: &str, text: &str) -> String {
    let text = mask_uuid(text);
    let post_id = regex::Regex::new(r#""id"\s*:\s*"[0-9a-f]{16}""#).unwrap();
    let text = post_id
        .replace_all(&text, r#""id": "<POST_ID>""#)
        .into_owned();
    if path.ends_with("skill_ledger.jsonl") {
        let re = regex::Regex::new(r#""timestamp":"[^"]+""#).unwrap();
        return re
            .replace_all(&text, r#""timestamp":"<TIMESTAMP>""#)
            .into_owned();
    }
    text
}

fn changed_files(
    before: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
) -> Vec<Value> {
    let mut keys: BTreeSet<String> = BTreeSet::new();
    keys.extend(before.keys().cloned());
    keys.extend(after.keys().cloned());
    let mut entries = Vec::new();
    for rel in keys {
        if rel.ends_with(".lock") || rel.contains(".tmp.") {
            continue;
        }
        if before.get(&rel) == after.get(&rel) {
            continue;
        }
        if let Some(bytes) = after.get(&rel) {
            let text = String::from_utf8_lossy(bytes);
            let normalized = normalize_file_text(&rel, &text);
            entries.push(json!({"path": mask_uuid(&rel), "text": normalized}));
        } else {
            entries.push(json!({"path": mask_uuid(&rel), "deleted": true}));
        }
    }
    entries.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    entries
}

fn canonicalize_value(v: Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut entries: Vec<(String, Value)> = o
                .into_iter()
                .map(|(k, v)| (k, canonicalize_value(v)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut out = serde_json::Map::new();
            for (k, v) in entries {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.into_iter().map(canonicalize_value).collect()),
        v => v,
    }
}

fn norm_str(s: &str, data_prefix: &str) -> String {
    let replaced = s.replace(data_prefix, "<DATA>");
    let re = regex::Regex::new(r"\?v=\d+").unwrap();
    re.replace_all(&replaced, "?v=<MTIME>").into_owned()
}

/// Same as `mask_cancel_clock` in `scripts/golden/web_api.py`: the cancel note's UTC stamp and
/// the cancelled task's `updated_at` come from the real clock on both sides, and the graph's
/// mtime fallback `created_at` comes from the file mtime. Only well-formed values are masked,
/// and only in `REAL_CLOCK_CASES`.
const REAL_CLOCK_CASES: &[&str] = &["taskboard-after-cancel", "memory-graph-bob"];
const MASK_ITEM_ID_CASES: &[&str] = &["internal-timeline-add"];

// Must match CLAUDE_HELP in scripts/golden/web_api.py.
const FAKE_CLAUDE_HELP: &str = "Usage: claude [options]\n  --model <model>  Model for the current session. Provide an alias for the latest model (e.g. 'fable', 'opus', or 'sonnet') or a model's full name.\n  --verbose        Print verbose output\n";

fn mask_item_id(mut v: Value) -> Value {
    if let Some(item) = v.get_mut("item").and_then(Value::as_object_mut)
        && item.contains_key("id")
    {
        item.insert("id".into(), Value::String("<VOLATILE_ID>".into()));
    }
    v
}

fn mask_cancel_clock(mut v: Value) -> Value {
    fn iso(s: &str, offset: &str) -> bool {
        let Some(base) = s.strip_suffix(offset) else {
            return false;
        };
        let (secs, frac) = match base.split_once('.') {
            Some((secs, frac)) => (secs, Some(frac)),
            None => (base, None),
        };
        chrono::NaiveDateTime::parse_from_str(secs, "%Y-%m-%dT%H:%M:%S").is_ok()
            && secs.len() == 19
            && frac.is_none_or(|f| f.len() == 6 && f.bytes().all(|b| b.is_ascii_digit()))
    }
    if let Some(tasks) = v.get_mut("tasks").and_then(Value::as_array_mut) {
        for task in tasks {
            if task["anima_name"] != "alice" || task["task_id"] != "t1" {
                continue;
            }
            if task["updated_at"]
                .as_str()
                .is_some_and(|s| iso(s, "+09:00"))
            {
                task["updated_at"] = Value::String("<NOW_JST>".into());
            }
            if let Some(notes) = task
                .get_mut("meta")
                .and_then(|m| m.get_mut("notes"))
                .and_then(Value::as_array_mut)
            {
                for note in notes {
                    if note["ts"].as_str().is_some_and(|s| iso(s, "+00:00")) {
                        note["ts"] = Value::String("<NOW_UTC>".into());
                    }
                }
            }
        }
    }
    if let Some(nodes) = v.get_mut("nodes").and_then(Value::as_array_mut) {
        for node in nodes {
            if node.get("id").and_then(Value::as_str) == Some("procedures:crlf")
                && node.get("memory_type").and_then(Value::as_str) == Some("procedures")
                && node
                    .get("created_at")
                    .and_then(Value::as_str)
                    .is_some_and(|s| iso(s, "+09:00"))
            {
                node["created_at"] = Value::String("<MTIME_JST>".into());
            }
        }
    }
    v
}

fn normalize(v: Value, data_prefix: &str) -> Value {
    match v {
        Value::Object(o) => {
            let bootstrap = o.contains_key("retry_count") && o.contains_key("validation_errors");
            let mut out = serde_json::Map::new();
            for (k, v) in o {
                let nv = if k == "id"
                    && v.as_str().is_some_and(|s| {
                        s.len() == 16
                            && s.bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    }) {
                    Value::String("<POST_ID>".into())
                } else if matches!(
                    k.as_str(),
                    "generated_at" | "cached_at" | "snapshot_path" | "trace_id"
                ) || (bootstrap && k == "updated_at")
                {
                    Value::String("<VOLATILE>".into())
                } else {
                    normalize(v, data_prefix)
                };
                out.insert(k, nv);
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.into_iter().map(|v| normalize(v, data_prefix)).collect()),
        Value::String(s) => Value::String(norm_str(&s, data_prefix)),
        v => v,
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn request(
    method: &str,
    uri: &str,
    cookie: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Request<Body> {
    let method = Method::from_bytes(method.as_bytes()).unwrap();
    let mut b = Request::builder()
        .method(method.clone())
        .uri(uri)
        .header(header::HOST, HOST)
        .header(header::COOKIE, cookie);
    if !matches!(method, Method::GET | Method::HEAD) {
        b = b.header(header::ORIGIN, format!("http://{HOST}"));
    }
    if let Some(ct) = content_type {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    b.body(Body::from(body)).unwrap()
}

fn short(v: &Value) -> String {
    let s = serde_json::to_string(v).unwrap();
    if s.chars().count() > 600 {
        format!("{}...", s.chars().take(600).collect::<String>())
    } else {
        s
    }
}

#[tokio::test]
async fn golden_web_api() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    let seed = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web/seed/data");
    copy_tree(&seed, &data);
    let taskboard = data.join("shared/taskboard.sqlite3");
    if taskboard.exists() {
        fs::remove_file(&taskboard).unwrap();
    }
    let conn = Connection::open(&taskboard).unwrap();
    conn.execute_batch(&fs::read_to_string(data.join("shared/taskboard.sql")).unwrap())
        .unwrap();
    drop(conn);
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let data = data.canonicalize().unwrap();
    let state = state.canonicalize().unwrap();
    let root = data.clone();
    let data_prefix = data.to_string_lossy().to_string();
    let permissions_path = data.join("animas/alice/permissions.json");
    if permissions_path.exists() {
        let permissions = fs::read_to_string(&permissions_path).unwrap();
        fs::write(
            &permissions_path,
            permissions.replace("__DATA_ROOT__", &data_prefix),
        )
        .unwrap();
    }
    let fake_claude = data.join("fakebin/claude");
    let fake_codex = data.join("fakebin/codex");
    let fake_claude_str = fake_claude.to_string_lossy().into_owned();
    let fake_codex_str = fake_codex.to_string_lossy().into_owned();
    let mut fake_cli = crate::rt::cli_env::FakeCli::new("golden");
    fake_cli.home = Some(base.join("home"));
    fake_cli = fake_cli.executable("claude", fake_claude.clone());
    fake_cli = fake_cli.executable("codex", fake_codex.clone());
    fake_cli = fake_cli.output(&fake_claude_str, &["--version"], 0, "2.1.0 (Claude Code)\n");
    fake_cli = fake_cli.output("claude", &["--help"], 0, FAKE_CLAUDE_HELP);
    fake_cli = fake_cli.output(&fake_codex_str, &["--help"], 0, "codex help\n");
    fake_cli = fake_cli.output(
        &fake_codex_str,
        &["login", "status"],
        0,
        "Logged in as golden@example.test\n",
    );
    fake_cli = fake_cli.output(
        &fake_codex_str,
        &["debug", "models"],
        0,
        "{\"models\":[]}\n",
    );
    let fake_cli: Arc<dyn crate::rt::cli_env::CliEnv> = Arc::new(fake_cli);
    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
            &(root.clone()),
        )),
        root: root.clone(),
        state,
        people: data::profiles(&data).unwrap(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: false,
        chat: Default::default(),
        events: Default::default(),
        cli: Some(fake_cli),
        now: golden_recorded_now,
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        c1b: Default::default(),
        media_proxy: Default::default(),
        voice: Default::default(),
        system: Default::default(),
    });
    let (browser, private) = web::routers(app, 18500, Router::new());
    let internal_state = crate::rt::internal_api::InternalApiState {
        data_dir: root,
        auth: crate::rt::internal_auth::InternalAuth::from_secret([0; 32]),
        auth_mode: "enforce".to_string(),
        process_role: "root".to_string(),
        wake: Arc::new(|_, _| {}),
        reload: Arc::new(|_| {}),
        notify: Arc::new(|_| {}),
        call_human_keys: Arc::new(std::sync::Mutex::new(
            crate::rt::internal_api::CallHumanKeys::new(),
        )),
        clock: Arc::new(|| {
            chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00+09:00").unwrap()
        }),
        new_post_id: Arc::new(|| "0123456789abcdef".to_string()),
        env: Arc::new(std::collections::BTreeMap::new()),
        events: None,
    };
    let internal = crate::rt::internal_api::router(internal_state);

    let ticket_resp = private
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/web/ticket")
                .header(header::HOST, HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(ticket_resp.status().is_success(), "ticket mint failed");
    let ticket_body = axum::body::to_bytes(ticket_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let ticket_json: Value = serde_json::from_slice(&ticket_body).unwrap();
    let ticket = ticket_json["url"]
        .as_str()
        .unwrap()
        .split_once('#')
        .unwrap()
        .1
        .to_string();
    let login_resp = browser
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_login")
                .header(header::HOST, HOST)
                .header(header::ORIGIN, format!("http://{HOST}"))
                .header("x-aw-ticket", ticket)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::NO_CONTENT, "login failed");
    let cookie = login_resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let golden: Value = serde_json::from_str(
        &fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/rt/web/golden/golden.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let cases = golden["cases"].as_array().unwrap();
    let mut failures = Vec::new();
    let mut matched_pending = Vec::new();
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let method = case["method"].as_str().unwrap();
        let path = case["path"].as_str().unwrap();
        let mut uri = path.to_string();
        if let Some(q) = case["query"].as_object() {
            let mut parts = Vec::new();
            for (k, v) in q {
                if let Some(values) = v.as_array() {
                    for item in values {
                        parts.push(format!(
                            "{}={}",
                            percent_encode(k),
                            percent_encode(item.as_str().unwrap_or(""))
                        ));
                    }
                } else {
                    parts.push(format!(
                        "{}={}",
                        percent_encode(k),
                        percent_encode(v.as_str().unwrap_or(""))
                    ));
                }
            }
            if !parts.is_empty() {
                uri.push('?');
                uri.push_str(&parts.join("&"));
            }
        }
        let (ct, body) = match &case["body"] {
            Value::Null => (None, Vec::new()),
            Value::Object(o) if o.len() == 1 && o.contains_key("raw") => (
                Some("text/plain".to_string()),
                o["raw"].as_str().unwrap().as_bytes().to_vec(),
            ),
            b => (
                Some("application/json".to_string()),
                serde_json::to_vec(b).unwrap(),
            ),
        };
        let fresh = case.get("fresh").and_then(Value::as_bool).unwrap_or(false);
        let before_snapshot = if fresh {
            reset_golden_data(&seed, &data, &data_prefix);
            crate::rt::activity::reset_live_event_rate_limiter();
            Some(snapshot_files(&data))
        } else {
            None
        };
        let mut req = request(method, &uri, &cookie, ct.as_deref(), body);
        if let Some(headers) = case.get("headers").and_then(Value::as_object) {
            for (name, value) in headers {
                let name = axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap();
                let value = axum::http::HeaderValue::from_str(value.as_str().unwrap()).unwrap();
                req.headers_mut().insert(name, value);
            }
        }
        // The generator's outer middleware sets request.state.user to the owner for Board
        // settings PUTs (v1 local_trust leaves it unset and the route needs owner/admin). The
        // Rust guard does not touch the request user under local_trust either, so the same
        // caller is set here, outside production code.
        if method == "PUT"
            && path.starts_with("/api/channels/")
            && path.ends_with("/settings")
            && let Some(owner) = crate::auth::load_auth(&data)
                .ok()
                .and_then(|auth| auth.owner)
        {
            req.extensions_mut()
                .insert(crate::auth::RequestUser::from_auth_user(
                    &owner,
                    "local_trust",
                ));
        }
        let resp = if path.starts_with("/api/internal/") {
            internal.clone().oneshot(req).await.unwrap()
        } else {
            browser.clone().oneshot(req).await.unwrap()
        };
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let expected_status = case["status"].as_u64().unwrap() as u16;
        let expected_ct = case["content_type"].as_str().unwrap_or("");
        let mut mismatch = None;
        if status != expected_status {
            mismatch = Some(format!("status {status} != {expected_status}"));
        } else if content_type != *expected_ct {
            mismatch = Some(format!("content-type {content_type:?} != {expected_ct:?}"));
        } else if expected_ct.contains("json") {
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(actual) => {
                    let actual = normalize(actual, &data_prefix);
                    let actual = if REAL_CLOCK_CASES.contains(&id) {
                        mask_cancel_clock(actual)
                    } else {
                        actual
                    };
                    let actual = if MASK_ITEM_ID_CASES.contains(&id) {
                        mask_item_id(actual)
                    } else {
                        actual
                    };
                    let actual = canonicalize_value(actual);
                    let mut expected = normalize(case["json"].clone(), &data_prefix);
                    if MASK_ITEM_ID_CASES.contains(&id) {
                        expected = mask_item_id(expected);
                    }
                    let expected = canonicalize_value(expected);
                    if actual != expected {
                        mismatch = Some(format!(
                            "json differs\n  expected: {}\n  actual:   {}",
                            short(&expected),
                            short(&actual)
                        ));
                    }
                }
                Err(e) => mismatch = Some(format!("invalid json response: {e}")),
            }
        } else {
            let expected = base64::engine::general_purpose::STANDARD
                .decode(case["body_b64"].as_str().unwrap())
                .unwrap();
            if bytes.as_ref() != expected.as_slice() {
                mismatch = Some(format!(
                    "body differs: {} bytes != {} bytes",
                    bytes.len(),
                    expected.len()
                ));
            }
        }
        if let Some(before) = before_snapshot {
            let actual_files =
                canonicalize_value(Value::Array(changed_files(&before, &snapshot_files(&data))));
            let expected_files = canonicalize_value(case["files"].clone());
            if actual_files != expected_files {
                let msg = format!(
                    "files differ\n  expected: {}\n  actual:   {}",
                    short(&expected_files),
                    short(&actual_files)
                );
                mismatch = Some(match mismatch {
                    Some(existing) => format!("{existing}; {msg}"),
                    None => msg,
                });
            }
        }
        let pending = PENDING.contains(&id);
        match (mismatch, pending) {
            (Some(_), true) => {}
            (None, true) => matched_pending.push(id.to_string()),
            (Some(msg), false) => failures.push(format!("{id} {method} {uri}: {msg}")),
            (None, false) => {}
        }
    }
    let mut report = String::new();
    if !failures.is_empty() {
        report.push_str(&format!(
            "{} non-pending case(s) differ:\n{}\n",
            failures.len(),
            failures.join("\n")
        ));
    }
    if !matched_pending.is_empty() {
        report.push_str(&format!(
            "{} pending case(s) now match (remove from PENDING): {}\n",
            matched_pending.len(),
            matched_pending.join(", ")
        ));
    }
    if !report.is_empty() {
        panic!("{report}");
    }
}

/// v1 `_HEALTH_PATHS`: both health paths answer without a session and expose only the status.
/// The `events` table is absent here, so a handler that reached the DB would fail with 500.
#[tokio::test]
async fn public_health_paths_need_no_session_and_expose_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let data = base.join("data");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        data.join("config.json"),
        serde_json::json!({"setup_complete": true}).to_string(),
    )
    .unwrap();
    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(&(data))),
        root: data,
        state,
        people: BTreeMap::new(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: false,
        chat: Default::default(),
        events: Default::default(),
        cli: None,
        now: chrono::Utc::now,
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        c1b: Default::default(),
        media_proxy: Default::default(),
        voice: Default::default(),
        system: Default::default(),
    });
    let (browser, _private) = web::routers(app, 18500, Router::new());
    for path in ["/health", "/api/system/health"] {
        let resp = browser
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(path)
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json, serde_json::json!({"status": "ok"}), "{path}");
    }
}

/// W4a: replay every v1 auth_guard case against the real browser router. The golden
/// records the synthetic auth config, client address, Host/Origin and session cookie so
/// tests can rebuild the exact request without touching the committed seed.
#[tokio::test]
async fn golden_web_auth_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    let seed =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_auth/seed/data");
    copy_tree(&seed, &data);
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let base_auth: Value =
        serde_json::from_str(&fs::read_to_string(seed.join("auth.json")).unwrap()).unwrap();
    let golden: Value = serde_json::from_str(
        &fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/rt/web_auth/golden.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let seed_rel = golden["seed"].as_str().unwrap();
    assert_eq!(seed_rel, "tests/fixtures/rt/web_auth/seed");

    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
            &(data.clone()),
        )),
        root: data.clone(),
        state,
        people: BTreeMap::new(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: false,
        chat: Default::default(),
        events: Default::default(),
        cli: None,
        now: chrono::Utc::now,
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        c1b: Default::default(),
        media_proxy: Default::default(),
        voice: Default::default(),
        system: Default::default(),
    });
    let (browser, _private) = web::routers(app.clone(), 18500, Router::new());

    let mut failures = Vec::new();
    for case in golden["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let mut auth = base_auth.clone();
        auth["auth_mode"] = case["auth_mode"].clone();
        auth["trust_localhost"] = case["trust_localhost"].clone();
        fs::write(
            data.join("auth.json"),
            serde_json::to_string_pretty(&auth).unwrap() + "\n",
        )
        .unwrap();

        let client = case["client"].as_array().unwrap();
        let ip = client[0].as_str().unwrap().parse().unwrap();
        let port = client[1].as_u64().unwrap() as u16;
        let mut req = Request::builder()
            .method(Method::from_bytes(case["method"].as_str().unwrap().as_bytes()).unwrap())
            .uri(case["path"].as_str().unwrap())
            .header(header::HOST, case["host"].as_str().unwrap());
        if let Some(origin) = case["origin"].as_str() {
            req = req.header(header::ORIGIN, origin);
        }
        if let Some(token) = case["session_token"].as_str() {
            req = req.header(header::COOKIE, format!("session_token={token}"));
        }
        if let Some(forwarded) = case["forwarded_for"].as_str() {
            req = req.header("x-forwarded-for", forwarded);
        }
        let mut req = req.body(Body::empty()).unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::new(ip, port)));

        let resp = browser.clone().oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let expected_status = case["status"].as_u64().unwrap() as u16;
        let mut mismatch = None;
        if status != expected_status {
            mismatch = Some(format!("status {status} != {expected_status}"));
        } else if !case["json"].is_null() {
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !content_type.contains("json") {
                mismatch = Some(format!("content-type {content_type:?} is not json"));
            }
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(actual) => {
                    if actual != case["json"] {
                        mismatch = Some(format!(
                            "json differs\n  expected: {}\n  actual:   {}",
                            short(&case["json"]),
                            short(&actual)
                        ));
                    }
                }
                Err(e) => mismatch = Some(format!("invalid json response: {e}")),
            }
        }
        if let Some(msg) = mismatch {
            failures.push(format!("{id} {} {}: {msg}", case["method"], case["path"]));
        }
    }
    if !failures.is_empty() {
        panic!(
            "{} web_auth golden case(s) differ:\n{}\n",
            failures.len(),
            failures.join("\n")
        );
    }

    // Internal callers bypass the session guard only with a valid internal header.
    fs::write(
        data.join("auth.json"),
        serde_json::to_string_pretty(&base_auth).unwrap() + "\n",
    )
    .unwrap();
    let internal_token = app.internal_auth.operator_token();
    for (header_value, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some("synthetic-wrong-token"), StatusCode::UNAUTHORIZED),
        (Some(internal_token.as_str()), StatusCode::NOT_FOUND),
    ] {
        let mut req = Request::builder()
            .method(Method::GET)
            .uri("/api/internal/not-mounted")
            .header(header::HOST, "evil.example")
            .body(Body::empty())
            .unwrap();
        if let Some(value) = header_value {
            req = Request::builder()
                .method(Method::GET)
                .uri("/api/internal/not-mounted")
                .header(header::HOST, "evil.example")
                .header(crate::rt::internal_auth::HEADER, value)
                .body(Body::empty())
                .unwrap();
        }
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::new(
                "192.168.1.20".parse().unwrap(),
                50000,
            )));
        let resp = browser.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            expected,
            "internal header {header_value:?} should get {expected}"
        );
    }
}

const CHANGED_HASH: &str = "$argon2id$v=19$m=65536,t=3,p=4$MDEyMzQ1Njc4OWFiY2RlZg$/bfiI/wOXrc6AfJtNgaKLnDyVCIDTwqajdhCvPx/S2g";

fn valid_phc(value: &str) -> bool {
    let parts: Vec<&str> = value.split('$').collect();
    parts.len() == 6
        && parts[0].is_empty()
        && parts[1] == "argon2id"
        && parts[2] == "v=19"
        && parts[3] == "m=65536,t=3,p=4"
        && parts[4].len() == 22
        && parts[5].len() == 43
        && parts[4]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        && parts[5]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

fn token_chars(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn normalize_auth_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut hash_count = 0usize;
    let mut token_count = 0usize;
    for (index, line) in raw.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let mut current = line.to_string();
        let indent = current.len() - current.trim_start_matches(' ').len();
        if indent > 0 {
            let rest = &current[indent..];
            let prefix = "\"password_hash\": \"";
            if let Some(after) = rest.strip_prefix(prefix)
                && let Some(end) = after.find('"')
                && !after[..end].is_empty()
            {
                let value = &after[..end];
                assert!(valid_phc(value), "unexpected password_hash: {value:?}");
                hash_count += 1;
                current = format!(
                    "{}{}<HASH_{}>\"{}",
                    &current[..indent],
                    prefix,
                    hash_count,
                    &after[end + 1..]
                );
            }
        }
        let session_prefix = "    \"";
        if current.starts_with(session_prefix) {
            let suffix = "\": {";
            if current.ends_with(suffix) {
                let key_end = current.len() - suffix.len();
                if key_end > session_prefix.len() {
                    let key = &current[session_prefix.len()..key_end];
                    assert!(
                        key.len() == 64 && token_chars(key),
                        "unexpected session token: {key:?}"
                    );
                    token_count += 1;
                    current = format!("{session_prefix}<TOKEN_{token_count}>{suffix}");
                }
            }
        }
        let secret_prefix = "  \"secret_key\": \"";
        if let Some(after) = current.strip_prefix(secret_prefix)
            && let Some(end) = after.find('"')
            && !after[..end].is_empty()
        {
            let value = &after[..end];
            assert!(
                value.len() == 43 && token_chars(value),
                "unexpected secret_key: {value:?}"
            );
            current = format!("{secret_prefix}<SECRET_1>\"{}", &after[end + 1..]);
        }
        out.push_str(&current);
    }
    out
}

fn normalize_set_cookie_value(value: &str) -> String {
    const PREFIX: &str = "session_token=";
    if let Some(rest) = value.strip_prefix(PREFIX) {
        let end = rest.find(';').unwrap_or(rest.len());
        let token = &rest[..end];
        if token.len() == 64 && token_chars(token) {
            return format!("{PREFIX}<TOKEN>{}", &rest[end..]);
        }
    }
    value.to_string()
}

fn collect_profile_files(
    dir: &Path,
    data: &Path,
    out: &mut std::collections::BTreeMap<String, String>,
) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            collect_profile_files(&path, data, out);
        } else {
            let rel = path
                .strip_prefix(data)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, fs::read_to_string(&path).unwrap());
        }
    }
}

fn difference_report(label: &str, expected: &str, actual: &str) -> String {
    let expected_chars: Vec<char> = expected.chars().collect();
    let actual_chars: Vec<char> = actual.chars().collect();
    let index = expected_chars
        .iter()
        .zip(actual_chars.iter())
        .position(|(a, b)| a != b)
        .unwrap_or(expected_chars.len().min(actual_chars.len()));
    let start = index.saturating_sub(60);
    let expected_end = (index + 140).min(expected_chars.len());
    let actual_end = (index + 140).min(actual_chars.len());
    let expected_slice: String = expected_chars[start..expected_end].iter().collect();
    let actual_slice: String = actual_chars[start..actual_end].iter().collect();
    format!(
        "{label}: first diff at char {index}; expected={expected_slice:?}; actual={actual_slice:?}"
    )
}

fn apply_golden_hook(name: &str, root: &Path) {
    match name {
        "login_hash_changed" | "change_password_hash_changed" => {
            let _guard = crate::auth_write::auth_write_lock();
            let mut config = crate::auth::load_auth(root).unwrap();
            let user = config
                .users
                .iter_mut()
                .find(|user| user.username == "member")
                .unwrap();
            user.password_hash = Some(CHANGED_HASH.to_string());
            crate::auth_write::save_auth_locked(root, &config).unwrap();
        }
        "login_user_removed" | "change_password_user_removed" => {
            let _guard = crate::auth_write::auth_write_lock();
            let mut config = crate::auth::load_auth(root).unwrap();
            config.users.retain(|user| user.username != "member");
            crate::auth_write::save_auth_locked(root, &config).unwrap();
        }
        "add_duplicate" => {
            let _guard = crate::auth_write::auth_write_lock();
            let mut config = crate::auth::load_auth(root).unwrap();
            config.users.push(crate::auth::AuthUser {
                username: "racer".to_string(),
                display_name: "Race User".to_string(),
                bio: String::new(),
                password_hash: None,
                role: "user".to_string(),
                created_at: Some(crate::auth_write::now_local_string()),
            });
            crate::auth_write::save_auth_locked(root, &config).unwrap();
        }
        _ => panic!("unknown hook: {name}"),
    }
}

/// W4b: replay every v1 web_auth_write case against the browser router, comparing raw
/// normalized response bodies, Set-Cookie headers, Location, raw auth.json text and
/// profile files.
#[tokio::test]
async fn golden_web_auth_write() {
    use chrono::{DateTime, NaiveDateTime, Utc};
    use std::collections::BTreeMap;

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    let seed = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/web_auth_write/seed/data");
    copy_tree(&seed, &data);
    fs::create_dir_all(data.join("animas/anima_user")).unwrap();
    fs::create_dir_all(data.join("shared")).unwrap();
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let base_auth: Value =
        serde_json::from_str(&fs::read_to_string(seed.join("auth.json")).unwrap()).unwrap();
    let base_config: Value =
        serde_json::from_str(&fs::read_to_string(seed.join("config.json")).unwrap()).unwrap();
    let golden: Value = serde_json::from_str(
        &fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/rt/web_auth_write/golden.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        golden["seed"].as_str().unwrap(),
        "tests/fixtures/rt/web_auth_write/seed"
    );

    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
            &(data.clone()),
        )),
        root: data.clone(),
        state,
        people: BTreeMap::new(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: false,
        now: chrono::Utc::now,
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        c1b: Default::default(),
        media_proxy: Default::default(),
        system: Default::default(),
        chat: Default::default(),
        events: Default::default(),
        cli: None,
        voice: Default::default(),
    });
    let (browser, _private) = web::routers(app.clone(), 18500, Router::new());

    let mut failures = Vec::new();
    for case in golden["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let clock = if case["clock"].is_object() {
            &case["clock"]
        } else {
            &golden["clock"]
        };
        let local =
            NaiveDateTime::parse_from_str(clock["local"].as_str().unwrap(), "%Y-%m-%dT%H:%M:%S%.f")
                .unwrap();
        let utc: DateTime<Utc> = DateTime::parse_from_rfc3339(clock["utc"].as_str().unwrap())
            .unwrap()
            .with_timezone(&Utc);
        let _clock_guard = crate::auth_write::install_test_clock(local, utc);

        let mut auth = base_auth.clone();
        auth["auth_mode"] = case["auth_mode"].clone();
        auth["trust_localhost"] = case["trust_localhost"].clone();
        let prepare = &case["prepare"];
        if prepare["remove_owner"].as_bool().unwrap_or(false) {
            auth["owner"] = Value::Null;
        }
        if let Some(patch) = prepare["owner_patch"].as_object() {
            let owner = auth["owner"].as_object_mut().unwrap();
            for (key, value) in patch {
                owner.insert(key.clone(), value.clone());
            }
        }
        if let Some(sessions) = prepare["sessions"].as_array() {
            let mut map = serde_json::Map::new();
            for session in sessions {
                let mut entry = serde_json::Map::new();
                entry.insert("username".to_string(), session["username"].clone());
                entry.insert("created_at".to_string(), session["created_at"].clone());
                map.insert(
                    session["token"].as_str().unwrap().to_string(),
                    Value::Object(entry),
                );
            }
            auth["sessions"] = Value::Object(map);
        }
        if let Some(extra) = prepare["users_append"].as_array() {
            auth["users"]
                .as_array_mut()
                .unwrap()
                .extend(extra.iter().cloned());
        }
        fs::write(
            data.join("auth.json"),
            serde_json::to_string_pretty(&auth).unwrap(),
        )
        .unwrap();

        let mut config = base_config.clone();
        config["server"].as_object_mut().unwrap().insert(
            "session_ttl_days".to_string(),
            case["session_ttl_days"].clone(),
        );
        fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        crate::rt::config::invalidate_cache();

        let users_dir = data.join("shared/users");
        if users_dir.exists() {
            fs::remove_dir_all(&users_dir).unwrap();
        }

        if let Some(hook_name) = case["hook"].as_str() {
            let name = hook_name.to_string();
            crate::auth_write::set_test_hook(move |root| apply_golden_hook(&name, root));
        }

        let mut builder = Request::builder()
            .method(Method::from_bytes(case["method"].as_str().unwrap().as_bytes()).unwrap())
            .uri(case["path"].as_str().unwrap())
            .header(header::HOST, case["host"].as_str().unwrap());
        if let Some(origin) = case["origin"].as_str() {
            builder = builder.header(header::ORIGIN, origin);
        }
        if let Some(token) = case["session_token"].as_str() {
            builder = builder.header(header::COOKIE, format!("session_token={token}"));
        }
        if let Some(forwarded) = case["forwarded_proto"].as_str() {
            builder = builder.header("x-forwarded-proto", forwarded);
        }
        if let Some(content_type) = case["content_type"].as_str() {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let body = case["body"].as_str().unwrap().as_bytes().to_vec();
        let mut req = builder.body(Body::from(body)).unwrap();
        let client = case["client"].as_array().unwrap();
        let ip = client[0].as_str().unwrap().parse().unwrap();
        let port = client[1].as_u64().unwrap() as u16;
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::new(ip, port)));

        let resp = browser.clone().oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let actual_cookies: Vec<String> = resp
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| normalize_set_cookie_value(value.to_str().unwrap()))
            .collect();
        let actual_location = resp
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let actual_body = std::str::from_utf8(&bytes).unwrap().to_string();
        let actual_auth = normalize_auth_text(&fs::read_to_string(data.join("auth.json")).unwrap());
        let mut actual_profiles = BTreeMap::new();
        if users_dir.is_dir() {
            collect_profile_files(&users_dir, &data, &mut actual_profiles);
        }

        let mut mismatches = Vec::new();
        let expected_status = case["status"].as_u64().unwrap() as u16;
        if status != expected_status {
            mismatches.push(format!("status expected {expected_status} actual {status}"));
        }
        let expected_body = case["response_body"].as_str().unwrap();
        if actual_body != expected_body {
            mismatches.push(difference_report("body", expected_body, &actual_body));
        }
        let expected_cookies: Vec<String> = case["set_cookie"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect();
        if actual_cookies != expected_cookies {
            mismatches.push(format!(
                "set_cookie expected {expected_cookies:?} actual {actual_cookies:?}"
            ));
        }
        let expected_location = case["location"].as_str().map(str::to_string);
        if actual_location != expected_location {
            mismatches.push(format!(
                "location expected {expected_location:?} actual {actual_location:?}"
            ));
        }
        let expected_auth = case["auth"].as_str().unwrap();
        if actual_auth != expected_auth {
            mismatches.push(difference_report("auth", expected_auth, &actual_auth));
        }
        let expected_profiles: BTreeMap<String, String> = case["profiles"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_string()))
            .collect();
        if actual_profiles != expected_profiles {
            mismatches.push(format!(
                "profiles expected {expected_profiles:?} actual {actual_profiles:?}"
            ));
        }
        if !mismatches.is_empty() {
            failures.push(format!(
                "{id} {} {}: {}",
                case["method"].as_str().unwrap(),
                case["path"].as_str().unwrap(),
                mismatches.join("; ")
            ));
        }
    }
    if !failures.is_empty() {
        panic!(
            "{} web_auth_write golden case(s) differ:\n{}\n",
            failures.len(),
            failures.join("\n")
        );
    }
}

/// v1 revokes an expired session in auth.json while validating it. The read-only preview runs on
/// the production DATA next to v1, so there the guard must refuse the session without writing.
#[tokio::test]
async fn expired_session_is_revoked_only_when_the_server_may_write() {
    for read_only in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let data = base.join("data");
        copy_tree(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/rt/web_auth_write/seed/data"),
            &data,
        );
        let state = base.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let mut auth: Value =
            serde_json::from_str(&fs::read_to_string(data.join("auth.json")).unwrap()).unwrap();
        let owner = auth["owner"]["username"].as_str().unwrap().to_string();
        auth["sessions"] = json!({
            "expired-token": {"username": owner, "created_at": "2020-01-01T00:00:00+09:00"}
        });
        let before = serde_json::to_string_pretty(&auth).unwrap();
        fs::write(data.join("auth.json"), &before).unwrap();

        let app = Arc::new(App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                &(data.clone()),
            )),
            root: data.clone(),
            state,
            people: BTreeMap::new(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only,
            now: chrono::Utc::now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            c1b: Default::default(),
            media_proxy: Default::default(),
            system: Default::default(),
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            voice: Default::default(),
        });
        let (browser, _private) = web::routers(app, 18500, Router::new());
        let mut req = Request::builder()
            .method(Method::GET)
            .uri("/api/animas")
            .header(header::HOST, "animaworks.example")
            .header(header::COOKIE, "session_token=expired-token")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::new(
                "203.0.113.7".parse().unwrap(),
                40000,
            )));
        let resp = browser.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "read_only={read_only}"
        );

        let after = fs::read_to_string(data.join("auth.json")).unwrap();
        if read_only {
            assert_eq!(
                after, before,
                "the read-only preview must not write auth.json"
            );
        } else {
            let after: Value = serde_json::from_str(&after).unwrap();
            assert!(
                after["sessions"].get("expired-token").is_none(),
                "v1 revokes the expired session: {after}"
            );
        }
    }
}

/// The preview is read-only, so the cancel POST must be refused by the guard before
/// it can open/create the task store.
#[tokio::test]
async fn preview_read_only_refuses_taskboard_cancel_post() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web/seed/data"),
        &data,
    );
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
            &(data.clone()),
        )),
        root: data.clone(),
        state,
        people: BTreeMap::new(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: true,
        chat: Default::default(),
        now: golden_recorded_now,
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        c1b: Default::default(),
        media_proxy: Default::default(),
        system: Default::default(),
        events: Default::default(),
        cli: None,
        voice: Default::default(),
    });
    let (browser, _private) = web::routers(app, 18500, Router::new());
    let resp = browser
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/task-board/alice/t1/cancel")
                .header(header::HOST, HOST)
                .header(header::ORIGIN, format!("http://{HOST}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"reason":"preview"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(!data.join("shared/taskboard.sqlite3").exists());
}

#[tokio::test]
async fn preview_read_only_refuses_channel_settings_put() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web/seed/data"),
        &data,
    );
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let jsonl = data.join("shared/channels/general.jsonl");
    let meta = data.join("shared/channels/general.meta.json");
    let before_jsonl = fs::read(&jsonl).unwrap();
    let before_meta = fs::read(&meta).unwrap();
    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
            &(data.clone()),
        )),
        system: Default::default(),
        voice: Default::default(),

        root: data.clone(),
        state,
        people: BTreeMap::new(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: true,
        chat: Default::default(),
        now: golden_recorded_now,
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        c1b: Default::default(),
        media_proxy: Default::default(),
        events: Default::default(),
        cli: None,
    });
    let (browser, _private) = web::routers(app, 18500, Router::new());
    let resp = browser
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/channels/general/settings")
                .header(header::HOST, HOST)
                .header(header::ORIGIN, format!("http://{HOST}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"description":"preview"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(fs::read(&jsonl).unwrap(), before_jsonl);
    assert_eq!(fs::read(&meta).unwrap(), before_meta);
}

/// C1a: replay every v1 `config_write` golden case (`PUT /api/system/config/value` and
/// `/wizard`) against the browser router, comparing raw response bodies, raw config.json
/// text and every anima `status.json` text.
#[tokio::test]
async fn config_write_golden() {
    use std::collections::BTreeMap;

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    let seed =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/config_write/seed/data");
    copy_tree(&seed, &data);
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let golden: Value = serde_json::from_str(
        &fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/rt/config_write/golden.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        golden["seed"].as_str().unwrap(),
        "tests/fixtures/rt/config_write/seed/data"
    );

    // The v1 golden mounts the config router directly (without the setup guard), while the
    // replay goes through the browser router. Freeze setup as complete only while the guard
    // snapshot is built, then restore the seed bytes so case diffs still compare the raw
    // `setup_complete: false` fixture.
    let config_path = data.join("config.json");
    let config_text = fs::read_to_string(&config_path).unwrap();
    let mut config_value: Value = serde_json::from_str(&config_text).unwrap();
    config_value["setup_complete"] = Value::Bool(true);
    fs::write(&config_path, serde_json::to_string(&config_value).unwrap()).unwrap();
    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
            &(data.clone()),
        )),
        root: data.clone(),
        state,
        people: BTreeMap::new(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: false,
        chat: Default::default(),
        events: Default::default(),
        cli: None,
        now: chrono::Utc::now,
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        c1b: Default::default(),
        media_proxy: Default::default(),
        voice: Default::default(),
        system: Default::default(),
    });
    let (router, _private) = web::routers(app, 18500, Router::new());
    fs::write(&config_path, config_text).unwrap();

    let mut failures = Vec::new();
    for case in golden["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        if data.exists() {
            fs::remove_dir_all(&data).unwrap();
        }
        copy_tree(&seed, &data);
        crate::rt::config::invalidate_cache();

        let method = Method::from_bytes(case["method"].as_str().unwrap().as_bytes()).unwrap();
        let body = serde_json::to_vec(&case["body"]).unwrap();
        let req = Request::builder()
            .method(method)
            .uri(case["path"].as_str().unwrap())
            .header(header::HOST, HOST)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let actual_body = String::from_utf8(bytes.to_vec()).unwrap();

        let mut mismatches = Vec::new();
        let expected_status = case["status"].as_u64().unwrap() as u16;
        if status != expected_status {
            mismatches.push(format!("status {status} != {expected_status}"));
        }
        let expected_body = case["response_body"].as_str().unwrap();
        if actual_body != expected_body {
            mismatches.push(difference_report(
                "response body",
                expected_body,
                &actual_body,
            ));
        }
        let expected_config = case["config"].as_str().unwrap();
        let actual_config = fs::read_to_string(data.join("config.json")).unwrap_or_default();
        if actual_config != expected_config {
            mismatches.push(difference_report(
                "config.json",
                expected_config,
                &actual_config,
            ));
        }

        let expected_statuses: BTreeMap<String, String> = case["statuses"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(path, text)| (path.clone(), text.as_str().unwrap().to_string()))
            .collect();
        let mut actual_statuses = BTreeMap::new();
        let animas = data.join("animas");
        if let Ok(entries) = fs::read_dir(&animas) {
            for entry in entries.flatten() {
                let anima_dir = entry.path();
                if !anima_dir.is_dir() {
                    continue;
                }
                let status_path = anima_dir.join("status.json");
                if status_path.is_file() {
                    let rel = status_path
                        .strip_prefix(&data)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    actual_statuses.insert(rel, fs::read_to_string(&status_path).unwrap());
                }
            }
        }
        if expected_statuses != actual_statuses {
            let expected_keys: Vec<&String> = expected_statuses.keys().collect();
            let actual_keys: Vec<&String> = actual_statuses.keys().collect();
            if expected_keys != actual_keys {
                mismatches.push(format!(
                    "status files differ: expected={expected_keys:?} actual={actual_keys:?}"
                ));
            } else {
                for (path, expected) in &expected_statuses {
                    let actual = &actual_statuses[path];
                    if actual != expected {
                        mismatches.push(difference_report(
                            &format!("status {path}"),
                            expected,
                            actual,
                        ));
                    }
                }
            }
        }

        if !mismatches.is_empty() {
            failures.push(format!(
                "{name} {} {}: {}",
                case["method"].as_str().unwrap(),
                case["path"].as_str().unwrap(),
                mismatches.join("; ")
            ));
        }
    }
    if !failures.is_empty() {
        panic!(
            "{} config_write golden case(s) differ:\n{}\n",
            failures.len(),
            failures.join("\n")
        );
    }
}

struct C1bFakeDiscord {
    error: Option<String>,
    result: Vec<Value>,
    calls: std::sync::Arc<Mutex<Vec<Value>>>,
}

impl crate::config_c1b::DiscordTransport for C1bFakeDiscord {
    fn get_guild_channels<'a>(
        &'a self,
        token: &'a str,
        guild_id: &'a str,
    ) -> crate::config_c1b::DiscordFuture<'a, Result<Vec<Value>, String>> {
        Box::pin(async move {
            {
                let mut calls = self.calls.lock().unwrap();
                calls.push(json!({"call": "init", "token": token}));
                calls.push(json!({"call": "get_guild_channels", "guild_id": guild_id}));
            }
            match &self.error {
                Some(error) => Err(error.clone()),
                None => Ok(self.result.clone()),
            }
        })
    }

    fn close(&self) {
        self.calls.lock().unwrap().push(json!({"call": "close"}));
    }
}

type C1bCalls = std::sync::Arc<Mutex<Vec<Value>>>;

struct C1bFakeSystem {
    data_dir: std::path::PathBuf,
    names: Mutex<Vec<String>>,
    calls: C1bCalls,
}

impl crate::config_c1b::SystemReloadBackend for C1bFakeSystem {
    fn names(&self) -> Vec<String> {
        self.names.lock().unwrap().clone()
    }

    fn add_name(&self, name: &str) {
        let mut names = self.names.lock().unwrap();
        if !names.iter().any(|known| known == name) {
            names.push(name.to_string());
        }
    }

    fn remove_name(&self, name: &str) {
        self.names.lock().unwrap().retain(|known| known != name);
    }

    fn busy_state<'a>(&'a self, name: &'a str) -> crate::config_c1b::DiscordFuture<'a, Value> {
        Box::pin(async move { crate::config_c1b::busy_state_from_disk(&self.data_dir, name) })
    }

    fn start_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> crate::config_c1b::DiscordFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!({"call": "start_anima", "name": name}));
            Ok(())
        })
    }

    fn stop_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> crate::config_c1b::DiscordFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!({"call": "stop_anima", "name": name}));
            Ok(())
        })
    }

    fn restart_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> crate::config_c1b::DiscordFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!({"call": "restart_anima", "name": name}));
            Ok(())
        })
    }

    fn reconcile<'a>(&'a self) -> crate::config_c1b::DiscordFuture<'a, Result<Value, String>> {
        Box::pin(async move { Ok(json!({"status": "ok"})) })
    }
}

struct C1bFakeReloadManager {
    result: Value,
    slack_result: Value,
    credentials_result: Value,
    calls: C1bCalls,
}

impl crate::config_c1b::ReloadManager for C1bFakeReloadManager {
    fn reload_all<'a>(&'a self) -> crate::config_c1b::DiscordFuture<'a, Value> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!({"call": "reload_all"}));
            self.result.clone()
        })
    }

    fn reload_slack<'a>(&'a self) -> crate::config_c1b::DiscordFuture<'a, Value> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!({"call": "reload_slack"}));
            self.slack_result.clone()
        })
    }

    fn reload_credentials<'a>(&'a self) -> crate::config_c1b::DiscordFuture<'a, Value> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!({"call": "reload_credentials"}));
            self.credentials_result.clone()
        })
    }
}

struct C1bFakeGateway {
    label: &'static str,
    calls: C1bCalls,
}

impl crate::config_c1b::SyncReloader for C1bFakeGateway {
    fn reload(&self) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(json!({"call": format!("{}_gateway.reload", self.label)}));
        Ok(())
    }
}

/// C1b: replay v1 auth settings golden cases against the browser router.
#[tokio::test]
async fn golden_web_api_config_c1b() {
    use std::collections::BTreeMap;

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/config_c1b");
    let seed = fixture.join("seed/data");
    let fake = fixture.join("seed/fake");
    copy_tree(&seed, &data);
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let golden: Value =
        serde_json::from_str(&fs::read_to_string(fixture.join("golden.json")).unwrap()).unwrap();
    assert_eq!(
        golden["seed"].as_str().unwrap(),
        "tests/fixtures/rt/config_c1b/seed/data"
    );

    let config_path = data.join("config.json");
    let config_text = fs::read_to_string(&config_path).unwrap();
    let mut config_value: Value = serde_json::from_str(&config_text).unwrap();
    config_value["setup_complete"] = Value::Bool(true);
    fs::write(&config_path, serde_json::to_string(&config_value).unwrap()).unwrap();
    let app = Arc::new(App {
        media_proxy: Default::default(),
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(&data)),
        cli: None,
        system: Default::default(),
        voice: Default::default(),
        root: data.clone(),
        state,
        people: BTreeMap::new(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: false,
        chat: Default::default(),
        events: Default::default(),
        now: chrono::Utc::now,
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        c1b: Default::default(),
    });
    let (router, _private) = web::routers(app.clone(), 18500, Router::new());
    fs::write(&config_path, config_text).unwrap();

    let raw_files = [
        "config.json",
        "animas/.bootstrap_retries.json",
        "run/discord_thread_map.json",
        "run/discord_webhooks.json",
    ];
    let mut failures = Vec::new();
    for case in golden["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        if data.exists() {
            fs::remove_dir_all(&data).unwrap();
        }
        copy_tree(&seed, &data);
        crate::rt::config::invalidate_cache();
        let discord_spec = &case["discord"];
        if discord_spec["no_guild"].as_bool() == Some(true) && discord_spec.is_object() {
            crate::rt::config::update_config_at(&config_path, |config| -> anyhow::Result<()> {
                config.external_messaging.discord.guild_id.clear();
                Ok(())
            })
            .unwrap();
            crate::rt::config::invalidate_cache();
        }
        let recorded: C1bCalls = Arc::new(Mutex::new(Vec::new()));
        let fake_discord = Arc::new(C1bFakeDiscord {
            error: discord_spec["error"].as_str().map(str::to_string),
            result: discord_spec["result"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            calls: recorded.clone(),
        });
        app.c1b.set_discord_transport(Some(fake_discord.clone()));
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        let fake_case = &case["fake"];
        let home = fake_case["home"].as_str().unwrap();
        env.insert(
            "HOME".into(),
            fake.join("homes").join(home).to_string_lossy().into_owned(),
        );
        env.insert(
            "USERPROFILE".into(),
            fake.join("homes").join(home).to_string_lossy().into_owned(),
        );
        env.insert(
            "PATH".into(),
            fake.join("empty_bin").to_string_lossy().into_owned(),
        );
        if let Some(map) = case["env"].as_object() {
            for (k, v) in map {
                env.insert(k.clone(), v.as_str().unwrap().to_string());
            }
        }
        if fake_case["claude"].as_bool().unwrap() {
            env.insert(
                "ANIMAWORKS_CLAUDE_CLI".into(),
                fake.join("bin/claude").to_string_lossy().into_owned(),
            );
        }
        if fake_case["codex"].as_bool().unwrap() {
            env.insert(
                "ANIMAWORKS_CODEX_PATH".into(),
                fake.join("bin/codex").to_string_lossy().into_owned(),
            );
        }
        app.c1b.set_env(env);
        let mut hooks = crate::config_c1b::ReloadHooks::default();
        let runtime = &case["runtime"];
        if runtime.is_object() {
            if let Some(sidecars) = runtime["sidecar"].as_object() {
                let run_dir = data.join("run/animas");
                fs::create_dir_all(&run_dir).unwrap();
                for (name, value) in sidecars {
                    fs::write(
                        run_dir.join(format!("{name}.busy.json")),
                        serde_json::to_vec(value).unwrap(),
                    )
                    .unwrap();
                }
            }
            if let Some(bootstrapping) = runtime["bootstrapping"].as_array() {
                for name in bootstrapping.iter().filter_map(Value::as_str) {
                    let state_dir = data.join("animas").join(name).join("state");
                    fs::create_dir_all(&state_dir).unwrap();
                    fs::write(
                        state_dir.join("bootstrap_state.json"),
                        serde_json::to_vec(&json!({
                            "version": 1,
                            "state": "running",
                            "mode": "auto",
                            "reason": "",
                            "completed_at": null,
                            "last_error": "",
                            "validation_errors": [],
                            "retry_count": 0,
                        }))
                        .unwrap(),
                    )
                    .unwrap();
                }
            }
            let system = Arc::new(C1bFakeSystem {
                data_dir: data.clone(),
                names: Mutex::new(
                    runtime["names"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|value| value.as_str().map(str::to_string))
                        .collect(),
                ),
                calls: recorded.clone(),
            });
            hooks.system = Some(system);
            if runtime["manager"].as_bool() == Some(true) {
                hooks.manager = Some(Arc::new(C1bFakeReloadManager {
                    result: runtime.get("manager_result").cloned().unwrap_or_else(|| {
                        json!({
                            "config": {"status": "ok"},
                            "credentials": {"status": "ok"},
                            "slack": {"status": "skipped", "reason": "no_manager"},
                            "zoom": {"status": "skipped", "reason": "no_manager"},
                            "animas": {"status": "skipped", "reason": "no_supervisor"},
                        })
                    }),
                    slack_result: runtime
                        .get("slack_result")
                        .cloned()
                        .unwrap_or_else(|| json!({"status": "ok"})),
                    credentials_result: runtime
                        .get("credentials_result")
                        .cloned()
                        .unwrap_or_else(|| json!({"status": "ok"})),
                    calls: recorded.clone(),
                }));
            }
            if runtime["discord_gateway"].as_bool() == Some(true) {
                hooks.discord_gateway = Some(Arc::new(C1bFakeGateway {
                    label: "discord",
                    calls: recorded.clone(),
                }));
            }
            if runtime["github_gateway"].as_bool() == Some(true) {
                hooks.github_gateway = Some(Arc::new(C1bFakeGateway {
                    label: "github",
                    calls: recorded.clone(),
                }));
            }
        }
        app.c1b.set_reload_hooks(hooks);

        let method = Method::from_bytes(case["method"].as_str().unwrap().as_bytes()).unwrap();
        let raw_body = case["raw_body"].as_str();
        let body = if let Some(raw) = raw_body {
            Body::from(raw.to_string())
        } else if case["body"].is_null() {
            Body::empty()
        } else {
            Body::from(serde_json::to_vec(&case["body"]).unwrap())
        };
        let mut builder = Request::builder()
            .method(method)
            .uri(case["path"].as_str().unwrap())
            .header(header::HOST, HOST);
        if raw_body.is_some() || !case["body"].is_null() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let req = builder.body(body).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let actual_body = String::from_utf8(bytes.to_vec()).unwrap();

        let mut mismatches = Vec::new();
        let expected_status = case["status"].as_u64().unwrap() as u16;
        if status != expected_status {
            mismatches.push(format!("status {status} != {expected_status}"));
        }
        let expected_body = case["response_body"].as_str().unwrap();
        if actual_body != expected_body {
            mismatches.push(difference_report(
                "response body",
                expected_body,
                &actual_body,
            ));
        }
        let expected_files: BTreeMap<String, String> = case["files"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(path, text)| (path.clone(), text.as_str().unwrap().to_string()))
            .collect();
        let mut actual_files = BTreeMap::new();
        for rel in raw_files {
            let path = data.join(rel);
            if path.is_file() {
                actual_files.insert(rel.to_string(), fs::read_to_string(&path).unwrap());
            }
        }
        if expected_files != actual_files {
            let expected_keys: Vec<&String> = expected_files.keys().collect();
            let actual_keys: Vec<&String> = actual_files.keys().collect();
            if expected_keys != actual_keys {
                mismatches.push(format!(
                    "files differ: expected={expected_keys:?} actual={actual_keys:?}"
                ));
            } else {
                for (path, expected) in &expected_files {
                    let actual = &actual_files[path];
                    if actual != expected {
                        mismatches.push(difference_report(
                            &format!("file {path}"),
                            expected,
                            actual,
                        ));
                    }
                }
            }
        }
        let actual_recorded = Value::Array(recorded.lock().unwrap().clone());
        if case["recorded"].is_array() && actual_recorded != case["recorded"] {
            mismatches.push(format!(
                "recorded calls differ: expected={} actual={}",
                case["recorded"], actual_recorded
            ));
        }
        if !mismatches.is_empty() {
            failures.push(format!(
                "{name} {} {}: {}",
                case["method"].as_str().unwrap(),
                case["path"].as_str().unwrap(),
                mismatches.join("; ")
            ));
        }
    }
    if !failures.is_empty() {
        panic!(
            "{} config_c1b golden case(s) differ:\n{}\n",
            failures.len(),
            failures.join("\n")
        );
    }
}

fn normalize_page_times(v: Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut out = serde_json::Map::new();
            for (k, item) in o {
                let nv = if matches!(k.as_str(), "started_at" | "ready_at" | "elapsed_seconds")
                    && !item.is_null()
                {
                    Value::String("<TIME>".into())
                } else {
                    normalize_page_times(item)
                };
                out.insert(k, nv);
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.into_iter().map(normalize_page_times).collect()),
        v => v,
    }
}

#[tokio::test]
async fn golden_web_pages() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_pages");
    let static_dir = base.join("static");
    copy_tree(&fixture.join("static"), &static_dir);
    let original_scene =
        fs::read_to_string(fixture.join("data/workspace_pixel/scene.json")).unwrap();
    let golden: Value =
        serde_json::from_str(&fs::read_to_string(fixture.join("golden.json")).unwrap()).unwrap();
    let version = golden["version"].as_str().unwrap().to_string();
    let cases = golden["cases"].as_array().unwrap();

    let mut checked = 0usize;
    for (name, base_path, setup_complete) in [
        ("empty", "", true),
        ("aw", "/aw", true),
        ("aw-incomplete", "/aw", false),
    ] {
        let data = base.join(format!("data-{name}"));
        copy_tree(&fixture.join("data"), &data);
        fs::create_dir_all(data.join("animas")).unwrap();
        fs::create_dir_all(data.join("shared")).unwrap();
        fs::write(
            data.join("config.json"),
            serde_json::json!({
                "locale": "ja",
                "setup_complete": setup_complete,
                "server": {"base_path": base_path},
            })
            .to_string(),
        )
        .unwrap();
        let state = base.join(format!("state-{name}"));
        fs::create_dir_all(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let app = Arc::new(App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                &(data.clone()),
            )),
            root: data.clone(),
            state,
            people: BTreeMap::new(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only: false,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: chrono::Utc::now,
            static_config: crate::web::StaticConfig::new(
                static_dir.clone(),
                version.clone(),
                crate::web::StaticConfig::normalize_base_path(base_path),
            ),
            startup: Default::default(),
            c1b: Default::default(),
            media_proxy: Default::default(),
            voice: Default::default(),
            system: Default::default(),
        });
        app.startup.begin_startup("起動準備中");
        app.startup.set_phase(
            "preflight",
            Some("実行エンジンの事前確認を実行中"),
            None,
            None,
            None,
            true,
        );
        app.startup.set_phase(
            "spawning_animas",
            Some("Anima プロセスを起動中"),
            Some(0),
            Some(2),
            None,
            false,
        );
        app.startup
            .set_phase("ready", Some("起動完了"), None, None, None, true);
        let (browser, _private) = web::routers(app.clone(), 18500, Router::new());
        let scene = data.join("workspace_pixel/scene.json");

        for case in cases {
            let case_base = case["base_path"].as_str().unwrap();
            let case_setup = case
                .get("setup_complete")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if case_base != base_path || case_setup != setup_complete {
                continue;
            }
            let cname = case["case"].as_str().unwrap();
            match cname {
                "pixel-scene-missing" => {
                    if scene.exists() {
                        fs::remove_file(&scene).unwrap();
                    }
                }
                "pixel-scene-invalid" => fs::write(&scene, "{broken").unwrap(),
                "pixel-scene-non-object" => fs::write(&scene, "[1, 2]").unwrap(),
                _ => fs::write(&scene, &original_scene).unwrap(),
            }
            let target = case["target"].as_str().unwrap();
            let method = case["method"].as_str().unwrap();
            let req = request(method, target, "", None, vec![]);
            let resp = browser.clone().oneshot(req).await.unwrap();
            let status = resp.status().as_u16();
            assert_eq!(
                status,
                case["status"].as_u64().unwrap() as u16,
                "{}",
                case["id"]
            );
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                content_type,
                case["content_type"].as_str().unwrap(),
                "content_type {}",
                case["id"]
            );
            let cache_control = resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                cache_control,
                case["cache_control"].as_str().unwrap(),
                "cache_control {}",
                case["id"]
            );
            let location = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                location,
                case["location"].as_str().unwrap(),
                "location {}",
                case["id"]
            );
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            if case["content_type"]
                .as_str()
                .unwrap()
                .starts_with("application/json")
            {
                let actual: Value = serde_json::from_slice(&body).unwrap();
                let actual = canonicalize_value(normalize_page_times(actual));
                let expected = canonicalize_value(case["json"].clone());
                assert_eq!(actual, expected, "json {}", case["id"]);
            } else {
                let actual = base64::engine::general_purpose::STANDARD.encode(&body);
                assert_eq!(
                    actual,
                    case["body_b64"].as_str().unwrap(),
                    "body {}",
                    case["id"]
                );
            }
            checked += 1;
        }
    }
    assert_eq!(checked, cases.len());
}

/// Preview read-only guard: part 4 reads (usage, model/tool lists, timeline) must not
/// write DATA even with cache refresh requested, and their POST endpoints must be refused.
#[tokio::test]
async fn preview_read_only_part4_endpoints_do_not_write_data() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web/seed/data"),
        &data,
    );
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

    let fake_claude = data.join("fakebin/claude");
    let fake_codex = data.join("fakebin/codex");
    let fake_claude_str = fake_claude.to_string_lossy().into_owned();
    let fake_codex_str = fake_codex.to_string_lossy().into_owned();
    let mut fake_cli = crate::rt::cli_env::FakeCli::new("preview-part4");
    fake_cli.home = Some(base.join("home"));
    fake_cli = fake_cli.executable("claude", fake_claude);
    fake_cli = fake_cli.executable("codex", fake_codex);
    fake_cli = fake_cli.output(&fake_claude_str, &["--version"], 0, "2.1.0 (Claude Code)\n");
    fake_cli = fake_cli.output("claude", &["--help"], 0, FAKE_CLAUDE_HELP);
    fake_cli = fake_cli.output(&fake_codex_str, &["--help"], 0, "codex help\n");
    fake_cli = fake_cli.output(
        &fake_codex_str,
        &["login", "status"],
        0,
        "Logged in as preview@example.test\n",
    );
    fake_cli = fake_cli.output(
        &fake_codex_str,
        &["debug", "models"],
        0,
        "{\"models\":[]}\n",
    );
    let fake_cli: Arc<dyn crate::rt::cli_env::CliEnv> = Arc::new(fake_cli);

    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
            &(data.clone()),
        )),
        c1b: Default::default(),
        root: data.clone(),
        state,
        people: BTreeMap::new(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: true,
        chat: Default::default(),
        cli: Some(fake_cli),
        now: golden_recorded_now,
        events: Default::default(),
        media_proxy: Default::default(),
        system: Default::default(),
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        voice: Default::default(),
    });
    let (browser, _private) = web::routers(app, 18500, Router::new());

    fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    walk(root, &path, out);
                } else {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    let bytes = if entry.file_type().unwrap().is_symlink() {
                        fs::read_link(&path)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned()
                            .into_bytes()
                    } else {
                        fs::read(&path).unwrap()
                    };
                    out.push((rel, bytes));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    let before = snapshot(&data);
    for path in [
        "/api/usage",
        "/api/usage?skip_cache=true",
        "/api/system/available-models",
        "/api/system/available-models?refresh=true",
        "/api/system/available-tools",
        "/api/timeline",
    ] {
        let resp = browser
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(path)
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
    }
    assert_eq!(before, snapshot(&data), "preview GETs must not write DATA");

    for path in [
        "/api/timeline/read",
        "/api/usage/claude/relogin",
        "/api/usage/openai/relogin",
    ] {
        let resp = browser
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, format!("http://{HOST}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "POST {path}");
    }
    assert_eq!(before, snapshot(&data), "preview POSTs must not write DATA");
}

const ASSETS_A2A_PNG: &[u8] = b"\x89PNG\r\n\x1a\ngolden-png-payload";
const ASSETS_A2A_JPEG: &[u8] = b"\xff\xd8\xffgolden-jpeg-payload";
const ASSETS_A2A_TEXT: &[u8] = b"not an image";
const ASSETS_A2A_BAD_PAYLOAD: &[u8] = b"not-an-image";

fn assets_a2a_response(
    status: axum::http::StatusCode,
    content_type: &'static str,
    body: Vec<u8>,
) -> axum::response::Response {
    (
        status,
        [(axum::http::header::CONTENT_TYPE, content_type)],
        body,
    )
        .into_response()
}

async fn assets_a2a_fixture_server() -> (u16, tokio::task::JoinHandle<()>) {
    use axum::routing::get;
    let huge = {
        let mut body = ASSETS_A2A_PNG.to_vec();
        body.extend(std::iter::repeat_n(b'x', 1024));
        body
    };
    let app = Router::new()
        .route(
            "/png",
            get(|| async {
                assets_a2a_response(
                    axum::http::StatusCode::OK,
                    "image/png",
                    ASSETS_A2A_PNG.to_vec(),
                )
            }),
        )
        .route(
            "/jpeg",
            get(|| async {
                assets_a2a_response(
                    axum::http::StatusCode::OK,
                    "image/jpeg",
                    ASSETS_A2A_JPEG.to_vec(),
                )
            }),
        )
        .route(
            "/redirect",
            get(|| async {
                (
                    axum::http::StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/png")],
                    Vec::<u8>::new(),
                )
                    .into_response()
            }),
        )
        .route(
            "/loop",
            get(|| async {
                (
                    axum::http::StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/loop")],
                    Vec::<u8>::new(),
                )
                    .into_response()
            }),
        )
        .route(
            "/redirect-nolocation",
            get(|| async { (axum::http::StatusCode::FOUND, Vec::<u8>::new()).into_response() }),
        )
        .route(
            "/redirect-private",
            get(|| async {
                (
                    axum::http::StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "https://10.0.0.1/a.png")],
                    Vec::<u8>::new(),
                )
                    .into_response()
            }),
        )
        .route(
            "/redirect-disallowed",
            get(|| async {
                (
                    axum::http::StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "https://8.8.8.8/a.png")],
                    Vec::<u8>::new(),
                )
                    .into_response()
            }),
        )
        .route(
            "/nonimage",
            get(|| async {
                assets_a2a_response(
                    axum::http::StatusCode::OK,
                    "text/plain",
                    ASSETS_A2A_TEXT.to_vec(),
                )
            }),
        )
        .route(
            "/badpayload",
            get(|| async {
                assets_a2a_response(
                    axum::http::StatusCode::OK,
                    "image/png",
                    ASSETS_A2A_BAD_PAYLOAD.to_vec(),
                )
            }),
        )
        .route(
            "/mismatch",
            get(|| async {
                assets_a2a_response(
                    axum::http::StatusCode::OK,
                    "image/png",
                    ASSETS_A2A_JPEG.to_vec(),
                )
            }),
        )
        .route(
            "/huge",
            get(move || {
                let huge = huge.clone();
                async move { assets_a2a_response(axum::http::StatusCode::OK, "image/png", huge) }
            }),
        )
        .route(
            "/upstream404",
            get(|| async {
                assets_a2a_response(
                    axum::http::StatusCode::NOT_FOUND,
                    "text/plain",
                    b"missing".to_vec(),
                )
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                assets_a2a_response(
                    axum::http::StatusCode::OK,
                    "image/png",
                    ASSETS_A2A_PNG.to_vec(),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (port, handle)
}

fn assets_a2a_b64_decode(text: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .unwrap()
}

fn assets_a2a_multipart(desc: &Value) -> Vec<u8> {
    let boundary = desc["boundary"].as_str().unwrap();
    let mut out = Vec::new();
    if desc
        .get("include_file")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        let data = if let Some(text) = desc.get("file_b64").and_then(Value::as_str) {
            assets_a2a_b64_decode(text)
        } else {
            let size = desc["file_size"].as_u64().unwrap() as usize;
            let fill = desc["fill_byte"].as_u64().unwrap() as u8;
            vec![fill; size]
        };
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\n",
                desc["filename"].as_str().unwrap()
            )
            .as_bytes(),
        );
        out.extend_from_slice(
            format!(
                "Content-Type: {}\r\n\r\n",
                desc.get("file_content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream")
            )
            .as_bytes(),
        );
        out.extend_from_slice(&data);
        out.extend_from_slice(b"\r\n");
    }
    if let Some(style) = desc.get("image_style").and_then(Value::as_str) {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(b"Content-Disposition: form-data; name=\"image_style\"\r\n\r\n");
        out.extend_from_slice(style.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    out
}

fn assets_a2a_tree(data: &Path) -> (Vec<String>, Vec<(String, Vec<u8>)>) {
    fn walk(data: &Path, dir: &Path, dirs: &mut Vec<String>, files: &mut Vec<(String, Vec<u8>)>) {
        dirs.push(
            dir.strip_prefix(data)
                .unwrap()
                .to_string_lossy()
                .to_string(),
        );
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(data, &path, dirs, files);
            } else {
                files.push((
                    path.strip_prefix(data)
                        .unwrap()
                        .to_string_lossy()
                        .to_string(),
                    fs::read(&path).unwrap(),
                ));
            }
        }
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    walk(data, &data.join("animas"), &mut dirs, &mut files);
    dirs.sort();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    (dirs, files)
}

fn assets_a2a_replace_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0;
    while i < haystack.len() {
        if !needle.is_empty() && haystack[i..].starts_with(needle) {
            out.extend_from_slice(replacement);
            i += needle.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out
}

#[tokio::test]
async fn golden_web_assets_a2a() {
    let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/web_assets_a2a/golden.json");
    let golden: Value = serde_json::from_str(&fs::read_to_string(&golden_path).unwrap()).unwrap();
    let seed = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/web_assets_a2a/seed/data");
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let (port, server) = assets_a2a_fixture_server().await;
    let frozen_instant = std::time::Instant::now();

    let cases = golden["cases"].as_array().unwrap();
    for case in cases {
        let case_id = case["id"].as_str().unwrap();
        if data.exists() {
            fs::remove_dir_all(&data).unwrap();
        }
        copy_tree(&seed, &data);
        fs::create_dir_all(data.join("shared")).unwrap();
        for prep in case["prepare"].as_array().unwrap() {
            let path = data.join(prep["path"].as_str().unwrap());
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(
                path,
                assets_a2a_b64_decode(prep["body_b64"].as_str().unwrap()),
            )
            .unwrap();
        }

        let app = Arc::new(App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                &(data.clone()),
            )),
            c1b: Default::default(),
            root: data.clone(),
            state: state.clone(),
            people: data::profiles(&data).unwrap(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only: false,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: golden_recorded_now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            media_proxy: crate::web_assets_extra::MediaProxyState::for_tests_allow_local_http()
                .with_clock(Arc::new(move || frozen_instant)),
            voice: Default::default(),
            system: Default::default(),
        });
        let (browser, _private) = web::routers(app, 18500, Router::new());

        let requests = case["requests"].as_array().unwrap();
        let responses = case["responses"].as_array().unwrap();
        assert_eq!(requests.len(), responses.len(), "{case_id}");
        for (index, (req, expected)) in requests.iter().zip(responses).enumerate() {
            let method = req["method"].as_str().unwrap();
            let target = req["target"]
                .as_str()
                .unwrap()
                .replace("<HTTP_PORT>", &port.to_string());
            let xff = req["xff"].as_str().unwrap();
            let mut body = Vec::new();
            let mut builder = Request::builder()
                .method(Method::from_bytes(method.as_bytes()).unwrap())
                .uri(&target)
                .header(header::HOST, HOST)
                .header("x-forwarded-for", xff)
                .header("user-agent", "testclient")
                .header(header::ACCEPT, "*/*");
            if let Some(desc) = req.get("multipart") {
                body = assets_a2a_multipart(desc);
                builder = builder.header(
                    header::CONTENT_TYPE,
                    format!(
                        "multipart/form-data; boundary={}",
                        desc["boundary"].as_str().unwrap()
                    ),
                );
            }
            if !matches!(method, "GET" | "HEAD") {
                builder = builder.header(header::ORIGIN, format!("http://{HOST}"));
            }
            let mut request = builder.body(Body::from(body)).unwrap();
            request.extensions_mut().insert(ConnectInfo(SocketAddr::new(
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                50000,
            )));
            let resp = browser.clone().oneshot(request).await.unwrap();
            let label = format!("{case_id} response {index}");
            assert_eq!(
                resp.status().as_u16(),
                expected["status"].as_u64().unwrap() as u16,
                "{label} status"
            );
            let data_prefix = data.to_string_lossy().to_string();
            for (name, value) in expected["headers"].as_object().unwrap() {
                let header_name = axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap();
                let actual = resp
                    .headers()
                    .get(header_name)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("");
                let actual = actual.replace(&data_prefix, "<DATA>");
                assert_eq!(actual, value.as_str().unwrap(), "{label} header {name}");
            }
            let actual_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let actual_body =
                assets_a2a_replace_bytes(&actual_body, data_prefix.as_bytes(), b"<DATA>");
            let expected_body = assets_a2a_b64_decode(expected["body_b64"].as_str().unwrap());
            assert_eq!(actual_body, expected_body, "{label} body");
        }

        let (actual_dirs, actual_files) = assets_a2a_tree(&data);
        let expected_dirs: Vec<String> = case["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect();
        assert_eq!(actual_dirs, expected_dirs, "{case_id} dirs");
        let expected_files: Vec<(String, Vec<u8>)> = case["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["path"].as_str().unwrap().to_string(),
                    assets_a2a_b64_decode(item["body_b64"].as_str().unwrap()),
                )
            })
            .collect();
        assert_eq!(actual_files, expected_files, "{case_id} files");
    }
    server.abort();
}

fn a2b_normalize_bytes(input: &[u8], data_prefix: &str) -> Vec<u8> {
    let needle = data_prefix.as_bytes();
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if !needle.is_empty() && input[i..].starts_with(needle) {
            out.extend_from_slice(b"<DATA>");
            i += needle.len();
            continue;
        }
        if input[i..].starts_with(b"?v=") && i + 3 < input.len() && input[i + 3].is_ascii_digit() {
            out.extend_from_slice(b"?v=<TS>");
            i += 3;
            while i < input.len() && input[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn a2b_normalize_value(value: &Value, data_prefix: &str) -> Value {
    match value {
        Value::String(text) => {
            let normalized = a2b_normalize_bytes(text.as_bytes(), data_prefix);
            Value::String(String::from_utf8(normalized).unwrap_or_else(|_| text.clone()))
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| a2b_normalize_value(item, data_prefix))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, item) in map {
                out.insert(key.clone(), a2b_normalize_value(item, data_prefix));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn a2b_canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for key in keys {
                out.insert(key.clone(), a2b_canonical(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(a2b_canonical).collect()),
        other => other.clone(),
    }
}

fn a2b_read_worker_calls(path: &Path) -> Vec<Value> {
    let text = fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn a2b_slack_avatars(data: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let directory = data.join("slack-avatars");
    if directory.is_dir() {
        let mut paths: Vec<PathBuf> = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .collect();
        paths.sort();
        for path in paths {
            let rel = path
                .strip_prefix(data)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, fs::read(&path).unwrap());
        }
    }
    out
}

#[tokio::test]
async fn golden_web_assets_a2b() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let golden_path = manifest.join("tests/fixtures/rt/web_assets_a2b/golden.json");
    let golden: Value = serde_json::from_str(&fs::read_to_string(&golden_path).unwrap()).unwrap();
    let seed = manifest.join("tests/fixtures/rt/web_assets_a2b/seed/data");
    let fake_source = manifest.join("tests/fixtures/rt/web_assets_a2b/fake_worker.py");
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let script = base.join("fake_worker.py");
    fs::write(&script, fs::read(&fake_source).unwrap()).unwrap();
    let log_path = PathBuf::from(format!("{}.calls.jsonl", script.to_string_lossy()));
    let worker =
        crate::rt::assets_worker::AssetsWorker::new(crate::rt::assets_worker::AssetsWorkerConfig {
            python: PathBuf::from("/usr/bin/python3"),
            script: Some(script.clone()),
            v1_dir: None,
            data_dir: data.clone(),
            timeout: std::time::Duration::from_secs(20),
            env: BTreeMap::new(),
        });

    let cases = golden["cases"].as_array().unwrap();
    for case in cases {
        let case_id = case["id"].as_str().unwrap();
        if data.exists() {
            fs::remove_dir_all(&data).unwrap();
        }
        copy_tree(&seed, &data);
        fs::create_dir_all(data.join("shared")).unwrap();
        for prep in case["prepare"].as_array().unwrap() {
            let path = data.join(prep["path"].as_str().unwrap());
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(
                path,
                assets_a2a_b64_decode(prep["body_b64"].as_str().unwrap()),
            )
            .unwrap();
        }
        fs::write(&log_path, "").unwrap();

        let app = Arc::new(App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                &(data.clone()),
            )),
            c1b: Default::default(),
            system: Default::default(),
            voice: Default::default(),
            root: data.clone(),
            state: state.clone(),
            people: data::profiles(&data).unwrap(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only: false,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: golden_recorded_now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            media_proxy: crate::web_assets_extra::MediaProxyState::for_tests_allow_local_http()
                .with_assets_worker(worker.clone()),
        });
        let (_, mut event_rx) = app.events.connect();
        let (browser, _private) = web::routers(app, 18500, Router::new());
        let data_prefix = data.to_string_lossy().to_string();

        let requests = case["requests"].as_array().unwrap();
        let responses = case["responses"].as_array().unwrap();
        assert_eq!(requests.len(), responses.len(), "{case_id}");
        for (index, (req, expected)) in requests.iter().zip(responses).enumerate() {
            let method = req["method"].as_str().unwrap();
            let target = req["target"].as_str().unwrap();
            let body = assets_a2a_b64_decode(req["body_b64"].as_str().unwrap());
            let content_type = req["content_type"].as_str().unwrap_or("application/json");
            let mut builder = Request::builder()
                .method(Method::from_bytes(method.as_bytes()).unwrap())
                .uri(target)
                .header(header::HOST, HOST)
                .header(header::USER_AGENT, "testclient")
                .header(header::ACCEPT, "*/*");
            if !matches!(method, "GET" | "HEAD") {
                builder = builder
                    .header(header::ORIGIN, format!("http://{HOST}"))
                    .header(header::CONTENT_TYPE, content_type);
            }
            let mut request = builder.body(Body::from(body)).unwrap();
            request.extensions_mut().insert(ConnectInfo(SocketAddr::new(
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                50000,
            )));
            fs::write(&log_path, "").unwrap();
            let resp = browser.clone().oneshot(request).await.unwrap();
            let label = format!("{case_id} response {index}");
            assert_eq!(
                resp.status().as_u16(),
                expected["status"].as_u64().unwrap() as u16,
                "{label} status"
            );
            for (name, value) in expected["headers"].as_object().unwrap() {
                let header_name = axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap();
                let actual = resp
                    .headers()
                    .get(header_name)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("");
                let actual =
                    String::from_utf8(a2b_normalize_bytes(actual.as_bytes(), &data_prefix))
                        .unwrap_or_else(|_| actual.to_string());
                assert_eq!(actual, value.as_str().unwrap(), "{label} header {name}");
            }
            let actual_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let actual_body = a2b_normalize_bytes(&actual_body, &data_prefix);
            let expected_body = assets_a2a_b64_decode(expected["body_b64"].as_str().unwrap());
            assert_eq!(actual_body, expected_body, "{label} body");

            let expected_events = expected["events"].as_array().unwrap();
            let expected_calls = expected["worker_calls"].as_array().unwrap();
            let mut frames: Vec<Value> = Vec::new();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                while let Ok(frame) = event_rx.try_recv() {
                    let value: Value = serde_json::from_str(&frame).unwrap();
                    frames.push(a2b_normalize_value(&value, &data_prefix));
                }
                let calls_now = a2b_read_worker_calls(&log_path);
                if frames.len() >= expected_events.len() && calls_now.len() >= expected_calls.len()
                {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(frames.len(), expected_events.len(), "{label} event count");
            for (event_index, (actual, expected_event)) in
                frames.iter().zip(expected_events).enumerate()
            {
                let expected_event = a2b_normalize_value(expected_event, &data_prefix);
                assert_eq!(
                    a2b_canonical(actual),
                    a2b_canonical(&expected_event),
                    "{label} event {event_index}"
                );
            }
            let calls: Vec<Value> = a2b_read_worker_calls(&log_path)
                .iter()
                .map(|call| a2b_canonical(&a2b_normalize_value(call, &data_prefix)))
                .collect();
            assert_eq!(
                calls.len(),
                expected_calls.len(),
                "{label} worker call count"
            );
            for (call_index, (actual, expected_call)) in
                calls.iter().zip(expected_calls).enumerate()
            {
                let expected_call =
                    a2b_canonical(&a2b_normalize_value(expected_call, &data_prefix));
                assert_eq!(actual, &expected_call, "{label} worker call {call_index}");
            }
        }

        let (actual_dirs, actual_files) = assets_a2a_tree(&data);
        let expected_dirs: Vec<String> = case["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect();
        assert_eq!(actual_dirs, expected_dirs, "{case_id} dirs");
        let expected_files: Vec<(String, Vec<u8>)> = case["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["path"].as_str().unwrap().to_string(),
                    assets_a2a_b64_decode(item["body_b64"].as_str().unwrap()),
                )
            })
            .collect();
        assert_eq!(actual_files, expected_files, "{case_id} files");
        let actual_slack = a2b_slack_avatars(&data);
        let expected_slack: BTreeMap<String, Vec<u8>> = case["slack_avatars"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(path, body)| (path.clone(), assets_a2a_b64_decode(body.as_str().unwrap())))
            .collect();
        assert_eq!(actual_slack, expected_slack, "{case_id} slack avatars");
    }
}

fn setup_write_exec(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn setup_profiles(base: &Path) -> BTreeMap<String, std::collections::HashMap<String, String>> {
    const CLAUDE_READY: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "claude 1.0"; exit 0; fi
if [ "$1" = "auth" ]; then
  printf '{"loggedIn":true,"subscriptionType":"max","authMethod":"oauth"}\n'
  exit 0
fi
exit 1
"#;
    const CLAUDE_LOGGED_OUT: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "claude 1.0"; exit 0; fi
if [ "$1" = "auth" ]; then
  printf '{"loggedIn":false,"subscriptionType":null,"authMethod":null}\n'
  exit 0
fi
exit 1
"#;
    const CODEX_READY: &str = r#"#!/bin/sh
if [ "$1" = "--help" ]; then echo "codex help"; exit 0; fi
if [ "$1" = "login" ] && [ "$2" = "status" ]; then echo "Logged in using ChatGPT"; exit 0; fi
exit 1
"#;
    const CODEX_NOLOGIN: &str = r#"#!/bin/sh
if [ "$1" = "--help" ]; then echo "codex help"; exit 0; fi
if [ "$1" = "login" ] && [ "$2" = "status" ]; then echo "Not logged in"; exit 1; fi
exit 1
"#;
    const CODEX_DEVICE_OK: &str = r#"#!/bin/sh
if [ "$1" = "--help" ]; then echo "codex help"; exit 0; fi
if [ "$1" = "login" ] && [ "$2" = "status" ]; then echo "Not logged in"; exit 1; fi
if [ "$1" = "login" ] && [ "$2" = "--device-auth" ]; then
  printf 'Open https://auth.openai.com/codex/device in browser\nEnter code: ABCD-EFGHI\n'
  exit 0
fi
exit 1
"#;
    const CODEX_DEVICE_FAIL: &str = r#"#!/bin/sh
if [ "$1" = "--help" ]; then echo "codex help"; exit 0; fi
if [ "$1" = "login" ] && [ "$2" = "status" ]; then echo "Not logged in"; exit 1; fi
if [ "$1" = "login" ] && [ "$2" = "--device-auth" ]; then
  echo "Device login failed"
  exit 1
fi
exit 1
"#;
    const AGENT_READY: &str = "#!/bin/sh\necho \"agent 1.0\"; exit 0\n";
    const GEMINI_READY: &str = "#!/bin/sh\necho \"gemini 1.0\"; exit 0\n";

    fn make(
        base: &Path,
        name: &str,
        scripts: &[(&str, &str)],
        files: &[(&str, &str)],
    ) -> std::collections::HashMap<String, String> {
        let path_bin = base.join("bin").join(name);
        let home = base.join("home").join(name);
        fs::create_dir_all(&path_bin).unwrap();
        fs::create_dir_all(&home).unwrap();
        for (binary, body) in scripts {
            setup_write_exec(&path_bin.join(binary), body);
        }
        for (rel, body) in files {
            let p = home.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        let mut env = std::collections::HashMap::new();
        env.insert("PATH".to_string(), path_bin.to_string_lossy().into_owned());
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env
    }

    let mut out = BTreeMap::new();
    out.insert(
        "all".to_string(),
        make(
            base,
            "all",
            &[
                ("claude", CLAUDE_READY),
                ("codex", CODEX_READY),
                ("agent", AGENT_READY),
                ("gemini", GEMINI_READY),
            ],
            &[
                (".cursor-agent/auth.json", "{\"token\":\"cursor-test\"}"),
                (
                    ".gemini/oauth_creds.json",
                    "{\"access_token\":\"gemini-test\"}",
                ),
            ],
        ),
    );
    out.insert("none".to_string(), make(base, "none", &[], &[]));
    out.insert(
        "claude_logged_out".to_string(),
        make(
            base,
            "claude_logged_out",
            &[("claude", CLAUDE_LOGGED_OUT)],
            &[],
        ),
    );
    out.insert(
        "codex_nologin".to_string(),
        make(base, "codex_nologin", &[("codex", CODEX_NOLOGIN)], &[]),
    );
    out.insert(
        "cursor_unauth".to_string(),
        make(base, "cursor_unauth", &[("agent", AGENT_READY)], &[]),
    );
    out.insert(
        "gemini_unauth".to_string(),
        make(base, "gemini_unauth", &[("gemini", GEMINI_READY)], &[]),
    );
    out.insert(
        "device_ok".to_string(),
        make(base, "device_ok", &[("codex", CODEX_DEVICE_OK)], &[]),
    );
    out.insert(
        "device_fail".to_string(),
        make(base, "device_fail", &[("codex", CODEX_DEVICE_FAIL)], &[]),
    );
    out
}

async fn spawn_setup_provider_server() -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let mut lines = req.split("\r\n");
                let first = lines.next().unwrap_or("");
                let raw_path = first.split_whitespace().nth(1).unwrap_or("/");
                let path = raw_path.split('?').next().unwrap_or(raw_path);
                let query = raw_path.split_once('?').map(|(_, q)| q).unwrap_or("");
                let mut headers = std::collections::HashMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let key = match path {
                    "/anthropic" => headers.get("x-api-key").cloned().unwrap_or_default(),
                    "/openai" => headers
                        .get("authorization")
                        .and_then(|v| v.strip_prefix("Bearer "))
                        .unwrap_or("")
                        .to_string(),
                    "/google" => query
                        .split('&')
                        .find_map(|p| p.strip_prefix("key="))
                        .unwrap_or("")
                        .to_string(),
                    _ => String::new(),
                };
                let status = if key == "slow" {
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                    200
                } else if key == "err" {
                    500
                } else if key == "bad" {
                    if path == "/google" { 400 } else { 401 }
                } else if key == "good" {
                    200
                } else {
                    404
                };
                let body = "{\"ok\":true}";
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (base, handle)
}

fn setup_app(
    static_dir: &Path,
    version: &str,
    data: &Path,
    state_name: &str,
    profile_env: std::collections::HashMap<String, String>,
    setup_complete: bool,
    provider_base: &str,
) -> Arc<App> {
    let state = data.parent().unwrap().join(format!("state-{state_name}"));
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    Arc::new(App {
        setup: crate::web_setup::SetupState::for_test(
            setup_complete,
            profile_env,
            format!("{provider_base}/anthropic"),
            format!("{provider_base}/openai"),
            format!("{provider_base}/google"),
            std::time::Duration::from_millis(150),
        ),
        cli: None,
        media_proxy: Default::default(),
        c1b: Default::default(),
        system: Default::default(),
        root: data.to_path_buf(),
        state,
        people: BTreeMap::new(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only: false,
        chat: Default::default(),
        events: Default::default(),
        now: chrono::Utc::now,
        static_config: crate::web::StaticConfig::new(
            static_dir.to_path_buf(),
            version.to_string(),
            String::new(),
        ),
        startup: Default::default(),
        voice: Default::default(),
    })
}

fn setup_request(case: &Value) -> Request<Body> {
    let method = Method::from_bytes(case["method"].as_str().unwrap().as_bytes()).unwrap();
    let uri = case["target"].as_str().unwrap();
    let mut b = Request::builder()
        .method(method.clone())
        .uri(uri)
        .header(header::HOST, HOST);
    if !matches!(method, Method::GET | Method::HEAD) {
        b = b.header(header::ORIGIN, format!("http://{HOST}"));
    }
    if let Some(headers) = case.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in headers {
            b = b.header(k.as_str(), v.as_str().unwrap());
        }
    }
    let body = if let Some(j) = case.get("request_json") {
        b = b.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(j).unwrap())
    } else {
        Body::empty()
    };
    b.body(body).unwrap()
}

#[tokio::test]
async fn golden_web_setup() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_setup");
    let static_dir = base.join("static");
    copy_tree(&fixture.join("static"), &static_dir);
    let golden: Value =
        serde_json::from_str(&fs::read_to_string(fixture.join("golden.json")).unwrap()).unwrap();
    let version = golden["version"].as_str().unwrap().to_string();
    let cases = golden["cases"].as_array().unwrap();
    let profiles = setup_profiles(&base);
    let (provider_base, server_handle) = spawn_setup_provider_server().await;

    let mut complete_app: Option<Arc<App>> = None;
    let mut gate_app: Option<Arc<App>> = None;
    let mut checked = 0usize;
    let created_at = regex::Regex::new(r#""created_at": "[^"]*""#).unwrap();

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let profile = case["env_profile"].as_str().unwrap();
        let env = profiles.get(profile).unwrap().clone();

        let (data, app) = if id.starts_with("complete-") {
            let data = base.join("data-complete");
            if complete_app.is_none() {
                copy_tree(&fixture.join("data"), &data);
                let app = setup_app(
                    &static_dir,
                    &version,
                    &data,
                    "complete",
                    env.clone(),
                    false,
                    &provider_base,
                );
                complete_app = Some(app);
            }
            (data, complete_app.clone().unwrap())
        } else if id.starts_with("gate-") {
            let data = base.join("data-gate");
            if gate_app.is_none() {
                copy_tree(&fixture.join("data"), &data);
                let app = setup_app(
                    &static_dir,
                    &version,
                    &data,
                    "gate",
                    env.clone(),
                    false,
                    &provider_base,
                );
                gate_app = Some(app);
            }
            (data, gate_app.clone().unwrap())
        } else {
            let data = base.join(format!("data-{id}"));
            copy_tree(&fixture.join("data"), &data);
            let app = setup_app(&static_dir, &version, &data, id, env, false, &provider_base);
            (data, app)
        };

        let (router, _private) = web::routers(app.clone(), 18500, Router::new());
        let resp = router.oneshot(setup_request(case)).await.unwrap();
        assert_eq!(
            resp.status().as_u16(),
            case["status"].as_u64().unwrap() as u16,
            "status {id}"
        );
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            content_type,
            case["content_type"].as_str().unwrap(),
            "content_type {id}"
        );
        let cache_control = resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            cache_control,
            case["cache_control"].as_str().unwrap(),
            "cache_control {id}"
        );
        let location = resp
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            location,
            case["location"].as_str().unwrap(),
            "location {id}"
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        if case["content_type"]
            .as_str()
            .unwrap()
            .starts_with("application/json")
        {
            let actual: Value = serde_json::from_slice(&body).unwrap();
            let actual = canonicalize_value(actual);
            let expected = canonicalize_value(case["json"].clone());
            assert_eq!(actual, expected, "json {id}");
        } else if let Some(expected) = case.get("body_b64").and_then(|v| v.as_str()) {
            let actual = base64::engine::general_purpose::STANDARD.encode(&body);
            assert_eq!(actual, expected, "body {id}");
        }

        if let Some(files) = case.get("files").and_then(|v| v.as_object()) {
            for (rel, expected) in files {
                let p = data.join(rel);
                assert!(p.is_file(), "missing file {rel} {id}");
                let raw = fs::read_to_string(&p).unwrap();
                let raw = raw.replace(base.to_string_lossy().as_ref(), "<WORK>");
                let actual = created_at.replace_all(&raw, "\"created_at\": \"<CREATED_AT>\"");
                assert_eq!(
                    actual.as_ref(),
                    expected.as_str().unwrap(),
                    "file {rel} {id}"
                );
            }
        }
        if id == "complete-ok" {
            assert!(app.setup.is_complete(), "complete flips setup state");
        }
        checked += 1;
    }
    server_handle.abort();
    assert_eq!(checked, cases.len());
}

/// v1's anima list, detail, summary and org chart take each anima's status from
/// `supervisor.get_process_status(name)`. In the runtime that is the installed hook (the
/// running set); without one (the preview) every enabled anima stays `not_found`.
#[tokio::test]
async fn anima_views_take_the_runtime_process_status() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web/seed/data"),
        &data,
    );
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let data = data.canonicalize().unwrap();
    let make_app = || {
        Arc::new(App {
            setup: crate::web_setup::SetupState::new(true),
            root: data.clone(),
            state: state.clone(),
            people: BTreeMap::new(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only: false,
            now: chrono::Utc::now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            c1b: Default::default(),
            media_proxy: Default::default(),
            system: Default::default(),
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            voice: Default::default(),
        })
    };
    async fn get_json(app: Shared, uri: &str) -> Value {
        let router = Router::new()
            .merge(crate::api::routes())
            .merge(crate::views::routes())
            .with_state(app);
        let resp = router
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }
    fn chart_status(chart: &Value, name: &str) -> Option<Value> {
        chart["flat"].get(name).map(|node| node["status"].clone())
    }

    // Preview: no hook, so v1's `not_found` entry with null process fields.
    let preview = make_app();
    let list = get_json(preview.clone(), "/api/animas").await;
    let alice = list
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "alice")
        .unwrap();
    assert_eq!(alice["status"], "not_found");
    assert_eq!(alice["pid"], Value::Null);
    assert_eq!(alice["subprocesses"], json!([]));
    let detail = get_json(preview.clone(), "/api/animas/alice").await;
    assert_eq!(detail["status"]["status"], "not_found");
    let summary = get_json(preview.clone(), "/api/animas/alice/summary").await;
    assert_eq!(summary["status"]["status"], "not_found");
    assert_eq!(summary["status"]["active_label"], Value::Null);
    let chart = get_json(preview, "/api/org/chart").await;
    assert_eq!(
        chart_status(&chart, "alice"),
        Some(json!("not_found")),
        "{chart}"
    );

    // Runtime: the hook answers `running` for alice and `not_found` for the others.
    let runtime = make_app();
    let hook_data = data.clone();
    assert!(runtime.chat.install_process_status(Arc::new(move |name| {
        if name == "alice" {
            json!({
                "status": "running",
                "pid": 4242,
                "process_count": 1,
                "subprocesses": [],
                "uptime_sec": 12.5,
                "last_busy_since": null,
                "bootstrapping": false,
                "bootstrap_state": {"state": "completed"},
                "needs_bootstrap": false,
                "needs_user_input": false,
                "needs_repair": false,
                "needs_background_bootstrap": false,
            })
        } else {
            crate::api::process_status(&hook_data.join("animas").join(name))
        }
    })));
    let list = get_json(runtime.clone(), "/api/animas").await;
    let by_name = |name: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .cloned()
            .unwrap()
    };
    let alice = by_name("alice");
    assert_eq!(alice["status"], "running");
    assert_eq!(alice["pid"], 4242);
    assert_eq!(alice["process_count"], 1);
    assert_eq!(alice["uptime_sec"], 12.5);
    assert_eq!(alice["bootstrap_state"], json!({"state": "completed"}));
    assert_eq!(by_name("bob")["status"], "not_found");
    let detail = get_json(runtime.clone(), "/api/animas/alice").await;
    assert_eq!(detail["status"]["status"], "running");
    assert_eq!(detail["status"]["pid"], 4242);
    let summary = get_json(runtime.clone(), "/api/animas/alice/summary").await;
    assert_eq!(summary["status"]["status"], "running");
    assert_eq!(summary["status"]["bootstrapping"], false);
    let chart = get_json(runtime, "/api/org/chart").await;
    assert_eq!(
        chart_status(&chart, "alice"),
        Some(json!("running")),
        "{chart}"
    );
    assert_eq!(
        chart_status(&chart, "bob"),
        Some(json!("not_found")),
        "{chart}"
    );
}
