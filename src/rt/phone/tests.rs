use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::hmac;
use serde_json::{Value, json};

use super::*;
use crate::rt::assets::t;
use crate::rt::config::{Config, PhoneConfig, VoiceConfig};
use crate::rt::internal_auth::InternalAuth;
use crate::rt::phone::alert;
use crate::rt::phone::audio_store::PHONE_AUDIO_STORE;
use crate::rt::phone::session::{PHONE_SESSIONS, SessionKind};
use crate::rt::phone::speech;
use crate::rt::phone::stream_tokens::PHONE_STREAM_TOKENS;
use crate::rt::phone::twilio::TwilioClient;
use crate::rt::phone::urgent::request_phone_alert_at;
use crate::rt::vault::VaultManager;

static PHONE_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));
/// Name of the test holding `PHONE_TEST_LOCK`, so a stuck holder is named instead of every
/// other phone test hanging silently (seen once in a full run on 2026-12-20 under heavy load).
static PHONE_LOCK_HOLDER: LazyLock<std::sync::Mutex<String>> =
    LazyLock::new(|| std::sync::Mutex::new(String::new()));

pub(super) async fn phone_lock() -> tokio::sync::MutexGuard<'static, ()> {
    let me = std::thread::current().name().unwrap_or("?").to_string();
    match tokio::time::timeout(std::time::Duration::from_secs(90), PHONE_TEST_LOCK.lock()).await {
        Ok(guard) => {
            *PHONE_LOCK_HOLDER
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = me;
            guard
        }
        Err(_) => {
            let holder = PHONE_LOCK_HOLDER
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            panic!("{me}: phone test lock still held after 90 s by {holder}")
        }
    }
}

fn reset_globals() {
    alert::clear_alerts_now();
    PHONE_SESSIONS.clear();
    PHONE_STREAM_TOKENS.clear();
    PHONE_AUDIO_STORE.clear();
}

fn fixture(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/phone")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn phone_config() -> PhoneConfig {
    PhoneConfig {
        enabled: true,
        anima: "aoi".into(),
        public_base_url: "https://phone.example.test".into(),
        from_number: "+15557654321".into(),
        owner_numbers: vec!["+15551234567".into()],
        from_person: "human".into(),
        thread_id: "phone".into(),
        pin_vault_key: "AOI_PHONE_PIN".into(),
        account_sid_vault_key: "TWILIO_ACCOUNT_SID".into(),
        auth_token_vault_key: "TWILIO_AUTH_TOKEN".into(),
        alert_max_attempts: 1,
        alert_retry_interval_sec: 0.0,
        turn_timeout_sec: 300.0,
        turn_end_silence_ms: 1200,
    }
}

fn voice_config(provider: &str, irodori_base: &str) -> VoiceConfig {
    let mut voice = VoiceConfig {
        default_tts_provider: provider.into(),
        ..VoiceConfig::default()
    };
    voice.irodori.base_url = irodori_base.into();
    voice
}

fn config_with(phone: PhoneConfig, voice: VoiceConfig) -> Config {
    let mut config: Config = serde_json::from_value(json!({
        "phone": phone,
        "voice": voice,
    }))
    .unwrap();
    config.locale = "ja".into();
    config
}

fn vault_dir_with_pin(pin: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let vault = VaultManager::new(dir.path());
    vault.generate_key().unwrap();
    vault.store("shared", "AOI_PHONE_PIN", pin).unwrap();
    dir
}

fn vault_with_twilio_creds(pin: &str) -> tempfile::TempDir {
    let dir = vault_dir_with_pin(pin);
    let vault = VaultManager::new(dir.path());
    vault
        .store("shared", "TWILIO_ACCOUNT_SID", "ACtest-account-sid")
        .unwrap();
    vault
        .store(
            "shared",
            "TWILIO_AUTH_TOKEN",
            "test-twilio-token-not-a-real-secret",
        )
        .unwrap();
    dir
}

fn test_auth() -> InternalAuth {
    let mut secret = [0u8; 32];
    for (i, byte) in secret.iter_mut().enumerate() {
        *byte = i as u8;
    }
    InternalAuth::from_secret(secret)
}

async fn spawn_router(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

fn sign_twilio(token: &str, url: &str, params: &[(&str, &str)]) -> String {
    let mut entries: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut data = url.to_string();
    for (k, v) in entries {
        data.push_str(&k);
        data.push_str(&v);
    }
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, token.as_bytes());
    let tag = hmac::sign(&key, data.as_bytes());
    STANDARD.encode(tag.as_ref())
}

async fn post_signed(
    local_base: &str,
    external_base: &str,
    path_and_query: &str,
    auth_token: &str,
    params: &[(&str, &str)],
) -> reqwest::Response {
    let url = format!("{external_base}{path_and_query}");
    let signature = sign_twilio(auth_token, &url, params);
    reqwest::Client::new()
        .post(format!("{local_base}{path_and_query}"))
        .header("X-Twilio-Signature", signature)
        .form(&params)
        .send()
        .await
        .unwrap()
}

async fn expect_fixture(resp: reqwest::Response, name: &str) -> Response {
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/xml")
    );
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(bytes.as_ref(), fixture(name).as_slice());
    Response::new(Body::empty())
}

async fn fake_irodori_fail() -> String {
    let router = Router::new().route(
        "/voice",
        post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
    );
    spawn_router(router).await
}

