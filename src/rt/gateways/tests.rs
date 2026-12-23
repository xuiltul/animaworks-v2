use super::*;
use crate::rt::activity::Clock;
use chrono::{DateTime, Duration as ChronoDuration};
use serde_json::Value;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::tempdir;

const GOLDEN: &str = include_str!("../../../tests/fixtures/rt/gateways/github/golden.json");

fn clock_seq() -> Clock {
    let base = DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456+09:00").unwrap();
    let tick = Arc::new(AtomicU64::new(0));
    Arc::new(move || {
        let micros = tick.fetch_add(1, Ordering::SeqCst);
        base + ChronoDuration::microseconds(micros as i64)
    })
}

fn inbox_snapshot(shared_dir: &Path) -> Value {
    let mut result = Map::new();
    let inbox = shared_dir.join("inbox");
    let Ok(entries) = fs::read_dir(&inbox) else {
        return Value::Object(result);
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let name = dir
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let Ok(files) = fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = files
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file() && path.extension().and_then(|value| value.to_str()) == Some("json")
            })
            .collect();
        paths.sort();
        let mut messages = Vec::new();
        for path in paths {
            let text = fs::read_to_string(&path).unwrap();
            let mut value: Value = serde_json::from_str(&text).unwrap();
            if let Some(object) = value.as_object_mut() {
                object.remove("id");
                object.remove("thread_id");
                object.remove("timestamp");
            }
            messages.push(value);
        }
        if !messages.is_empty() {
            result.insert(name, Value::Array(messages));
        }
    }
    Value::Object(result)
}

fn write_fixture_status(data_dir: &Path) {
    let status_path = data_dir.join("animas").join("rin").join("status.json");
    fs::create_dir_all(status_path.parent().unwrap()).unwrap();
    fs::write(status_path, "{\"company\":\"alpha\"}\n").unwrap();
}

#[tokio::test]
async fn golden_replay_matches_v1_snapshots() {
    let fixture: Value = serde_json::from_str(GOLDEN).unwrap();
    let config: crate::rt::config::GitHubWebhookConfig =
        serde_json::from_value(fixture["config"].clone()).unwrap();
    let dir = tempdir().unwrap();
    let data_dir = dir.path();
    fs::create_dir_all(data_dir.join("shared")).unwrap();
    write_fixture_status(data_dir);

    let shared_dir = data_dir.join("shared");
    let state_file = shared_dir.join(STATE_FILENAME);
    let sleep: github::SleepFn = Arc::new(|_| Box::pin(async {}));
    let manager = github::GitHubWebhookManager::with_runtime(
        config,
        shared_dir.clone(),
        state_file.clone(),
        clock_seq(),
        sleep,
    );

    for step in fixture["steps"].as_array().unwrap() {
        let event = step["event"].as_str().unwrap();
        let payload = step["payload"].clone();
        manager.handle_event(event, &payload).await.unwrap();
        if step["flush"].as_bool().unwrap_or(true) {
            manager.flush_debounce().await;
        }
        let state_raw = fs::read_to_string(&state_file).ok();
        assert_eq!(
            state_raw.as_deref(),
            step["state_raw"].as_str(),
            "state mismatch after {}",
            step["name"].as_str().unwrap()
        );
        assert_eq!(
            inbox_snapshot(&shared_dir),
            step["inbox"],
            "inbox mismatch after {}",
            step["name"].as_str().unwrap()
        );
    }

    // The sidecar lock is next to the state JSON with the same stem as v1.
    assert!(shared_dir.join("pr-review-dispatch-state.lock").exists());
}

fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            axum::http::HeaderValue::from_str(value).unwrap(),
        );
    }
    headers
}

