//! v1 `server/routes/sessions.py` routes the UI uses that were missing: recording a finished
//! voice call in the conversation history (and, from WP SC part b, the notification reply).

use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use std::sync::Arc;

use crate::Shared;
use crate::auth::RequestUser;
use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::comms::interactive::{
    NotificationReplyInput, deliver_notification_reply, resolve_callback_text_reply,
};
use crate::rt::prompt_inputs::activity::ActivityReader;
use crate::rt::slack::notification::notification_context;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route(
            "/api/animas/{name}/conversation/calls",
            post(record_voice_call),
        )
        .route(
            "/api/animas/{name}/notifications/reply",
            post(reply_to_notification),
        )
}

fn app_clock(a: &Shared) -> Clock {
    let now_fn = a.now;
    let offset = crate::rt::state::app_offset();
    Arc::new(move || now_fn().with_timezone(&offset))
}

fn detail(code: StatusCode, text: impl Into<String>) -> Response {
    (code, Json(json!({"detail": text.into()}))).into_response()
}

fn bad(text: impl Into<String>) -> Response {
    detail(StatusCode::BAD_REQUEST, text)
}

/// The validated voice call (v1 sessions.py `record_voice_call` after its checks).
#[derive(Debug, PartialEq)]
pub(crate) struct VoiceCall {
    pub thread_id: String,
    pub started_at: String,
    pub duration_seconds: i64,
    pub summary: String,
    pub transcript: Vec<(String, String)>,
}

/// v1's payload checks, in v1's order, with its 400 texts. `Err` is the whole answer: an
/// unhashable `speaker` (list or object) makes v1's `in {...}` raise, which FastAPI answers
/// with its plain 500.
pub(crate) fn validate_voice_call(payload: &Map<String, Value>) -> Result<VoiceCall, Response> {
    let thread_id = crate::runtime_chat::v1_thread_id(payload.get("thread_id")).map_err(bad)?;

    // `duration_seconds`: a number but not a bool; finite; int() truncates; clamp 0..=86400.
    let numeric = match payload.get("duration_seconds") {
        None => 0.0,
        Some(Value::Number(n)) => n
            .as_f64()
            .ok_or_else(|| bad("duration_seconds must be finite"))?,
        Some(_) => return Err(bad("duration_seconds must be a number")),
    };
    if !numeric.is_finite() {
        return Err(bad("duration_seconds must be finite"));
    }
    let duration_seconds = numeric.trunc().clamp(0.0, 86_400.0) as i64;

    let started_at_msg = "started_at must be an ISO timestamp";
    let started_at = match payload.get("started_at") {
        None => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err(bad(started_at_msg)),
    };
    if started_at.chars().count() > 64 {
        return Err(bad(started_at_msg));
    }
    // v1 replaces "Z" with "+00:00" before `datetime.fromisoformat`; the helper does the same.
    let utc = chrono::FixedOffset::east_opt(0).expect("utc offset");
    if crate::rt::prompt_inputs::fsutil::parse_python_datetime(&started_at, utc).is_err() {
        return Err(bad(started_at_msg));
    }

    let summary = match payload.get("summary") {
        None => String::new(),
        Some(Value::String(text)) => text.chars().take(60).collect(),
        Some(_) => return Err(bad("summary must be a string")),
    };

    let lines_msg = "transcript must contain at most 500 lines";
    let raw_transcript = match payload.get("transcript") {
        None => Vec::new(),
        Some(Value::Array(items)) if items.len() <= 500 => items.clone(),
        Some(_) => return Err(bad(lines_msg)),
    };
    let mut transcript = Vec::with_capacity(raw_transcript.len());
    let mut total_chars = 0usize;
    for line in &raw_transcript {
        let Value::Object(obj) = line else {
            return Err(bad("transcript lines need a valid speaker"));
        };
        let speaker = match obj.get("speaker") {
            Some(Value::String(s)) if s == "user" || s == "assistant" => s.clone(),
            Some(Value::Array(_)) | Some(Value::Object(_)) => {
                return Err(crate::web_conversation_ops::unhandled());
            }
            _ => return Err(bad("transcript lines need a valid speaker")),
        };
        let text = match obj.get("text") {
            None => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => return Err(bad("transcript line text must be a string")),
        };
        total_chars += text.chars().count();
        if total_chars > 100_000 {
            return Err(bad("transcript is too long"));
        }
        transcript.push((speaker, text));
    }

    Ok(VoiceCall {
        thread_id,
        started_at,
        duration_seconds,
        summary,
        transcript,
    })
}