#[tokio::test]
async fn golden_twiml_matches_v1_fixtures() {
    let _guard = phone_lock().await;
    reset_globals();
    let dir = vault_with_twilio_creds("1234");
    let irodori = fake_irodori_fail().await;
    let phone = phone_config();
    let config = config_with(phone.clone(), voice_config("irodori", &irodori));
    let state = PhoneState::new(dir.path())
        .with_config(config)
        .with_stream_token_override("golden-stream-token");
    let base = spawn_router(router(state)).await;
    let external = "https://phone.example.test";
    let token = "test-twilio-token-not-a-real-secret";

    let alert_text = t(
        "phone.alert_intro",
        &[
            ("anima", "aoi"),
            ("subject", "Synthetic alert"),
            ("body", "Please check the synthetic alert body."),
        ],
    );
    let placeholder = t("phone.link_placeholder", &[]);
    let spoken = speech::prepare_speech(&alert_text, None, Some(&placeholder), Some(400))
        .unwrap()
        .spoken;
    alert::register_alert("alert-1", "aoi", phone.clone(), &spoken, "", 0.0);
    alert::register_alert("alert-2", "aoi", phone.clone(), &spoken, "", 0.0);

    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=alert-1",
        token,
        &[
            ("CallSid", "CA-alert-1"),
            ("Direction", "inbound"),
            ("From", "+15551234567"),
        ],
    )
    .await;
    expect_fixture(resp, "voice_alert.txt").await;

    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=alert-1&phase=choice",
        token,
        &[("CallSid", "CA-alert-1"), ("Digits", "1")],
    )
    .await;
    expect_fixture(resp, "voice_alert_choice_ack.txt").await;
    assert!(alert::get_alert("alert-1").unwrap().acknowledged());

    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=alert-2&phase=choice",
        token,
        &[("CallSid", "CA-alert-2"), ("Digits", "2")],
    )
    .await;
    expect_fixture(resp, "voice_alert_choice_pin.txt").await;

    PHONE_SESSIONS
        .create("CA-pin-wrong", "aoi", SessionKind::Inbound, None)
        .unwrap();
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/pin",
        token,
        &[("CallSid", "CA-pin-wrong"), ("Digits", "9999")],
    )
    .await;
    expect_fixture(resp, "voice_pin_wrong.txt").await;

    PHONE_SESSIONS
        .create("CA-pin-locked", "aoi", SessionKind::Inbound, None)
        .unwrap();
    PHONE_SESSIONS.update("CA-pin-locked", |s| s.pin_failures = 2);
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/pin",
        token,
        &[("CallSid", "CA-pin-locked"), ("Digits", "9999")],
    )
    .await;
    expect_fixture(resp, "voice_pin_locked.txt").await;
    assert!(PHONE_SESSIONS.get("CA-pin-locked").is_some());

    PHONE_SESSIONS
        .create("CA-pin-ok", "aoi", SessionKind::Inbound, None)
        .unwrap();
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/pin",
        token,
        &[("CallSid", "CA-pin-ok"), ("Digits", "1234")],
    )
    .await;
    expect_fixture(resp, "voice_pin_ok.txt").await;

    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice",
        token,
        &[
            ("CallSid", "CA-inbound-1"),
            ("Direction", "inbound"),
            ("From", "+15551234567"),
        ],
    )
    .await;
    expect_fixture(resp, "no_alert_voice_owner.txt").await;

    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice",
        token,
        &[
            ("CallSid", "CA-inbound-2"),
            ("Direction", "inbound"),
            ("From", "+15559999999"),
        ],
    )
    .await;
    expect_fixture(resp, "no_alert_voice_stranger.txt").await;

    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/status?alert=alert-1",
        token,
        &[("CallSid", "CA-alert-1"), ("CallStatus", "completed")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        resp.bytes().await.unwrap().as_ref(),
        fixture("status.txt").as_slice()
    );
}

#[tokio::test]
async fn twilio_signature_validation_and_webhook_errors() {
    let _guard = phone_lock().await;
    reset_globals();
    let dir = vault_with_twilio_creds("1234");
    let irodori = fake_irodori_fail().await;
    let phone = phone_config();
    let state = PhoneState::new(dir.path())
        .with_config(config_with(phone, voice_config("irodori", &irodori)))
        .with_stream_token_override("golden-stream-token");
    let base = spawn_router(router(state)).await;
    let external = "https://phone.example.test";
    let token = "test-twilio-token-not-a-real-secret";

    // Invalid signature -> 403 with exact JSON detail.
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/webhooks/twilio/voice"))
        .header("X-Twilio-Signature", "bogus")
        .form(&[
            ("CallSid", "CA-invalid"),
            ("Direction", "inbound"),
            ("From", "+15551234567"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"detail": "Invalid Twilio signature"})
    );

    // Missing signature is also 403.
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/webhooks/twilio/voice"))
        .form(&[("CallSid", "CA-missing-sig")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Valid signature verifies via the no-port / explicit :443 variants too.
    let params = [
        ("CallSid", "CA-sig-ok"),
        ("Direction", "inbound"),
        ("From", "+15551234567"),
    ];
    let signed_url = format!("{external}/api/webhooks/twilio/voice");
    let sig = sign_twilio(token, &signed_url, &params);
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/webhooks/twilio/voice"))
        .header("X-Twilio-Signature", sig)
        .form(&params)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.text().await.unwrap().contains("暗証番号"));

    let variants_url = "https://phone.example.test:443/api/webhooks/twilio/voice";
    let sig = sign_twilio(token, variants_url, &params);
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/webhooks/twilio/voice"))
        .header("X-Twilio-Signature", sig)
        .form(&params)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Invalid signature on disabled phone config is 404 (config check first).
    let mut disabled_phone = phone_config();
    disabled_phone.enabled = false;
    let state = PhoneState::new(dir.path()).with_config(config_with(
        disabled_phone,
        voice_config("irodori", &irodori),
    ));
    let disabled_base = spawn_router(router(state)).await;
    let resp = reqwest::Client::new()
        .post(format!("{disabled_base}/api/webhooks/twilio/voice"))
        .header("X-Twilio-Signature", "bogus")
        .form(&[("CallSid", "CA-disabled")])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"detail": "Not found"})
    );
}

