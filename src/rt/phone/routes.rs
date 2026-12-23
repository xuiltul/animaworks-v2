//! Port of v1 `server/routes/phone.py` (PH1 routes) and the internal
//! `/api/internal/phone/alert` endpoint from `server/routes/internal.py`.
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::rt::assets::t;
use crate::rt::config::{Config, PhoneConfig};
use crate::rt::internal_auth::{Caller, HEADER, InternalAuth, Verdict, require_caller};
use crate::rt::paths;
use crate::rt::phone::session::{PHONE_SESSIONS, SessionKind};
use crate::rt::phone::stream_tokens::PHONE_STREAM_TOKENS;
use crate::rt::phone::{PhoneState, audio_store, speech, stream, twilio};
use crate::rt::vault::VaultManager;

const MAX_PIN_FAILURES: i64 = 3;
const PROMPT_TTS_TIMEOUT_SEC: f64 = 7.0;

#[derive(Clone, Debug, Default)]
struct FormParams {
    entries: Vec<(String, Vec<String>)>,
}

impl FormParams {
    fn parse(raw: &str) -> Self {
        let mut entries: Vec<(String, Vec<String>)> = Vec::new();
        for segment in raw.split('&') {
            if segment.is_empty() {
                continue;
            }
            let (raw_name, raw_value) = match segment.split_once('=') {
                Some((n, v)) => (n, v),
                None => (segment, ""),
            };
            let name = percent_decode(raw_name);
            let value = percent_decode(raw_value);
            if let Some((_, values)) = entries.iter_mut().find(|(k, _)| k == &name) {
                values.push(value);
            } else {
                entries.push((name, vec![value]));
            }
        }
        Self { entries }
    }

    fn value(&self, key: &str) -> String {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, values)| values.last().cloned())
            .unwrap_or_default()
    }

    fn signature_params(&self) -> Vec<(String, Vec<String>)> {
        self.entries.clone()
    }
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push((hi * 16 + lo) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Python `html.escape(value, quote=True)`.
fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

fn xml_attr(name: &str, value: &str) -> String {
    format!(" {name}=\"{}\"", escape_html(value))
}

fn tag(name: &str, content: &str, attrs: &[(&str, &str)]) -> String {
    let attrs: String = attrs.iter().map(|(k, v)| xml_attr(k, v)).collect();
    format!("<{name}{attrs}>{content}</{name}>")
}

fn twiml(parts: &[String]) -> Response {
    let body = format!("<Response>{}</Response>", parts.concat());
    ([(header::CONTENT_TYPE, "application/xml")], body).into_response()
}

fn hangup() -> String {
    "<Hangup/>".to_string()
}

fn say(app_config: &Config, text: &str) -> String {
    let language = if app_config.locale == "en" {
        "en-US"
    } else {
        "ja-JP"
    };
    tag("Say", &escape_html(text), &[("language", language)])
}

fn reject() -> String {
    "<Reject/>".to_string()
}

fn hook_url(
    phone_config: &PhoneConfig,
    endpoint: &str,
    params: &[(&str, &str)],
) -> Result<String, String> {
    twilio::build_webhook_url(
        &phone_config.public_base_url,
        &format!("/api/webhooks/twilio/{endpoint}"),
        params,
        None,
    )
}

fn stream_ws_url(phone_config: &PhoneConfig) -> Result<String, String> {
    let base = phone_config.public_base_url.trim();
    let (scheme, rest) = base
        .split_once("://")
        .ok_or_else(|| "phone.public_base_url must be an absolute HTTP(S) URL".to_string())?;
    if (scheme != "http" && scheme != "https") || rest.is_empty() {
        return Err("phone.public_base_url must be an absolute HTTP(S) URL".to_string());
    }
    let end_auth = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = &rest[..end_auth];
    if netloc.is_empty() {
        return Err("phone.public_base_url must be an absolute HTTP(S) URL".to_string());
    }
    let rest_after_auth = &rest[end_auth..];
    let path_end = rest_after_auth
        .find(['?', '#'])
        .unwrap_or(rest_after_auth.len());
    let path = &rest_after_auth[..path_end];
    let ws_scheme = if scheme == "https" { "wss" } else { "ws" };
    Ok(format!("{ws_scheme}://{netloc}/api/webhooks/twilio/stream")).map(|url| {
        // Preserve a configured base path (urlsplit path minus trailing /).
        if path.is_empty() || path == "/" {
            url
        } else {
            let trimmed = path.trim_end_matches('/');
            format!("{ws_scheme}://{netloc}{trimmed}/api/webhooks/twilio/stream")
        }
    })
}

fn connect_stream(phone_config: &PhoneConfig, token: &str) -> Result<String, String> {
    let parameter = tag("Parameter", "", &[("name", "token"), ("value", token)]);
    let stream = tag(
        "Stream",
        &parameter,
        &[("url", &stream_ws_url(phone_config)?)],
    );
    Ok(tag("Connect", &stream, &[]))
}

fn pin_gather(phone_config: &PhoneConfig, prompt: &str) -> Result<String, String> {
    let action = hook_url(phone_config, "pin", &[])?;
    Ok(tag(
        "Gather",
        prompt,
        &[
            ("input", "dtmf"),
            ("numDigits", "4"),
            ("action", &action),
            ("actionOnEmptyResult", "true"),
            ("method", "POST"),
            ("timeout", "8"),
        ],
    ))
}

fn alert_gather(
    phone_config: &PhoneConfig,
    alert_id: &str,
    prompt: &str,
) -> Result<String, String> {
    let action = hook_url(
        phone_config,
        "voice",
        &[("alert", alert_id), ("phase", "choice")],
    )?;
    Ok(tag(
        "Gather",
        prompt,
        &[
            ("input", "dtmf"),
            ("numDigits", "1"),
            ("action", &action),
            ("actionOnEmptyResult", "true"),
            ("method", "POST"),
            ("timeout", "8"),
        ],
    ))
}

fn alert_speech(
    app_config: &Config,
    phone_config: &PhoneConfig,
    alert: &crate::rt::phone::alert::PhoneAlert,
) -> Result<String, String> {
    let token = alert.audio_token();
    if token.is_empty() {
        return Ok(say(app_config, &alert.spoken_text()));
    }
    let audio_url = twilio::build_webhook_url(
        &phone_config.public_base_url,
        &format!("/api/webhooks/twilio/audio/{token}.wav"),
        &[],
        None,
    )?;
    Ok(tag("Play", &escape_html(&audio_url), &[]))
}

fn pin_from_vault(state: &PhoneState, phone_config: &PhoneConfig) -> Option<String> {
    VaultManager::new(state.data_dir()).get("shared", &phone_config.pin_vault_key)
}

fn session_for_call(params: &FormParams) -> Option<crate::rt::phone::session::PhoneSession> {
    let call_sid = params.value("CallSid");
    if call_sid.is_empty() {
        None
    } else {
        PHONE_SESSIONS.get(&call_sid)
    }
}

fn terminal_call_status(status: &str) -> bool {
    let normalized = status.to_lowercase().replace('_', "-");
    matches!(
        normalized.as_str(),
        "completed" | "busy" | "failed" | "no-answer" | "canceled"
    )
}

fn json_error(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({ "detail": detail }))).into_response()
}