async fn response_parts(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn json_body(status: u16, detail: &str) -> (StatusCode, String) {
    (
        StatusCode::from_u16(status).unwrap(),
        serde_json::to_string(&json!({"detail": detail})).unwrap(),
    )
}

#[test]
fn github_signature_and_ping_responses_match_v1() {
    let _guard = crate::rt::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("shared")).unwrap();
        fs::write(dir.path().join("config.json"), "{\"version\":1}\n").unwrap();
        let context = GatewayContext {
            data_dir: dir.path().to_path_buf(),
            github: None,
            env: BTreeMap::new(),
            v1_dir: None,
        };

        // No secret configured: signature is checked after the secret lookup.
        let response = github_webhook(
            State(context.clone()),
            header_map(&[("X-Hub-Signature-256", "sha256=deadbeef")]),
            Bytes::from_static(b"{}"),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            json_body(503, "GitHub webhook not configured")
        );

        const SECRET: &str = "test-webhook-secret";
        // v1 does not read the credential cascade for this secret: a config credential alone
        // still answers 503.
        let config = json!({
            "version": 1,
            "credentials": {"github": {"type": "api_key", "api_key": SECRET}}
        });
        fs::write(
            dir.path().join("config.json"),
            serde_json::to_string(&config).unwrap(),
        )
        .unwrap();
        let response = github_webhook(
            State(context.clone()),
            header_map(&[("X-Hub-Signature-256", "sha256=deadbeef")]),
            Bytes::from_static(b"{}"),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            json_body(503, "GitHub webhook not configured")
        );
        // The v1 repository `.env` is the fallback; the env copy wins over it.
        let v1 = tempdir().unwrap();
        fs::write(
            v1.path().join(".env"),
            "GITHUB_WEBHOOK_SECRET=\"dotenv-secret\"\n",
        )
        .unwrap();
        let dotenv_context = GatewayContext {
            v1_dir: Some(v1.path().to_path_buf()),
            ..context.clone()
        };
        let dotenv_body = br#"{"zen":"dotenv"}"#;
        let dotenv_sig = format!("sha256={}", hmac_sha256_hex("dotenv-secret", dotenv_body));
        let response = github_webhook(
            State(dotenv_context.clone()),
            header_map(&[
                ("X-GitHub-Event", "ping"),
                ("X-Hub-Signature-256", &dotenv_sig),
            ]),
            Bytes::from_static(dotenv_body),
        )
        .await;
        assert_eq!(response_parts(response).await.0, 200);
        let context = GatewayContext {
            env: BTreeMap::from([("GITHUB_WEBHOOK_SECRET".to_string(), format!("  {SECRET}  "))]),
            ..dotenv_context
        };

        let body = br#"{"zen":"ok"}"#;
        let valid_sig = format!("sha256={}", hmac_sha256_hex(SECRET, body));

        // Missing signature header.
        let response = github_webhook(
            State(context.clone()),
            header_map(&[("X-GitHub-Event", "ping")]),
            Bytes::from_static(body),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            json_body(401, "Invalid signature")
        );

        // Wrong signature.
        let response = github_webhook(
            State(context.clone()),
            header_map(&[
                ("X-GitHub-Event", "ping"),
                ("X-Hub-Signature-256", "sha256=0000"),
            ]),
            Bytes::from_static(body),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            json_body(401, "Invalid signature")
        );

        // Valid signature, invalid JSON syntax.
        let bad_json = b"not-json";
        let bad_sig = format!("sha256={}", hmac_sha256_hex(SECRET, bad_json));
        let response = github_webhook(
            State(context.clone()),
            header_map(&[("X-Hub-Signature-256", &bad_sig)]),
            Bytes::from_static(bad_json),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            json_body(400, "Invalid JSON")
        );

        // Valid signature, valid JSON but not an object.
        let array_body = b"[]";
        let array_sig = format!("sha256={}", hmac_sha256_hex(SECRET, array_body));
        let response = github_webhook(
            State(context.clone()),
            header_map(&[("X-Hub-Signature-256", &array_sig)]),
            Bytes::from_static(array_body),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            json_body(400, "Invalid JSON")
        );

        // Valid signature ping returns ok without dispatching.
        let response = github_webhook(
            State(context.clone()),
            header_map(&[
                ("X-GitHub-Event", "ping"),
                ("X-Hub-Signature-256", &valid_sig),
            ]),
            Bytes::from_static(body),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            (
                StatusCode::OK,
                serde_json::to_string(&json!({"ok": true})).unwrap()
            )
        );
    });
}