#[derive(Clone, Default)]
struct TtsCapture {
    calls: Arc<Mutex<Vec<Value>>>,
}

async fn fake_tts_handler(State(state): State<TtsCapture>, Json(payload): Json<Value>) -> Response {
    state.calls.lock().unwrap().push(payload);
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "audio/wav")],
        vec![0x00, 0x01, 0x02, 0x03, 0x04, 0x05],
    )
        .into_response()
}

#[tokio::test]
async fn irodori_tts_play_audio_endpoint_and_headers() {
    let _guard = phone_lock().await;
    reset_globals();
    let dir = vault_with_twilio_creds("1234");
    let capture = TtsCapture::default();
    let tts_router = Router::new()
        .route("/voice", post(fake_tts_handler))
        .with_state(capture.clone());
    let irodori = spawn_router(tts_router).await;
    let phone = phone_config();
    let config = config_with(phone, voice_config("irodori", &irodori));
    let state = PhoneState::new(dir.path()).with_config(config);
    let base = spawn_router(router(state)).await;
    let external = "https://phone.example.test";
    let token = "test-twilio-token-not-a-real-secret";

    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice",
        token,
        &[
            ("CallSid", "CA-tts"),
            ("Direction", "inbound"),
            ("From", "+15551234567"),
        ],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains("<Play>"), "expected Play TwiML, got {body}");
    let start =
        body.find("/api/webhooks/twilio/audio/").unwrap() + "/api/webhooks/twilio/audio/".len();
    let end = body[start..].find(".wav").unwrap() + start;
    let audio_token = &body[start..end];

    {
        let calls = capture.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["text"], t("phone.pin_prompt", &[]));
        assert!(calls[0].get("voice_id").is_some());
        assert!(calls[0].get("speed").is_some());
    }

    let resp = reqwest::Client::new()
        .get(format!(
            "{base}/api/webhooks/twilio/audio/{audio_token}.wav"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("audio/wav")
    );
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(bytes.as_ref(), &[0x00, 0x01, 0x02, 0x03, 0x04, 0x05]);

    // Missing / malformed audio tokens return 404 JSON.
    for path in [
        "/api/webhooks/twilio/audio/missing.wav",
        "/api/webhooks/twilio/audio/not-wav",
    ] {
        let resp = reqwest::Client::new()
            .get(format!("{base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            resp.json::<Value>().await.unwrap(),
            json!({"detail": "Audio not found"})
        );
    }
}

#[tokio::test]
async fn audio_endpoint_disabled_config_returns_404() {
    let _guard = phone_lock().await;
    reset_globals();
    let dir = tempfile::tempdir().unwrap();
    let mut phone = phone_config();
    phone.enabled = false;
    let state = PhoneState::new(dir.path()).with_config(config_with(
        phone,
        voice_config("irodori", "http://127.0.0.1:1"),
    ));
    let base = spawn_router(router(state)).await;
    let token = PHONE_AUDIO_STORE.put(b"audio").unwrap();
    let resp = reqwest::Client::new()
        .get(format!("{base}/api/webhooks/twilio/audio/{token}.wav"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"detail": "Not found"})
    );
}