fn not_found() -> Response {
    json_error(StatusCode::NOT_FOUND, "Not found")
}

fn get_phone_config(app_config: &Config) -> Option<&PhoneConfig> {
    let phone = &app_config.phone;
    if !phone.enabled || phone.public_base_url.trim().is_empty() {
        None
    } else {
        Some(phone)
    }
}

async fn verified_request(
    state: &PhoneState,
    headers: &HeaderMap,
    path: &str,
    query: Option<&str>,
    body: &[u8],
) -> Result<(Config, PhoneConfig, FormParams), Response> {
    let app_config = state
        .config()
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))?;
    let phone_config = match get_phone_config(&app_config) {
        Some(config) => config.clone(),
        None => return Err(not_found()),
    };
    let params = FormParams::parse(&String::from_utf8_lossy(body));
    let raw_query = query.filter(|q| !q.is_empty());
    let public_url = twilio::build_webhook_url(&phone_config.public_base_url, path, &[], raw_query)
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))?;
    let (_, auth_token) = twilio::get_twilio_credentials_at(&phone_config, state.data_dir());
    let signature = headers
        .get("X-Twilio-Signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !twilio::validate_signature(
        auth_token.as_deref().unwrap_or(""),
        &public_url,
        &params.signature_params(),
        signature,
    ) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Invalid Twilio signature",
        ));
    }
    Ok((app_config, phone_config, params))
}