/// v1 `ActivityLogger.log("voice_call", ...)` fields for a validated call.
pub(crate) fn voice_call_fields(call: &VoiceCall) -> ActivityFields {
    let transcript: Vec<Value> = call
        .transcript
        .iter()
        .map(|(speaker, text)| json!({"speaker": speaker, "text": text}))
        .collect();
    let mut meta = Map::new();
    meta.insert("thread_id".into(), Value::String(call.thread_id.clone()));
    meta.insert("started_at".into(), Value::String(call.started_at.clone()));
    meta.insert("duration_seconds".into(), json!(call.duration_seconds));
    meta.insert("transcript".into(), Value::Array(transcript));
    ActivityFields {
        content: call.summary.clone(),
        summary: call.summary.clone(),
        channel: "chat".into(),
        origin: "human".into(),
        meta,
        ..ActivityFields::default()
    }
}

/// `POST /api/animas/{name}/conversation/calls` (v1 sessions.py 821-891).
async fn record_voice_call(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    if crate::web::has_encoded_slash(&[&name]) {
        return crate::web::route_not_found().into_response();
    }
    // FastAPI reads and checks the `dict[str, Any]` body before the handler runs.
    let payload = match crate::auth_write::parse_dict_body(req).await {
        Ok(payload) => payload,
        Err(resp) => return resp,
    };
    if name.is_empty() || name.starts_with('.') || name.contains('/') || name.contains("..") {
        return bad("Invalid Anima name");
    }
    let anima_dir = crate::rt::paths::animas_dir_in(&a.root).join(&name);
    let exists = {
        let dir = anima_dir.clone();
        tokio::task::spawn_blocking(move || dir.exists())
            .await
            .unwrap_or(false)
    };
    if !exists {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    let call = match validate_voice_call(&payload) {
        Ok(call) => call,
        Err(resp) => return resp,
    };
    let fields = voice_call_fields(&call);
    let clock = app_clock(&a);
    let logged = tokio::task::spawn_blocking(move || {
        ActivityLogger::with_clock_arc(&anima_dir, clock).log("voice_call", fields)
    })
    .await;
    match logged {
        Ok(Ok(entry)) => Json(json!({"ok": true, "ts": entry.ts})).into_response(),
        _ => crate::web_conversation_ops::unhandled(),
    }
}

fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        _ => String::new(),
    }
}