#[test]
fn zoom_not_configured_and_oauth_callback_match_v1() {
    let _guard = crate::rt::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("shared")).unwrap();
        fs::write(dir.path().join("config.json"), "{\"version\":1}\n").unwrap();
        let context = GatewayContext {
            data_dir: dir.path().to_path_buf(),
            github: None,
            env: BTreeMap::new(),
            v1_dir: None,
        };

        // JSON is parsed before the configured secret lookup.
        let response = zoom_webhook(
            State(context.clone()),
            header_map(&[]),
            Bytes::from_static(b"not-json"),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            json_body(400, "Invalid JSON")
        );

        for payload in [
            br#"{"event":"endpoint.url_validation","payload":{"plainToken":"abc"}}"#.as_slice(),
            br#"{"event":"meeting.rtms_started","payload":{}}"#.as_slice(),
        ] {
            let response = zoom_webhook(
                State(context.clone()),
                header_map(&[]),
                Bytes::from(payload.to_vec()),
            )
            .await;
            assert_eq!(
                response_parts(response).await,
                json_body(503, "Zoom not configured")
            );
        }

        let oauth = zoom_oauth_callback().await;
        assert_eq!(
            oauth.0,
            "<!doctype html><html lang='ja'><meta charset='utf-8'>\
         <title>AnimaWorks</title>\
         <body style='font-family:sans-serif;text-align:center;margin-top:20vh'>\
         <h2>Zoom 連携の認可が完了しました</h2>\
         <p>このタブは閉じてかまいません。</p></body></html>"
        );
    });
}

#[test]
fn zoom_url_validation_with_secret_verifies_signature_first() {
    let _guard = crate::rt::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("shared")).unwrap();
        fs::write(dir.path().join("config.json"), "{\"version\":1}\n").unwrap();
        const SECRET: &str = "zoom-secret";
        // The secret comes from the server's env copy, never the process env.
        let context = GatewayContext {
            data_dir: dir.path().to_path_buf(),
            github: None,
            env: BTreeMap::from([("ZOOM_SECRET_TOKEN".to_string(), SECRET.to_string())]),
            v1_dir: None,
        };
        let body = r#"{"event":"endpoint.url_validation","payload":{"plainToken":"abc123"}}"#;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let message = format!("v0:{timestamp}:{body}");
        let signature = format!("v0={}", hmac_sha256_hex(SECRET, message.as_bytes()));

        // Signature is required even for URL validation.
        let response = zoom_webhook(
            State(context.clone()),
            header_map(&[
                ("x-zm-request-timestamp", &timestamp),
                ("x-zm-signature", "v0=bad"),
            ]),
            Bytes::from(body.as_bytes().to_vec()),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            json_body(401, "Invalid signature")
        );

        let response = zoom_webhook(
            State(context.clone()),
            header_map(&[
                ("x-zm-request-timestamp", &timestamp),
                ("x-zm-signature", &signature),
            ]),
            Bytes::from(body.as_bytes().to_vec()),
        )
        .await;
        let (status, text) = response_parts(response).await;
        assert_eq!(status, StatusCode::OK);
        let expected = json!({
            "plainToken": "abc123",
            "encryptedToken": hmac_sha256_hex(SECRET, b"abc123")
        });
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), expected);

        // Not a URL validation event with no RTMS manager: {"ok": true}.
        let other = r#"{"event":"meeting.rtms_stopped","payload":{}}"#;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let message = format!("v0:{timestamp}:{other}");
        let signature = format!("v0={}", hmac_sha256_hex(SECRET, message.as_bytes()));
        let response = zoom_webhook(
            State(context.clone()),
            header_map(&[
                ("x-zm-request-timestamp", &timestamp),
                ("x-zm-signature", &signature),
            ]),
            Bytes::from(other.as_bytes().to_vec()),
        )
        .await;
        assert_eq!(
            response_parts(response).await,
            (
                StatusCode::OK,
                serde_json::to_string(&json!({"ok": true})).unwrap()
            )
        );

        // JSON null plainToken becomes Python str(None) == "None".
        let null_token = r#"{"event":"endpoint.url_validation","payload":{"plainToken":null}}"#;
        let message = format!("v0:{timestamp}:{null_token}");
        let signature = format!("v0={}", hmac_sha256_hex(SECRET, message.as_bytes()));
        let response = zoom_webhook(
            State(context),
            header_map(&[
                ("x-zm-request-timestamp", &timestamp),
                ("x-zm-signature", &signature),
            ]),
            Bytes::from(null_token.as_bytes().to_vec()),
        )
        .await;
        let (status, text) = response_parts(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({
                "plainToken": "None",
                "encryptedToken": hmac_sha256_hex(SECRET, b"None")
            })
        );
    });
}