async fn play_text(
    state: &PhoneState,
    app_config: &Config,
    phone_config: &PhoneConfig,
    anima: &str,
    text: &str,
    cache_key: Option<&str>,
) -> String {
    let link_placeholder = t("phone.link_placeholder", &[]);
    let animas_dir = paths::animas_dir_in(state.data_dir());
    let tts_config = speech::load_per_anima_voice(&animas_dir, anima, &app_config.voice);
    let tts_provider = tts_config.provider.clone();
    let synthesized = tokio::time::timeout(
        Duration::from_secs_f64(PROMPT_TTS_TIMEOUT_SEC),
        speech::synthesize_speech_at(
            state.data_dir(),
            anima,
            text,
            &app_config.voice,
            cache_key,
            400,
            Some(&link_placeholder),
        ),
    )
    .await;
    if let Ok(Ok(audio)) = synthesized
        && let Ok(token) = audio_store::PHONE_AUDIO_STORE.put(&audio)
        && let Ok(url) = twilio::build_webhook_url(
            &phone_config.public_base_url,
            &format!("/api/webhooks/twilio/audio/{token}.wav"),
            &[],
            None,
        )
    {
        return tag("Play", &escape_html(&url), &[]);
    }
    let spoken = speech::prepare_speech_at(
        text,
        Some(&tts_provider),
        Some(&link_placeholder),
        Some(400),
        Some(state.data_dir()),
    )
    .map(|s| s.spoken)
    .unwrap_or_else(|_| text.to_string());
    say(app_config, &spoken)
}

async fn play_key(
    state: &PhoneState,
    app_config: &Config,
    phone_config: &PhoneConfig,
    key: &str,
    extra: &[(&str, &str)],
) -> String {
    let text = t(key, extra);
    let cache_key = format!("{}:{key}:{text}", app_config.locale);
    play_text(
        state,
        app_config,
        phone_config,
        &phone_config.anima,
        &text,
        Some(&cache_key),
    )
    .await
}