/// `POST /api/animas/{name}/notifications/reply` (v1 sessions.py 762-819).
async fn reply_to_notification(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<Extension<RequestUser>>,
    req: Request,
) -> Response {
    if crate::web::has_encoded_slash(&[&name]) {
        return crate::web::route_not_found().into_response();
    }
    let (notification_id, raw_text) =
        match crate::auth_write::parse_notification_reply_body(req).await {
            Ok(body) => body,
            Err(resp) => return resp,
        };
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return bad("Invalid Anima name");
    }
    let anima_dir = crate::rt::paths::animas_dir_in(&a.root).join(&name);
    let exists = {
        let dir = anima_dir.clone();
        tokio::task::spawn_blocking(move || dir.is_dir())
            .await
            .unwrap_or(false)
    };
    if !exists {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }

    let clock = app_clock(&a);
    let root = a.root.clone();
    let lookup_id = notification_id.clone();
    let lookup_dir = anima_dir;
    let lookup_clock = clock.clone();
    let found = tokio::task::spawn_blocking(move || {
        let now = lookup_clock();
        ActivityReader::with_data_dir(&lookup_dir, &root, now).find_notification(&lookup_id)
    })
    .await;
    let notification = match found {
        Ok(Some(notification)) => notification,
        Ok(None) => {
            return detail(StatusCode::NOT_FOUND, "Notification not found");
        }
        Err(_) => return crate::web::internal_error().into_response(),
    };

    let text = raw_text.trim().to_string();
    if text.is_empty() {
        return bad("Reply text is required");
    }
    let actor = user
        .and_then(|Extension(u)| {
            if u.username.is_empty() {
                None
            } else {
                Some(u.username)
            }
        })
        .unwrap_or_else(|| "human".to_string());
    let callback_id = py_str_or_empty(notification.get("callback_id"));
    let notification_key = py_str_or_empty(notification.get("notification_key"));

    if resolve_callback_text_reply(&a.root, &callback_id, &text, &actor, clock.clone()).await {
        return Json(json!({
            "status": "resolved",
            "notification_id": notification_id,
            "replied": true,
        }))
        .into_response();
    }

    let parts: Vec<String> = ["subject", "content"]
        .into_iter()
        .map(|key| py_str_or_empty(notification.get(key)))
        .filter(|part| !part.is_empty())
        .collect();
    let notification_text = parts.join("\n");
    let thread_context = notification_context(&name, &notification_text);
    let shared_dir = a.root.join("shared");
    let delivered = deliver_notification_reply(
        NotificationReplyInput {
            target: &name,
            text: &text,
            shared_dir: &shared_dir,
            data_dir: &a.root,
            actor: &actor,
            source: "web",
            source_message_id: &notification_id,
            external_user_id: &actor,
            external_channel_id: "web",
            external_thread_ts: &notification_id,
            thread_context: &thread_context,
            notification_id: &notification_id,
            callback_id: &callback_id,
            notification_key: &notification_key,
        },
        clock,
    )
    .await;
    if !delivered {
        return bad("Reply could not be delivered");
    }
    Json(json!({
        "status": "ok",
        "notification_id": notification_id,
        "replied": true,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    fn payload(v: Value) -> Map<String, Value> {
        v.as_object().expect("object").clone()
    }

    async fn status_and_detail(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn validation_follows_v1_order_and_texts() {
        let cases = [
            (
                json!({"thread_id": "a/b"}),
                400,
                "Invalid thread_id: 'a/b'. Must be 1-36 alphanumeric, underscore, or hyphen characters.",
            ),
            (
                json!({"started_at": "2026-12-21T10:00:00Z", "duration_seconds": true}),
                400,
                "duration_seconds must be a number",
            ),
            (
                json!({"duration_seconds": "5"}),
                400,
                "duration_seconds must be a number",
            ),
            (
                json!({"duration_seconds": 5}),
                400,
                "started_at must be an ISO timestamp",
            ),
            (
                json!({"started_at": 5}),
                400,
                "started_at must be an ISO timestamp",
            ),
            (
                json!({"started_at": "x".repeat(65)}),
                400,
                "started_at must be an ISO timestamp",
            ),
            (
                json!({"started_at": "2026-12-21", "summary": 1}),
                400,
                "summary must be a string",
            ),
            (
                json!({"started_at": "2026-12-21", "transcript": {}}),
                400,
                "transcript must contain at most 500 lines",
            ),
            (
                json!({"started_at": "2026-12-21", "transcript": vec![json!({"speaker": "user"}); 501]}),
                400,
                "transcript must contain at most 500 lines",
            ),
            (
                json!({"started_at": "2026-12-21", "transcript": [1]}),
                400,
                "transcript lines need a valid speaker",
            ),
            (
                json!({"started_at": "2026-12-21", "transcript": [{"speaker": "bot"}]}),
                400,
                "transcript lines need a valid speaker",
            ),
            (
                json!({"started_at": "2026-12-21", "transcript": [{"speaker": "user", "text": 1}]}),
                400,
                "transcript line text must be a string",
            ),
            (
                json!({"started_at": "2026-12-21", "transcript": [{"speaker": "user", "text": "あ".repeat(100_001)}]}),
                400,
                "transcript is too long",
            ),
            (
                json!({"started_at": "2026-12-21", "transcript": [{"speaker": ["user"]}]}),
                500,
                "Internal Server Error",
            ),
        ];
        for (body, status, text) in cases {
            let resp = validate_voice_call(&payload(body.clone())).expect_err("invalid");
            let (got_status, got_body) = status_and_detail(resp).await;
            assert_eq!(got_status.as_u16(), status, "{body}");
            assert!(got_body.contains(text), "{body}: {got_body}");
        }
    }

    #[test]
    fn valid_call_is_clamped_trimmed_and_logged_like_v1() {
        let call = validate_voice_call(&payload(json!({
            "thread_id": "  t-1 ",
            "duration_seconds": 90000.9,
            "started_at": "2026-12-21T10:00:00Z",
            "summary": "あ".repeat(70),
            "transcript": [{"speaker": "user", "text": "hi"}, {"speaker": "assistant"}],
        })))
        .expect("valid");
        assert_eq!(call.thread_id, "t-1");
        assert_eq!(call.duration_seconds, 86_400);
        assert_eq!(call.summary.chars().count(), 60);
        assert_eq!(
            call.transcript,
            vec![
                ("user".to_string(), "hi".to_string()),
                ("assistant".to_string(), String::new())
            ]
        );
        let negative = validate_voice_call(&payload(json!({
            "duration_seconds": -3.7, "started_at": "2026-12-21"
        })))
        .expect("valid");
        assert_eq!(negative.duration_seconds, 0);
        assert_eq!(negative.thread_id, "default");

        let fields = voice_call_fields(&call);
        assert_eq!(fields.channel, "chat");
        assert_eq!(fields.origin, "human");
        let keys: Vec<&str> = fields.meta.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            ["thread_id", "started_at", "duration_seconds", "transcript"]
        );
    }

    fn fixed_now_utc() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-12-21T10:00:00+09:00")
            .expect("rfc3339")
            .with_timezone(&chrono::Utc)
    }

    fn test_app(data: &std::path::Path, state: &std::path::Path) -> Shared {
        std::sync::Arc::new(crate::App {
            c1b: Default::default(),
            system: Default::default(),
            voice: Default::default(),
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(data)),
            root: data.to_path_buf(),
            state: state.to_path_buf(),
            people: Default::default(),
            db: std::sync::Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
            auto: Vec::new(),
            internal_auth: std::sync::Arc::new(
                crate::rt::internal_auth::InternalAuth::from_secret([0; 32]),
            ),
            read_only: false,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: fixed_now_utc,
            static_config: Default::default(),
            startup: Default::default(),
            media_proxy: Default::default(),
        })
    }

    fn copy_tree(src: &std::path::Path, dst: &std::path::Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let from = entry.path();
            let to = dst.join(entry.file_name());
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                copy_tree(&from, &to);
            } else {
                std::fs::copy(&from, &to).unwrap();
            }
        }
    }

    fn snapshot_files(root: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        fn walk(
            root: &std::path::Path,
            dir: &std::path::Path,
            out: &mut std::collections::BTreeMap<String, Vec<u8>>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let file_type = entry.file_type().unwrap();
                if file_type.is_dir() {
                    walk(root, &path, out);
                } else if file_type.is_file() {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.insert(rel, std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    fn normalize_golden_text(text: &str, data: &std::path::Path) -> String {
        let text = text.replace(&data.to_string_lossy().to_string(), "<DATA>");
        let ts_spaced = regex::Regex::new(r#""ts": "[^"]*""#).unwrap();
        let text = ts_spaced.replace_all(&text, r#""ts": "<TS>""#);
        let ts_compact = regex::Regex::new(r#""ts":"[^"]*""#).unwrap();
        let text = ts_compact.replace_all(&text, r#""ts":"<TS>""#);
        let timestamp = regex::Regex::new(r#""timestamp": "[^"]*""#).unwrap();
        let text = timestamp.replace_all(&text, r#""timestamp": "<TS>""#);
        let resolved = regex::Regex::new(r#""resolved_at": "[^"]*""#).unwrap();
        let text = resolved.replace_all(&text, r#""resolved_at": "<TS>""#);
        let timeline = regex::Regex::new(r"tl_([0-9a-f]{16})").unwrap();
        let text = timeline
            .replace_all(&text, |caps: &regex::Captures| {
                if &caps[1] == "1111111111111111" {
                    caps[0].to_string()
                } else {
                    "tl_<HEX>".to_string()
                }
            })
            .into_owned();
        let msg_id = regex::Regex::new(r"\d{8}_\d{6}_\d{6}").unwrap();
        let text = msg_id.replace_all(&text, "<MSG_ID>");
        let uuid = regex::Regex::new(r"[0-9a-f]{32}").unwrap();
        uuid.replace_all(&text, "<UUID>").into_owned()
    }

    fn normalize_golden_path(rel: &str) -> String {
        let live_event = regex::Regex::new(r"ta_[0-9a-f]{8}\.json").unwrap();
        let rel = live_event.replace_all(rel, "ta_<HEX>.json");
        let msg_id = regex::Regex::new(r"\d{8}_\d{6}_\d{6}\.json").unwrap();
        let rel = msg_id.replace_all(&rel, "<MSG_ID>.json");
        format!("<DATA>/{rel}")
    }

    fn changed_golden_files(
        before: &std::collections::BTreeMap<String, Vec<u8>>,
        after: &std::collections::BTreeMap<String, Vec<u8>>,
        data: &std::path::Path,
    ) -> std::collections::BTreeMap<String, String> {
        let mut out = std::collections::BTreeMap::new();
        for (rel, bytes) in after {
            if before.get(rel) == Some(bytes) {
                continue;
            }
            let text = String::from_utf8_lossy(bytes);
            out.insert(
                normalize_golden_path(rel),
                normalize_golden_text(&text, data),
            );
        }
        out
    }

    async fn send_request(
        app: &Shared,
        method: &str,
        path: &str,
        body: &str,
        username: Option<&str>,
    ) -> (StatusCode, String, String) {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(axum::http::header::HOST, "127.0.0.1:18500")
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        if let Some(username) = username {
            builder = builder.extension(RequestUser {
                username: username.to_string(),
                display_name: "Owner User".to_string(),
                bio: "bio".to_string(),
                role: "owner".to_string(),
                has_password: false,
                auth_via: "localhost".to_string(),
            });
        }
        let request = builder
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let response = routes()
            .with_state(app.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            String::from_utf8_lossy(&bytes).into_owned(),
            content_type,
        )
    }

    fn seed_for_unit_test(tmp: &tempfile::TempDir) -> std::path::PathBuf {
        let seed = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/web_sesschat/seed/data");
        let data = tmp.path().join("data");
        copy_tree(&seed, &data);
        // Use unit-specific ids so this test never shares the process-wide external
        // dedupe cache with the golden replay or another test.
        std::fs::write(
            data.join("animas/sakura/activity_log/2026-12-21.jsonl"),
            concat!(
                r#"{"ts": "2026-12-21T09:00:00+09:00", "type": "human_notify", "content": "Unit body.", "via": "call_human", "meta": {"subject": "Unit subject", "notification_id": "unit-ok", "notification_key": "unit-key"}}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            data.join("animas/alice/activity_log/2026-12-21.jsonl"),
            concat!(
                r#"{"ts": "2026-12-21T09:10:00+09:00", "type": "human_notify", "content": "Pick one.", "via": "call_human", "meta": {"subject": "Unit approval", "notification_id": "unit-cb", "callback_id": "unit-callback"}}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            data.join("animas/dora/activity_log/2026-12-21.jsonl"),
            concat!(
                r#"{"ts": "2026-12-21T09:20:00+09:00", "type": "human_notify", "content": "Cannot deliver.", "via": "call_human", "meta": {"subject": "Unit failure", "notification_id": "unit-fail"}}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::create_dir_all(data.join("animas/bob/activity_log")).unwrap();
        std::fs::write(
            data.join("animas/bob/activity_log/2026-12-21.jsonl"),
            concat!(
                r#"{"ts": "2026-12-21T09:30:00+09:00", "type": "human_notify", "content": "Anon body.", "via": "call_human", "meta": {"subject": "Anon subject", "notification_id": "unit-anon"}}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(
            data.join("run/interaction_map.json"),
            concat!(
                "{\n",
                "  \"entries\": {\n",
                "    \"unit-callback\": {\n",
                "      \"resolved\": false,\n",
                "      \"request\": {\n",
                "        \"callback_id\": \"unit-callback\",\n",
                "        \"anima_name\": \"alice\",\n",
                "        \"category\": \"approval\",\n",
                "        \"options\": [\"approve\", \"reject\", \"comment\"],\n",
                "        \"allowed_users\": {},\n",
                "        \"metadata\": {},\n",
                "        \"created_at\": \"2026-12-20T10:00:00+00:00\",\n",
                "        \"approval_token\": \"tok-unit\",\n",
                "        \"message_ts\": {}\n",
                "      },\n",
                "      \"result\": null\n",
                "    }\n",
                "  }\n",
                "}"
            ),
        )
        .unwrap();
        data
    }

    #[tokio::test]
    async fn reply_answers_match_v1_on_temp_data() {
        let tmp = tempfile::tempdir().unwrap();
        let data = seed_for_unit_test(&tmp);
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let app = test_app(&data, &state);

        // resolved (callback text reply)
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/alice/notifications/reply",
            r#"{"notification_id":"unit-cb","text":" 2 "}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            r#"{"status":"resolved","notification_id":"unit-cb","replied":true}"#
        );
        let map: Value = serde_json::from_str(
            &std::fs::read_to_string(data.join("run/interaction_map.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(map["entries"]["unit-callback"]["resolved"], true);
        assert_eq!(
            map["entries"]["unit-callback"]["result"]["decision"],
            "reject"
        );

        // ok (delivered): inbox message and activity raw text
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/sakura/notifications/reply",
            r#"{"notification_id":"unit-ok","text":"  Thanks for the update  "}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            r#"{"status":"ok","notification_id":"unit-ok","replied":true}"#
        );
        let inbox_file = data.join("shared/inbox/sakura/20261221_100000_000000.json");
        let inbox = std::fs::read_to_string(&inbox_file).unwrap();
        let expected_inbox = concat!(
            "{\n",
            "  \"id\": \"20261221_100000_000000\",\n",
            "  \"thread_id\": \"20261221_100000_000000\",\n",
            "  \"reply_to\": \"\",\n",
            "  \"from_person\": \"web:owner\",\n",
            "  \"to_person\": \"sakura\",\n",
            "  \"type\": \"message\",\n",
            "  \"content\": \"[Thread context — this is a reply to a call_human notification]\\n  sakura: Unit subject Unit body.\\n[/Thread context]\\n\\nThanks for the update\",\n",
            "  \"attachments\": [],\n",
            "  \"intent\": \"question\",\n",
            "  \"timestamp\": \"2026-12-21T10:00:00+09:00\",\n",
            "  \"source\": \"web\",\n",
            "  \"source_message_id\": \"unit-ok\",\n",
            "  \"external_user_id\": \"owner\",\n",
            "  \"external_channel_id\": \"web\",\n",
            "  \"external_thread_ts\": \"unit-ok\",\n",
            "  \"origin_chain\": [\n",
            "    \"external_platform\"\n",
            "  ],\n",
            "  \"meta\": {}\n",
            "}"
        );
        assert_eq!(inbox, expected_inbox);
        let activity =
            std::fs::read_to_string(data.join("animas/sakura/activity_log/2026-12-21.jsonl"))
                .unwrap();
        let last = activity.lines().last().unwrap();
        assert!(last.contains(r#""type": "human_reply", "content": "Thanks for the update""#));
        assert!(last.contains(r#""via": "web""#));

        // Actor fallback is human when RequestUser is absent.
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/bob/notifications/reply",
            r#"{"notification_id":"unit-anon","text":"hello"}"#,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            r#"{"status":"ok","notification_id":"unit-anon","replied":true}"#
        );
        let bob_inbox =
            std::fs::read_to_string(data.join("shared/inbox/bob/20261221_100000_000000.json"))
                .unwrap();
        assert!(bob_inbox.contains(r#""from_person": "web:human""#));
        let bob_activity =
            std::fs::read_to_string(data.join("animas/bob/activity_log/2026-12-21.jsonl")).unwrap();
        assert!(
            bob_activity
                .lines()
                .last()
                .unwrap()
                .contains(r#""from": "human""#)
        );

        // 400 "Reply could not be delivered" (shared/inbox/dora is a regular file).
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/dora/notifications/reply",
            r#"{"notification_id":"unit-fail","text":"hello"}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, r#"{"detail":"Reply could not be delivered"}"#);

        // 404 notification and 404 anima.
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/bob/notifications/reply",
            r#"{"notification_id":"unit-missing","text":"hello"}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, r#"{"detail":"Notification not found"}"#);
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/ghost/notifications/reply",
            r#"{"notification_id":"unit-ok","text":"hello"}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, r#"{"detail":"Anima not found: ghost"}"#);

        // 400 invalid name and 400 empty stripped text.
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/.hidden/notifications/reply",
            r#"{"notification_id":"unit-ok","text":"hello"}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, r#"{"detail":"Invalid Anima name"}"#);
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/sakura/notifications/reply",
            r#"{"notification_id":"unit-ok","text":"   "}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, r#"{"detail":"Reply text is required"}"#);

        // Encoded slash in {name} answers 404 Not Found.
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/unit%2Fbad/notifications/reply",
            r#"{"notification_id":"unit-ok","text":"hello"}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, r#"{"detail":"Not Found"}"#);

        // 422 body shapes (copy v1 pydantic errors).
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/sakura/notifications/reply",
            r#"{"text":"hello"}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            body,
            r#"{"detail":[{"type":"missing","loc":["body","notification_id"],"msg":"Field required","input":{"text":"hello"}}]}"#
        );
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/sakura/notifications/reply",
            r#"{"notification_id":"unit-ok","text":123}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            body,
            r#"{"detail":[{"type":"string_type","loc":["body","text"],"msg":"Input should be a valid string","input":123}]}"#
        );
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/sakura/notifications/reply",
            r#"{"notification_id":"unit-ok","text":""}"#,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            body,
            r#"{"detail":[{"type":"string_too_short","loc":["body","text"],"msg":"String should have at least 1 character","input":"","ctx":{"min_length":1}}]}"#
        );
        let too_long_id = format!(
            r#"{{"notification_id":"{}","text":"hello"}}"#,
            "n".repeat(301)
        );
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/sakura/notifications/reply",
            &too_long_id,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["detail"][0]["type"], "string_too_long");
        assert_eq!(parsed["detail"][0]["loc"][1], "notification_id");
        assert_eq!(parsed["detail"][0]["ctx"]["max_length"], 300);
        let too_long_text = format!(
            r#"{{"notification_id":"unit-ok","text":"{}"}}"#,
            "t".repeat(4001)
        );
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/sakura/notifications/reply",
            &too_long_text,
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["detail"][0]["type"], "string_too_long");
        assert_eq!(parsed["detail"][0]["loc"][1], "text");
        assert_eq!(parsed["detail"][0]["ctx"]["max_length"], 4000);
        let (status, body, _) = send_request(
            &app,
            "POST",
            "/api/animas/sakura/notifications/reply",
            "[]",
            Some("owner"),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            body,
            r#"{"detail":[{"type":"model_attributes_type","loc":["body"],"msg":"Input should be a valid dictionary or object to extract fields from","input":[]}]}"#
        );
    }

    #[tokio::test]
    async fn web_sesschat_golden_matches_v1() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fixture = root.join("tests/fixtures/rt/web_sesschat");
        let golden: Value =
            serde_json::from_str(&std::fs::read_to_string(fixture.join("golden.json")).unwrap())
                .unwrap();
        let cases = golden["cases"].as_array().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        copy_tree(&fixture.join("seed/data"), &data);
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let app = test_app(&data, &state);

        let mut before = snapshot_files(&data);
        for case in cases {
            let id = case["id"].as_str().unwrap();
            let (status, body_text, content_type) = send_request(
                &app,
                case["method"].as_str().unwrap(),
                case["path"].as_str().unwrap(),
                case["body"].as_str().unwrap(),
                Some("owner"),
            )
            .await;
            assert_eq!(
                status.as_u16() as u64,
                case["status"].as_u64().unwrap(),
                "status for {id}"
            );
            assert_eq!(
                content_type,
                case["content_type"].as_str().unwrap(),
                "content-type for {id}"
            );
            assert_eq!(
                normalize_golden_text(&body_text, &data),
                case["body_text"].as_str().unwrap(),
                "body for {id}"
            );

            let after = snapshot_files(&data);
            let changed = changed_golden_files(&before, &after, &data);
            let expected: std::collections::BTreeMap<String, String> = case["files"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
                .collect();
            assert_eq!(changed, expected, "changed files for {id}");
            before = after;
        }
    }
}