#[tokio::test]
async fn stop_cancels_pending_events_and_debounce_tasks() {
    use crate::rt::gateways::github::SleepFn;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use tokio::sync::Notify;

    let dir = tempdir().unwrap();
    let shared_dir = dir.path().join("shared");
    fs::create_dir_all(&shared_dir).unwrap();
    let state_file = shared_dir.join(STATE_FILENAME);
    let gate = Arc::new(Notify::new());
    let sleep_started = Arc::new(Notify::new());
    let completed = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let sleep: SleepFn = {
        let gate = gate.clone();
        let sleep_started = sleep_started.clone();
        let completed = completed.clone();
        let calls = calls.clone();
        Arc::new(move |_| {
            let gate = gate.clone();
            let sleep_started = sleep_started.clone();
            let completed = completed.clone();
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                sleep_started.notify_one();
                gate.notified().await;
                completed.store(true, Ordering::SeqCst);
            })
        })
    };
    let manager = GitHubWebhookManager::with_runtime(
        crate::rt::config::GitHubWebhookConfig {
            enabled: true,
            repos: vec!["acme/demo".to_string()],
            quiet_seconds: 60.0,
            ..Default::default()
        },
        &shared_dir,
        &state_file,
        clock_seq(),
        sleep,
    );
    let payload = json!({
        "action": "opened",
        "number": 101,
        "repository": {"full_name": "acme/demo"},
        "pull_request": {
            "number": 101,
            "title": "Add login flow",
            "draft": false,
            "head": {"sha": "1111111111111111111111111111111111111111"},
            "user": {"login": "alice"},
            "html_url": "https://github.com/acme/demo/pull/101",
            "body": ""
        },
        "sender": {"login": "alice"}
    });

    // A still-pending event task is aborted before it can write state or start a debounce.
    manager.dispatch_event("pull_request", payload.clone());
    manager.stop().await;
    assert!(!state_file.exists());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // An active debounce task is aborted and never completes its sleep/notification.
    manager.dispatch_event("pull_request", payload);
    tokio::time::timeout(std::time::Duration::from_secs(2), sleep_started.notified())
        .await
        .expect("debounce task did not start");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(state_file.exists());
    manager.stop().await;
    gate.notify_waiters();
    tokio::task::yield_now().await;
    assert!(!completed.load(Ordering::SeqCst));
}

#[test]
fn waiter_ids_json_matches_python_json_dumps() {
    assert_eq!(
        github::py_json_dumps_ids(&["task-1".to_string(), "b/é".to_string()]),
        "[\"task-1\", \"b/\\u00e9\"]"
    );
}