async fn voice(State(state): State<PhoneState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_string();
    let raw_query = parts.uri.query().unwrap_or("").to_string();
    let body_bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
    let (app_config, phone_config, params) = match verified_request(
        &state,
        &parts.headers,
        &path,
        (!raw_query.is_empty()).then_some(raw_query.as_str()),
        &body_bytes,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let call_sid = params.value("CallSid");
    if call_sid.is_empty() {
        return twiml(&[hangup()]);
    }

    let query = FormParams::parse(&raw_query);
    let alert_id = query.value("alert");
    let phase = query.value("phase");
    if !alert_id.is_empty() {
        let Some(alert) = state.get_alert(&alert_id) else {
            return twiml(&[hangup()]);
        };
        let snapshot = alert.snapshot();
        let alert_speech = match alert_speech(&app_config, &phone_config, &alert) {
            Ok(s) => s,
            Err(_) => return twiml(&[hangup()]),
        };
        if snapshot.anima != phone_config.anima
            || (snapshot.audio_token.is_empty() && snapshot.spoken_text.is_empty())
        {
            return twiml(&[hangup()]);
        }

        let session = match PHONE_SESSIONS.get(&call_sid) {
            Some(session) => {
                if session.kind != SessionKind::Alert
                    || session.alert_id.as_deref() != Some(alert_id.as_str())
                {
                    return twiml(&[hangup()]);
                }
                session
            }
            None => match PHONE_SESSIONS.create(
                &call_sid,
                &phone_config.anima,
                SessionKind::Alert,
                Some(&alert_id),
            ) {
                Ok(session) => session,
                Err(_) => return twiml(&[hangup()]),
            },
        };

        if phase == "choice" {
            let digit = params.value("Digits");
            if digit == "1" {
                PHONE_SESSIONS.update(&call_sid, |s| s.acknowledged = true);
                state.acknowledge_alert(&alert_id);
                let ack =
                    play_key(&state, &app_config, &phone_config, "phone.alert_ack", &[]).await;
                return twiml(&[ack, hangup()]);
            }
            if digit == "2" {
                PHONE_SESSIONS.update(&call_sid, |s| s.acknowledged = true);
                state.acknowledge_alert(&alert_id);
                let pin_prompt =
                    play_key(&state, &app_config, &phone_config, "phone.pin_prompt", &[]).await;
                return match pin_gather(&phone_config, &pin_prompt) {
                    Ok(gather) => twiml(&[gather]),
                    Err(_) => twiml(&[hangup()]),
                };
            }
            if digit.is_empty() {
                if session.alert_repeat_done {
                    return twiml(&[hangup()]);
                }
                PHONE_SESSIONS.update(&call_sid, |s| s.alert_repeat_done = true);
                return match alert_gather(&phone_config, &alert_id, &alert_speech) {
                    Ok(gather) => twiml(&[gather]),
                    Err(_) => twiml(&[hangup()]),
                };
            }
            let invalid_prompt = play_key(
                &state,
                &app_config,
                &phone_config,
                "phone.alert_invalid_choice",
                &[],
            )
            .await;
            let choice_prompt = play_key(
                &state,
                &app_config,
                &phone_config,
                "phone.alert_choice",
                &[("anima", &phone_config.anima)],
            )
            .await;
            return match alert_gather(
                &phone_config,
                &alert_id,
                &format!("{invalid_prompt}{choice_prompt}"),
            ) {
                Ok(gather) => twiml(&[gather]),
                Err(_) => twiml(&[hangup()]),
            };
        }

        let choice_prompt = play_key(
            &state,
            &app_config,
            &phone_config,
            "phone.alert_choice",
            &[("anima", &phone_config.anima)],
        )
        .await;
        return match alert_gather(
            &phone_config,
            &alert_id,
            &format!("{alert_speech}{choice_prompt}"),
        ) {
            Ok(gather) => twiml(&[gather, alert_speech, hangup()]),
            Err(_) => twiml(&[hangup()]),
        };
    }

    let direction = params.value("Direction").to_lowercase();
    if direction == "inbound" {
        let caller = params.value("From").trim().to_string();
        if !phone_config.owner_numbers.contains(&caller) {
            return twiml(&[reject()]);
        }
        let _ = PHONE_SESSIONS.create(&call_sid, &phone_config.anima, SessionKind::Inbound, None);
        let pin_prompt =
            play_key(&state, &app_config, &phone_config, "phone.pin_prompt", &[]).await;
        return match pin_gather(&phone_config, &pin_prompt) {
            Ok(gather) => twiml(&[gather]),
            Err(_) => twiml(&[hangup()]),
        };
    }

    twiml(&[hangup()])
}

async fn pin(State(state): State<PhoneState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_string();
    let raw_query = parts.uri.query().unwrap_or("").to_string();
    let body_bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
    let (app_config, phone_config, params) = match verified_request(
        &state,
        &parts.headers,
        &path,
        (!raw_query.is_empty()).then_some(raw_query.as_str()),
        &body_bytes,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(session) = session_for_call(&params) else {
        return twiml(&[hangup()]);
    };

    let supplied_pin = params.value("Digits");
    let stored_pin = pin_from_vault(&state, &phone_config);
    let valid_pin = stored_pin.as_deref().is_some_and(|stored| {
        is_four_digits(stored)
            && is_four_digits(&supplied_pin)
            && constant_time_eq(stored.as_bytes(), supplied_pin.as_bytes())
    });
    if !valid_pin {
        let failures = session.pin_failures + 1;
        PHONE_SESSIONS.update(&session.call_sid, |s| s.pin_failures = failures);
        if failures >= MAX_PIN_FAILURES {
            let locked =
                play_key(&state, &app_config, &phone_config, "phone.pin_locked", &[]).await;
            return twiml(&[locked, hangup()]);
        }
        let invalid = play_key(&state, &app_config, &phone_config, "phone.pin_invalid", &[]).await;
        let prompt = play_key(&state, &app_config, &phone_config, "phone.pin_prompt", &[]).await;
        return match pin_gather(&phone_config, &prompt) {
            Ok(gather) => twiml(&[invalid, gather]),
            Err(_) => twiml(&[hangup()]),
        };
    }

    PHONE_SESSIONS.update(&session.call_sid, |s| {
        s.authenticated = true;
        s.pin_failures = 0;
    });
    PHONE_STREAM_TOKENS.revoke_for_call(&session.call_sid);
    let token = match state.stream_token_override() {
        Some(token) => PHONE_STREAM_TOKENS.issue_with_token(&session.call_sid, token),
        None => PHONE_STREAM_TOKENS.issue(&session.call_sid),
    };
    let token = match token {
        Ok(token) => token,
        Err(_) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
    };
    match connect_stream(&phone_config, &token) {
        Ok(connect) => twiml(&[connect]),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

fn is_four_digits(value: &str) -> bool {
    value.len() == 4 && value.bytes().all(|b| b.is_ascii_digit())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

async fn status(State(state): State<PhoneState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_string();
    let raw_query = parts.uri.query().unwrap_or("").to_string();
    let body_bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
    let (_app_config, _phone_config, params) = match verified_request(
        &state,
        &parts.headers,
        &path,
        (!raw_query.is_empty()).then_some(raw_query.as_str()),
        &body_bytes,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let call_sid = params.value("CallSid");
    let call_status = params.value("CallStatus").to_lowercase().replace('_', "-");
    if !call_sid.is_empty() && terminal_call_status(&call_status) {
        let session = PHONE_SESSIONS.get(&call_sid);
        let query = FormParams::parse(&raw_query);
        let query_alert = query.value("alert");
        let alert_id = if !query_alert.is_empty() {
            query_alert
        } else {
            session
                .as_ref()
                .and_then(|s| s.alert_id.clone())
                .unwrap_or_default()
        };
        if !alert_id.is_empty() {
            state.notify_call_status(&alert_id, &call_sid, &call_status);
        }
        PHONE_STREAM_TOKENS.revoke_for_call(&call_sid);
        PHONE_SESSIONS.discard(&call_sid);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn audio(State(state): State<PhoneState>, Path(filename): Path<String>) -> Response {
    let app_config = match state.config() {
        Ok(config) => config,
        Err(_) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
    };
    if get_phone_config(&app_config).is_none() {
        return not_found();
    }
    let Some(token) = filename.strip_suffix(".wav") else {
        return json_error(StatusCode::NOT_FOUND, "Audio not found");
    };
    let Some(audio_bytes) = audio_store::PHONE_AUDIO_STORE.get(token) else {
        return json_error(StatusCode::NOT_FOUND, "Audio not found");
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "audio/wav"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        audio_bytes,
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct AlertRequest {
    anima: String,
    subject: String,
    body: String,
}

fn internal_caller(
    state: &PhoneState,
    app_config: &Config,
    auth: Option<&InternalAuth>,
    header_value: Option<&str>,
) -> Result<Option<Caller>, Response> {
    let Some(auth) = auth else {
        return Ok(None);
    };
    let mode = state.internal_auth_mode(app_config);
    match require_caller(auth, &mode, header_value) {
        Verdict::Denied => Err(json_error(
            StatusCode::UNAUTHORIZED,
            &t("server.internal_auth_required", &[]),
        )),
        Verdict::AllowedLogged => Ok(None),
        Verdict::Allowed(caller) => Ok(caller),
    }
}

fn ensure_self(
    app_config: &Config,
    caller: Option<&Caller>,
    claimed: &str,
) -> Result<(), Response> {
    let caller = match caller {
        Some(c) => c,
        None => return Ok(()),
    };
    match caller {
        Caller::Operator => Ok(()),
        Caller::Anima(name) => {
            if !claimed.is_empty() && claimed == name {
                return Ok(());
            }
            // v1 `internal_authz_denied` allows in log mode.
            let mode = app_config.server.internal_api_auth.as_str();
            if mode == "log" {
                return Ok(());
            }
            let detail = t(
                "server.internal_identity_mismatch",
                &[("caller", name), ("claimed", claimed)],
            );
            Err(json_error(StatusCode::FORBIDDEN, &detail))
        }
    }
}

async fn internal_phone_alert(
    State(state): State<PhoneState>,
    headers: HeaderMap,
    Json(body): Json<AlertRequest>,
) -> Response {
    let app_config = match state.config() {
        Ok(config) => config,
        Err(_) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
    };
    let header_value = headers.get(HEADER).and_then(|v| v.to_str().ok());
    let caller = match internal_caller(
        &state,
        &app_config,
        state.internal_auth().map(|a| a.as_ref()),
        header_value,
    ) {
        Ok(caller) => caller,
        Err(resp) => return resp,
    };
    if let Err(resp) = ensure_self(&app_config, caller.as_ref(), &body.anima) {
        return resp;
    }

    if !app_config.phone.enabled {
        return Json(json!({
            "status": "skipped",
            "reason": "phone channel is disabled"
        }))
        .into_response();
    }
    if body.anima != app_config.phone.anima {
        return Json(json!({
            "status": "skipped",
            "reason": "Anima is not the configured phone target"
        }))
        .into_response();
    }
    match state
        .start_alert(
            &body.anima,
            &body.subject,
            &body.body,
            Some(&app_config.phone),
        )
        .await
    {
        Ok(_) => Json(json!({ "status": "calling" })).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "error",
                "reason": "phone alert could not be started"
            })),
        )
            .into_response(),
    }
}

/// Router for PH1 phone routes, including signed Twilio webhooks and the
/// internal alert endpoint.
pub fn router(state: PhoneState) -> Router {
    Router::new()
        .route("/api/webhooks/twilio/voice", post(voice))
        .route("/api/webhooks/twilio/stream", get(stream::ws))
        .route("/api/webhooks/twilio/pin", post(pin))
        .route("/api/webhooks/twilio/status", post(status))
        .route("/api/webhooks/twilio/audio/{filename}", get(audio))
        .route("/api/internal/phone/alert", post(internal_phone_alert))
        .with_state(state)
}