#[tokio::test]
async fn pin_retries_lock_and_status_revokes_stream_tokens() {
    let _guard = phone_lock().await;
    reset_globals();
    let dir = vault_with_twilio_creds("1234");
    let irodori = fake_irodori_fail().await;
    let phone = phone_config();
    let state = PhoneState::new(dir.path())
        .with_config(config_with(phone, voice_config("irodori", &irodori)))
        .with_stream_token_override("issued-token");
    let base = spawn_router(router(state)).await;
    let external = "https://phone.example.test";
    let token = "test-twilio-token-not-a-real-secret";

    // Invalid PIN format also increments failure count.
    PHONE_SESSIONS
        .create("CA-pin-format", "aoi", SessionKind::Inbound, None)
        .unwrap();
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/pin",
        token,
        &[("CallSid", "CA-pin-format"), ("Digits", "12a4")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(PHONE_SESSIONS.get("CA-pin-format").unwrap().pin_failures, 1);
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/pin",
        token,
        &[("CallSid", "CA-pin-format"), ("Digits", "12a4")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/pin",
        token,
        &[("CallSid", "CA-pin-format"), ("Digits", "12a4")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(PHONE_SESSIONS.get("CA-pin-format").unwrap().pin_failures, 3);

    // Valid PIN revokes previous stream tokens, issues a new one, and marks auth.
    PHONE_SESSIONS
        .create("CA-pin-good", "aoi", SessionKind::Inbound, None)
        .unwrap();
    PHONE_STREAM_TOKENS
        .issue_with_token("CA-pin-good", "old-token")
        .unwrap();
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/pin",
        token,
        &[("CallSid", "CA-pin-good"), ("Digits", "1234")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await.unwrap();
    assert!(body.contains(r#"<Parameter name="token" value="issued-token"></Parameter>"#));
    let session = PHONE_SESSIONS.get("CA-pin-good").unwrap();
    assert!(session.authenticated);
    assert_eq!(session.pin_failures, 0);
    assert!(!PHONE_STREAM_TOKENS.consume("old-token", "CA-pin-good"));
    assert!(PHONE_STREAM_TOKENS.consume("issued-token", "CA-pin-good"));

    // Re-issue a token and confirm a terminal status callback revokes + discards.
    PHONE_STREAM_TOKENS
        .issue_with_token("CA-pin-good", "status-token")
        .unwrap();
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/status",
        token,
        &[("CallSid", "CA-pin-good"), ("CallStatus", "IN_PROGRESS")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(PHONE_SESSIONS.get("CA-pin-good").is_some());
    assert!(PHONE_STREAM_TOKENS.consume("status-token", "CA-pin-good"));

    PHONE_STREAM_TOKENS
        .issue_with_token("CA-pin-good", "status-token-2")
        .unwrap();
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/status",
        token,
        &[("CallSid", "CA-pin-good"), ("CallStatus", "NO_ANSWER")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(PHONE_SESSIONS.get("CA-pin-good").is_none());
    assert!(!PHONE_STREAM_TOKENS.consume("status-token-2", "CA-pin-good"));

    // No CallSid still yields 204 without side effects.
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/status",
        token,
        &[("CallSid", ""), ("CallStatus", "completed")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(PHONE_SESSIONS.get("CA-pin-format").is_some());
}

#[tokio::test]
async fn alert_voice_flow_repeat_invalid_and_missing() {
    let _guard = phone_lock().await;
    reset_globals();
    let dir = vault_with_twilio_creds("1234");
    let irodori = fake_irodori_fail().await;
    let phone = phone_config();
    let state = PhoneState::new(dir.path()).with_config(config_with(
        phone.clone(),
        voice_config("irodori", &irodori),
    ));
    let base = spawn_router(router(state)).await;
    let external = "https://phone.example.test";
    let token = "test-twilio-token-not-a-real-secret";

    alert::register_alert(
        "alert-flow",
        "aoi",
        phone.clone(),
        "emergency announcement",
        "",
        0.0,
    );
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=alert-flow",
        token,
        &[
            ("CallSid", "CA-flow"),
            ("Direction", "inbound"),
            ("From", "+15551234567"),
        ],
    )
    .await;
    let body = resp.text().await.unwrap();
    assert!(body.contains("numDigits=\"1\""));
    assert!(body.contains("emergency announcement"));
    let session = PHONE_SESSIONS.get("CA-flow").unwrap();
    assert_eq!(session.kind, SessionKind::Alert);
    assert_eq!(session.alert_id.as_deref(), Some("alert-flow"));

    // Empty choice replays alert once, then hangs up.
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=alert-flow&phase=choice",
        token,
        &[("CallSid", "CA-flow"), ("Digits", "")],
    )
    .await;
    let body = resp.text().await.unwrap();
    assert!(body.contains("emergency announcement"));
    assert!(body.contains("numDigits=\"1\""));
    assert!(PHONE_SESSIONS.get("CA-flow").unwrap().alert_repeat_done);

    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=alert-flow&phase=choice",
        token,
        &[("CallSid", "CA-flow"), ("Digits", "")],
    )
    .await;
    let body = resp.text().await.unwrap();
    assert!(body.contains("<Hangup/>"));
    assert!(!body.contains("emergency announcement"));

    // Invalid digit re-prompts inside the Gather.
    alert::register_alert("alert-invalid", "aoi", phone.clone(), "speech", "", 0.0);
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=alert-invalid&phase=choice",
        token,
        &[("CallSid", "CA-invalid-choice"), ("Digits", "9")],
    )
    .await;
    let body = resp.text().await.unwrap();
    assert!(body.contains(t("phone.alert_invalid_choice", &[]).as_str()));
    assert!(body.contains("numDigits=\"1\""));

    // Missing alert and wrong anima both hang up.
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=missing",
        token,
        &[("CallSid", "CA-missing-alert")],
    )
    .await;
    assert_eq!(resp.text().await.unwrap(), "<Response><Hangup/></Response>");

    alert::register_alert("alert-wrong-anima", "rin", phone, "speech", "", 0.0);
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=alert-wrong-anima",
        token,
        &[("CallSid", "CA-wrong-anima")],
    )
    .await;
    assert_eq!(resp.text().await.unwrap(), "<Response><Hangup/></Response>");

    // Existing non-alert session with matching CallSid hangs up.
    PHONE_SESSIONS
        .create("CA-existing", "aoi", SessionKind::Inbound, None)
        .unwrap();
    alert::register_alert("alert-existing", "aoi", phone_config(), "speech", "", 0.0);
    let resp = post_signed(
        &base,
        external,
        "/api/webhooks/twilio/voice?alert=alert-existing",
        token,
        &[("CallSid", "CA-existing")],
    )
    .await;
    assert_eq!(resp.text().await.unwrap(), "<Response><Hangup/></Response>");
}

#[derive(Clone)]
struct TestClock {
    now: Arc<Mutex<f64>>,
    sleeps: Arc<Mutex<Vec<f64>>>,
}

impl TestClock {
    fn new(now: f64) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
            sleeps: Arc::new(Mutex::new(Vec::new())),
        }
    }
    fn clock(&self) -> AlertClock {
        let now = self.now.clone();
        let sleeps = self.sleeps.clone();
        AlertClock::new(
            move || *now.lock().unwrap(),
            move |secs| {
                sleeps.lock().unwrap().push(secs);
                Box::pin(async {})
            },
        )
    }
    fn set(&self, value: f64) {
        *self.now.lock().unwrap() = value;
    }
    fn sleep_values(&self) -> Vec<f64> {
        self.sleeps.lock().unwrap().clone()
    }
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    path: String,
    authorization: String,
    content_type: String,
    body: String,
}

#[derive(Clone)]
struct FakeTwilio {
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    create_responses: Arc<Mutex<VecDeque<(u16, String)>>>,
    get_responses: Arc<Mutex<VecDeque<(u16, String)>>>,
    next_sid: Arc<AtomicUsize>,
}

impl FakeTwilio {
    fn new() -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            create_responses: Arc::new(Mutex::new(VecDeque::new())),
            get_responses: Arc::new(Mutex::new(VecDeque::new())),
            next_sid: Arc::new(AtomicUsize::new(1)),
        }
    }
    fn queue_create(&self, status: u16, body: &str) {
        self.create_responses
            .lock()
            .unwrap()
            .push_back((status, body.to_string()));
    }
    fn queue_get(&self, status: u16, body: &str) {
        self.get_responses
            .lock()
            .unwrap()
            .push_back((status, body.to_string()));
    }
    fn requests(&self) -> Vec<CapturedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn canned_response(status: u16, body: &str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn fake_twilio_handler(
    State(state): State<FakeTwilio>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request = CapturedRequest {
        method: method.to_string(),
        path: uri.path().to_string(),
        authorization: headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string(),
        content_type: headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string(),
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    state.requests.lock().unwrap().push(request);
    if method == Method::POST {
        if let Some((status, body)) = state.create_responses.lock().unwrap().pop_front() {
            return canned_response(status, &body);
        }
        let n = state.next_sid.fetch_add(1, Ordering::SeqCst);
        return canned_response(201, &format!(r#"{{"sid":"CA-fake-{n}"}}"#));
    }
    if let Some((status, body)) = state.get_responses.lock().unwrap().pop_front() {
        return canned_response(status, &body);
    }
    canned_response(200, r#"{"sid":"CA-lookup","status":"completed"}"#)
}

fn fake_twilio_router(state: FakeTwilio) -> Router {
    Router::new()
        .route("/2010-04-01/Accounts/{*rest}", any(fake_twilio_handler))
        .with_state(state)
}

async fn spawn_fake_twilio(state: FakeTwilio) -> String {
    spawn_router(fake_twilio_router(state)).await
}

#[tokio::test]
async fn twilio_client_requests_and_error_messages() {
    let _guard = phone_lock().await;
    reset_globals();
    let fake = FakeTwilio::new();
    fake.queue_create(201, r#"{"sid":"CA-direct"}"#);
    fake.queue_create(200, "not-json");
    fake.queue_create(200, "{}");
    fake.queue_create(500, "oops");
    fake.queue_get(200, r#"{"sid":"CA-lookup"}"#);
    fake.queue_get(500, "oops");
    fake.queue_get(200, "not-json");
    let base = spawn_fake_twilio(fake.clone()).await;
    let client = TwilioClient::new("ACtest-account-sid", "test-twilio-token-not-a-real-secret")
        .unwrap()
        .with_api_base_url(format!("{base}/2010-04-01/Accounts"))
        .with_timeout(2.0);

    let created = client
        .create_call(
            "+15551234567",
            "+15557654321",
            "https://phone.example.test/api/webhooks/twilio/voice?alert=abc",
            "https://phone.example.test/api/webhooks/twilio/status?alert=abc",
        )
        .await
        .unwrap();
    assert_eq!(created["sid"], "CA-direct");
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert_eq!(req.method, "POST");
    assert_eq!(
        req.path,
        "/2010-04-01/Accounts/ACtest-account-sid/Calls.json"
    );
    let expected_auth = format!(
        "Basic {}",
        STANDARD.encode("ACtest-account-sid:test-twilio-token-not-a-real-secret")
    );
    assert_eq!(req.authorization, expected_auth);
    assert!(
        req.content_type
            .starts_with("application/x-www-form-urlencoded")
    );
    assert!(req.body.contains("To=%2B15551234567"));
    assert!(req.body.contains("From=%2B15557654321"));
    assert!(req.body.contains("Method=POST"));
    assert!(req.body.contains("StatusCallbackMethod=POST"));

    let err = client
        .create_call("to", "from", "url", "callback")
        .await
        .unwrap_err();
    assert_eq!(err.0, "Twilio returned an invalid call response");
    let err = client
        .create_call("to", "from", "url", "callback")
        .await
        .unwrap_err();
    assert_eq!(err.0, "Twilio response did not contain a call SID");
    let err = client
        .create_call("to", "from", "url", "callback")
        .await
        .unwrap_err();
    assert_eq!(err.0, "Twilio call request returned HTTP 500");

    let looked = client.get_call("CA-lookup").await.unwrap();
    assert_eq!(looked["sid"], "CA-lookup");
    let requests = fake.requests();
    let get_req = requests.last().unwrap();
    assert_eq!(get_req.method, "GET");
    assert_eq!(
        get_req.path,
        "/2010-04-01/Accounts/ACtest-account-sid/Calls/CA-lookup.json"
    );
    let err = client.get_call("CA-lookup").await.unwrap_err();
    assert_eq!(err.0, "Twilio call lookup returned HTTP 500");
    let err = client.get_call("CA-lookup").await.unwrap_err();
    assert_eq!(err.0, "Twilio returned an invalid call response");

    let bad_creds = TwilioClient::new("", "").err().unwrap();
    assert_eq!(bad_creds.0, "Twilio credentials are not configured");
    let unreachable = TwilioClient::new("ACx", "tok")
        .unwrap()
        .with_api_base_url("http://127.0.0.1:1")
        .with_timeout(0.2);
    let err = unreachable
        .create_call("to", "from", "url", "cb")
        .await
        .unwrap_err();
    assert_eq!(err.0, "Twilio call request failed");
    let err = unreachable.get_call("CAx").await.unwrap_err();
    assert_eq!(err.0, "Twilio call lookup failed");
}

#[tokio::test]
async fn alert_retry_ack_status_and_retention_with_injected_clock() {
    let _guard = phone_lock().await;
    reset_globals();
    let dir = vault_with_twilio_creds("1234");
    let capture = TtsCapture::default();
    let tts_router = Router::new()
        .route("/voice", post(fake_tts_handler))
        .with_state(capture.clone());
    let irodori = spawn_router(tts_router).await;
    let fake = FakeTwilio::new();
    let twilio_base = spawn_fake_twilio(fake.clone()).await;
    let clock = TestClock::new(1000.0);
    let mut phone = phone_config();
    phone.alert_max_attempts = 3;
    phone.alert_retry_interval_sec = 5.0;
    phone.owner_numbers = vec!["+15551234567".into(), "+15559876543".into()];
    let state = PhoneState::new(dir.path())
        .with_config(config_with(
            phone.clone(),
            voice_config("irodori", &irodori),
        ))
        .with_twilio_base_url(format!("{twilio_base}/2010-04-01/Accounts"))
        .with_alert_clock(clock.clock());
    let alert_id = state
        .start_alert("aoi", "Synthetic alert", "Check the retry body.", None)
        .await
        .unwrap();

    // Wait until the first attempt has recorded both calls' IDs. Twilio's fake records a
    // request before the alert records the returned ID, so the request count alone can run
    // ahead of the IDs under load; notifying only part of an attempt would leave it waiting
    // forever (the alert waits for every call of an attempt, like v1).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let alert = state.get_alert(&alert_id).unwrap();
        let requests = fake.requests();
        if requests.len() >= 2 && alert.attempt_call_sids().len() >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "first attempt timed out"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let alert = state.get_alert(&alert_id).unwrap();
    assert!(!alert.spoken_text().is_empty());
    assert!(!alert.audio_token().is_empty());
    let sids = alert.attempt_call_sids();
    assert_eq!(sids.len(), 2);
    for sid in &sids {
        state.notify_call_status(&alert_id, sid, "completed");
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let requests = fake.requests();
        let second = state.get_alert(&alert_id).unwrap().attempt_call_sids();
        if requests.len() >= 4 && second.len() >= 2 && second.iter().all(|sid| !sids.contains(sid))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "second attempt timed out"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let sids = state.get_alert(&alert_id).unwrap().attempt_call_sids();
    for sid in &sids {
        state.notify_call_status(&alert_id, sid, "BUSY");
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        state.wait_for_alert(&alert_id),
    )
    .await
    .expect("alert task did not finish: an attempt is still waiting for a call status");
    let snapshot = state.get_alert(&alert_id).unwrap().snapshot();
    assert!(snapshot.finished);
    assert_eq!(snapshot.attempts, 3);
    assert_eq!(clock.sleep_values(), vec![5.0, 5.0]);
    let requests = fake.requests();
    assert_eq!(requests.len(), 6);
    let first = requests[0].body.clone();
    assert!(first.contains("To=%2B15551234567"));
    assert!(first.contains("From=%2B15557654321"));
    assert!(first.contains(&format!(
        "Url=https%3A%2F%2Fphone.example.test%2Fapi%2Fwebhooks%2Ftwilio%2Fvoice%3Falert%3D{alert_id}"
    )));
    assert!(first.contains(&format!(
        "StatusCallback=https%3A%2F%2Fphone.example.test%2Fapi%2Fwebhooks%2Ftwilio%2Fstatus%3Falert%3D{alert_id}"
    )));

    // Retention pruning uses the injected clock.
    let created_at = snapshot.created_at;
    clock.set(created_at + alert::ALERT_RETENTION_SEC + 1.0);
    assert!(state.get_alert(&alert_id).is_none());

    // Acknowledgement stops further retries and skips the retry sleep.
    clock.set(2000.0);
    let ack_fake = FakeTwilio::new();
    let ack_twilio_base = spawn_fake_twilio(ack_fake.clone()).await;
    let mut ack_phone = phone_config();
    ack_phone.alert_max_attempts = 3;
    ack_phone.alert_retry_interval_sec = 7.0;
    ack_phone.owner_numbers = vec!["+15551234567".into()];
    let ack_clock = TestClock::new(2000.0);
    let ack_state = PhoneState::new(dir.path())
        .with_config(config_with(ack_phone, voice_config("irodori", &irodori)))
        .with_twilio_base_url(format!("{ack_twilio_base}/2010-04-01/Accounts"))
        .with_alert_clock(ack_clock.clock());
    let ack_id = ack_state
        .start_alert("aoi", "Synthetic alert", "Check acknowledgement.", None)
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let alert = ack_state.get_alert(&ack_id).unwrap();
        if !ack_fake.requests().is_empty() && !alert.attempt_call_sids().is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "ack attempt timed out"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    ack_state.acknowledge_alert(&ack_id);
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        ack_state.wait_for_alert(&ack_id),
    )
    .await
    .expect("acknowledged alert task did not finish");
    let ack_snapshot = ack_state.get_alert(&ack_id).unwrap().snapshot();
    assert!(ack_snapshot.acknowledged);
    assert!(ack_snapshot.finished);
    assert_eq!(ack_snapshot.attempts, 1);
    assert_eq!(ack_fake.requests().len(), 1);
    assert!(ack_clock.sleep_values().is_empty());

    let _ = capture.calls.lock().unwrap().len();
}

type InternalRequest = (Option<String>, Value);
type InternalResponses = Arc<Mutex<VecDeque<(u16, String)>>>;

#[derive(Clone, Default)]
struct InternalFakeState {
    requests: Arc<Mutex<Vec<InternalRequest>>>,
    responses: InternalResponses,
}

async fn fake_internal_handler(
    State(state): State<InternalFakeState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    let header_value = headers
        .get("X-AnimaWorks-Internal-Auth")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    state.requests.lock().unwrap().push((header_value, payload));
    if let Some((status, body)) = state.responses.lock().unwrap().pop_front() {
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
    }
    Json(json!({"status": "calling"})).into_response()
}

async fn spawn_fake_internal(state: InternalFakeState) -> String {
    let router = Router::new()
        .route("/api/internal/phone/alert", post(fake_internal_handler))
        .with_state(state);
    spawn_router(router).await
}

#[tokio::test]
async fn urgent_request_status_mapping_auth_headers_and_no_leak() {
    let _guard = phone_lock().await;
    reset_globals();
    let fake = InternalFakeState::default();
    let base = spawn_fake_internal(fake.clone()).await;
    let dir = tempfile::tempdir().unwrap();

    let result =
        request_phone_alert_at(&base, Some("token-explicit"), dir.path(), "s", "b", "aoi").await;
    assert_eq!(result, "phone: calling");
    {
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0.as_deref(), Some("token-explicit"));
        assert_eq!(
            requests[0].1,
            json!({"anima": "aoi", "subject": "s", "body": "b"})
        );
    }

    // Token file fallback.
    std::fs::create_dir_all(dir.path().join("run")).unwrap();
    std::fs::write(dir.path().join("run/internal_api.auth"), "file-token\n").unwrap();
    fake.responses.lock().unwrap().push_back((
        200,
        r#"{"status":"skipped","reason":"phone channel is disabled"}"#.into(),
    ));
    let result = request_phone_alert_at(&base, None, dir.path(), "s", "b", "aoi").await;
    assert_eq!(result, "phone: skipped (phone channel is disabled)");
    {
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.last().unwrap().0.as_deref(), Some("file-token"));
    }

    // Skipped reason newline normalization and 200-char truncation.
    let long_reason = format!("line1\n{}", "x".repeat(300));
    fake.responses.lock().unwrap().push_back((
        200,
        serde_json::to_string(&json!({"status": "skipped", "reason": long_reason})).unwrap(),
    ));
    let result = request_phone_alert_at(&base, Some("tok"), dir.path(), "s", "b", "aoi").await;
    let expected_reason: String = long_reason.replace('\n', " ").chars().take(200).collect();
    assert_eq!(result, format!("phone: skipped ({expected_reason})"));
    assert!(!result.contains('\n'));

    // Missing reason defaults to "not configured".
    fake.responses
        .lock()
        .unwrap()
        .push_back((200, r#"{"status":"skipped","reason":null}"#.into()));
    let result = request_phone_alert_at(&base, Some("tok"), dir.path(), "s", "b", "aoi").await;
    assert_eq!(result, "phone: skipped (not configured)");

    // Unexpected payload shapes and HTTP/JSON errors map to class names only.
    let cases = [
        (200, r#"[]"#, "phone: ERROR - invalid server response"),
        (
            200,
            r#"{"status":"bogus"}"#,
            "phone: ERROR - unexpected server response",
        ),
        (
            500,
            r#"{"detail":"secret internal details"}"#,
            "phone: ERROR - HTTPStatusError",
        ),
        (200, r#"not-json"#, "phone: ERROR - JSONDecodeError"),
    ];
    for (status, body, expected) in cases {
        fake.responses
            .lock()
            .unwrap()
            .push_back((status, body.into()));
        let result = request_phone_alert_at(&base, Some("tok"), dir.path(), "s", "b", "aoi").await;
        assert_eq!(result, expected);
    }

    // Connection error yields ConnectError and never leaks request metadata.
    let result = request_phone_alert_at(
        "http://127.0.0.1:1",
        Some("tok"),
        dir.path(),
        "s",
        "b",
        "aoi",
    )
    .await;
    assert_eq!(result, "phone: ERROR - ConnectError");
}

#[tokio::test]
async fn internal_alert_route_auth_modes_and_responses() {
    let _guard = phone_lock().await;
    reset_globals();
    let dir = tempfile::tempdir().unwrap();
    let irodori = fake_irodori_fail().await;
    let auth = test_auth();
    let phone = phone_config();
    let mut config = config_with(phone.clone(), voice_config("irodori", &irodori));
    config.server.internal_api_auth = "enforce".into();
    let state = PhoneState::new(dir.path())
        .with_config(config.clone())
        .with_internal_auth(test_auth())
        .with_alert_clock(TestClock::new(10.0).clock());
    let base = spawn_router(router(state)).await;

    // Missing/invalid auth -> 401 with localized detail.
    let detail = t("server.internal_auth_required", &[]);
    for header_value in [None, Some("bogus.token")] {
        let mut req = reqwest::Client::new()
            .post(format!("{base}/api/internal/phone/alert"))
            .json(&json!({"anima": "aoi", "subject": "s", "body": "b"}));
        if let Some(value) = header_value {
            req = req.header("X-AnimaWorks-Internal-Auth", value);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.json::<Value>().await.unwrap(),
            json!({"detail": detail})
        );
    }

    // Valid self anima token starts an alert -> calling.
    let aoi_token = auth.token_for_anima("aoi");
    let req = reqwest::Client::new()
        .post(format!("{base}/api/internal/phone/alert"))
        .header("X-AnimaWorks-Internal-Auth", &aoi_token)
        .json(&json!({"anima": "aoi", "subject": "s", "body": "b"}));
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"status": "calling"})
    );

    // Mismatched anima caller -> 403 localized identity mismatch.
    let rin_token = auth.token_for_anima("rin");
    let req = reqwest::Client::new()
        .post(format!("{base}/api/internal/phone/alert"))
        .header("X-AnimaWorks-Internal-Auth", &rin_token)
        .json(&json!({"anima": "aoi", "subject": "s", "body": "b"}));
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"detail": t("server.internal_identity_mismatch", &[("caller", "rin"), ("claimed", "aoi")])})
    );

    // Operator token is allowed regardless of doc anima.
    let operator_token = auth.operator_token();
    let req = reqwest::Client::new()
        .post(format!("{base}/api/internal/phone/alert"))
        .header("X-AnimaWorks-Internal-Auth", &operator_token)
        .json(&json!({"anima": "aoi", "subject": "s", "body": "b"}));
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Non-target anima (self-consistent token) is skipped.
    let mut target_config = config.clone();
    target_config.phone.anima = "other".into();
    let state = PhoneState::new(dir.path())
        .with_config(target_config)
        .with_internal_auth(test_auth())
        .with_alert_clock(TestClock::new(10.0).clock());
    let target_base = spawn_router(router(state)).await;
    let req = reqwest::Client::new()
        .post(format!("{target_base}/api/internal/phone/alert"))
        .header("X-AnimaWorks-Internal-Auth", &aoi_token)
        .json(&json!({"anima": "aoi", "subject": "s", "body": "b"}));
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"status": "skipped", "reason": "Anima is not the configured phone target"})
    );

    // Disabled phone skips, but auth is still enforced first.
    let mut disabled = config.clone();
    disabled.phone.enabled = false;
    let state = PhoneState::new(dir.path())
        .with_config(disabled)
        .with_internal_auth(test_auth());
    let disabled_base = spawn_router(router(state)).await;
    let resp = reqwest::Client::new()
        .post(format!("{disabled_base}/api/internal/phone/alert"))
        .json(&json!({"anima": "aoi", "subject": "s", "body": "b"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = reqwest::Client::new()
        .post(format!("{disabled_base}/api/internal/phone/alert"))
        .header("X-AnimaWorks-Internal-Auth", &aoi_token)
        .json(&json!({"anima": "aoi", "subject": "s", "body": "b"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"status": "skipped", "reason": "phone channel is disabled"})
    );

    // Incomplete phone alert config -> start error 503.
    let mut incomplete = config.clone();
    incomplete.phone.from_number = String::new();
    let state = PhoneState::new(dir.path())
        .with_config(incomplete)
        .with_internal_auth(test_auth());
    let incomplete_base = spawn_router(router(state)).await;
    let resp = reqwest::Client::new()
        .post(format!("{incomplete_base}/api/internal/phone/alert"))
        .header("X-AnimaWorks-Internal-Auth", &aoi_token)
        .json(&json!({"anima": "aoi", "subject": "s", "body": "b"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"status": "error", "reason": "phone alert could not be started"})
    );

    // Log mode allows missing auth (and mismatched anima identity).
    let mut log_config = config.clone();
    log_config.server.internal_api_auth = "log".into();
    let state = PhoneState::new(dir.path())
        .with_config(log_config)
        .with_internal_auth(test_auth());
    let log_base = spawn_router(router(state)).await;
    let resp = reqwest::Client::new()
        .post(format!("{log_base}/api/internal/phone/alert"))
        .json(&json!({"anima": "aoi", "subject": "s", "body": "b"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.json::<Value>().await.unwrap(),
        json!({"status": "calling"})
    );
}

#[test]
fn audio_codec_matches_v1_vectors() {
    let pcm = [
        0x00, 0x80, 0xf0, 0xd8, 0xff, 0xff, 0x00, 0x00, 0x01, 0x00, 0x10, 0x27, 0xff, 0x7f, 0x39,
        0x30,
    ];
    let expected_mulaw = [0x00, 0x1c, 0x7f, 0xff, 0xff, 0x9c, 0x80, 0x97];
    let encoded = speech::pcm16_to_mulaw(&pcm).unwrap();
    assert_eq!(encoded, expected_mulaw);
    let expected_decoded = [
        0x84, 0x82, 0x84, 0xd9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7c, 0x26, 0x7c, 0x7d, 0x7c,
        0x30,
    ];
    assert_eq!(speech::mulaw_to_pcm16(&encoded), expected_decoded);
    assert_eq!(
        speech::resample_pcm16_at(&pcm, 16_000, 8_000).unwrap(),
        [0xbe, 0x94, 0xf6, 0xf9, 0x99, 0x08, 0x40, 0x59]
    );
    assert_eq!(
        speech::pcm16_to_mulaw(&[0x00, 0x00, 0x00]).unwrap_err(),
        "PCM16 data must contain complete samples"
    );
}
