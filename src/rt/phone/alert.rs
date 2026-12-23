//! Port of v1 `core/phone/alert.py`: urgent outbound alerts with
//! acknowledgement-aware retries, TTS preparation and call-status tracking.
use base64::Engine as _;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::rt::assets::t;
use crate::rt::config::{PhoneConfig, VoiceConfig};
use crate::rt::paths;
use crate::rt::phone::{AlertClock, PhoneState, audio_store, speech, twilio};

pub const ALERT_RETENTION_SEC: f64 = 3600.0;
pub const ALERT_TTS_TIMEOUT_SEC: f64 = 30.0;
pub const TERMINAL_CALL_STATUSES: [&str; 5] =
    ["completed", "busy", "failed", "no-answer", "canceled"];

/// Shared mutable alert event: `set` flag plus a Notify permit so a `set`
/// racing with `wait` still wakes the waiter.
struct AlertEvent {
    set: bool,
    notify: Arc<Notify>,
}

struct SharedAlertEvent {
    inner: Mutex<AlertEvent>,
}

impl SharedAlertEvent {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(AlertEvent {
                set: false,
                notify: Arc::new(Notify::new()),
            }),
        })
    }
    fn set_event(&self) {
        let notify = {
            let mut e = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            e.set = true;
            e.notify.clone()
        };
        notify.notify_one();
    }
    async fn wait(&self) {
        loop {
            let notify = {
                let e = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if e.set {
                    return;
                }
                e.notify.clone()
            };
            notify.notified().await;
        }
    }
}

struct AlertInner {
    attempts: i64,
    acknowledged: bool,
    audio_token: String,
    spoken_text: String,
    task: Option<JoinHandle<()>>,
    attempt_event: Option<Arc<SharedAlertEvent>>,
    attempt_creating: bool,
    attempt_call_sids: HashSet<String>,
    completed_call_sids: HashSet<String>,
    finished: bool,
}

pub struct PhoneAlert {
    pub alert_id: String,
    pub anima: String,
    pub config: PhoneConfig,
    pub created_at: f64,
    inner: Mutex<AlertInner>,
}

#[derive(Clone, Debug)]
pub struct AlertSnapshot {
    pub alert_id: String,
    pub anima: String,
    pub config: PhoneConfig,
    pub created_at: f64,
    pub attempts: i64,
    pub acknowledged: bool,
    pub audio_token: String,
    pub spoken_text: String,
    pub finished: bool,
}

impl PhoneAlert {
    fn new(alert_id: String, anima: String, config: PhoneConfig, created_at: f64) -> Self {
        Self {
            alert_id,
            anima,
            config,
            created_at,
            inner: Mutex::new(AlertInner {
                attempts: 0,
                acknowledged: false,
                audio_token: String::new(),
                spoken_text: String::new(),
                task: None,
                attempt_event: None,
                attempt_creating: false,
                attempt_call_sids: HashSet::new(),
                completed_call_sids: HashSet::new(),
                finished: false,
            }),
        }
    }

    pub fn snapshot(&self) -> AlertSnapshot {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        AlertSnapshot {
            alert_id: self.alert_id.clone(),
            anima: self.anima.clone(),
            config: self.config.clone(),
            created_at: self.created_at,
            attempts: inner.attempts,
            acknowledged: inner.acknowledged,
            audio_token: inner.audio_token.clone(),
            spoken_text: inner.spoken_text.clone(),
            finished: inner.finished,
        }
    }

    pub fn attempts(&self) -> i64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .attempts
    }

    pub fn acknowledged(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .acknowledged
    }

    pub fn audio_token(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .audio_token
            .clone()
    }

    pub fn spoken_text(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .spoken_text
            .clone()
    }

    pub fn attempt_call_sids(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.attempt_call_sids.iter().cloned().collect()
    }

    pub fn completed_call_sids(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.completed_call_sids.iter().cloned().collect()
    }

    pub fn finished(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished
    }

    pub fn acknowledge(&self) {
        let event = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.acknowledged = true;
            inner.attempt_event.clone()
        };
        if let Some(event) = event {
            event.set_event();
        }
    }
}

static ALERTS: LazyLock<Mutex<HashMap<String, Arc<PhoneAlert>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn token_urlsafe(n: usize) -> String {
    let mut bytes = Vec::with_capacity(n);
    while bytes.len() < n {
        bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes[..n])
}

fn prune_alerts_with_clock(clock: &AlertClock) {
    let now = clock.now();
    let mut alerts = ALERTS.lock().unwrap_or_else(|e| e.into_inner());
    let stale: Vec<String> = alerts
        .iter()
        .filter(|(_, alert)| {
            let inner = alert.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.finished && now - alert.created_at > ALERT_RETENTION_SEC
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in stale {
        alerts.remove(&id);
    }
}

fn prune_alerts() {
    prune_alerts_with_clock(&AlertClock::real());
}

pub fn get_alert_with_clock(alert_id: &str, clock: &AlertClock) -> Option<Arc<PhoneAlert>> {
    prune_alerts_with_clock(clock);
    ALERTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(alert_id)
        .cloned()
}

/// Register a pre-populated alert record (fixture and deterministic tests).
pub fn register_alert(
    alert_id: &str,
    anima: &str,
    config: PhoneConfig,
    spoken_text: &str,
    audio_token: &str,
    created_at: f64,
) -> Arc<PhoneAlert> {
    prune_alerts_with_clock(&AlertClock::real());
    let alert = Arc::new(PhoneAlert::new(
        alert_id.to_string(),
        anima.to_string(),
        config,
        created_at,
    ));
    {
        let mut inner = alert.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.spoken_text = spoken_text.to_string();
        inner.audio_token = audio_token.to_string();
    }
    ALERTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(alert_id.to_string(), alert.clone());
    alert
}

pub fn get_alert(alert_id: &str) -> Option<Arc<PhoneAlert>> {
    get_alert_with_clock(alert_id, &AlertClock::real())
}

pub async fn start_alert_with_state(
    state: &PhoneState,
    anima: &str,
    subject: &str,
    body: &str,
    phone_config: Option<&PhoneConfig>,
) -> Result<String, String> {
    let app_config = state.config().map_err(|e| e.to_string())?;
    let config = phone_config
        .cloned()
        .unwrap_or_else(|| app_config.phone.clone());
    if !config.enabled {
        return Err("Phone channel is disabled".to_string());
    }
    if anima != config.anima {
        return Err("Phone channel is configured for a different Anima".to_string());
    }
    if !(config.public_base_url.trim() != ""
        && config.from_number.trim() != ""
        && config.owner_numbers.iter().any(|n| !n.trim().is_empty()))
    {
        return Err(
            "Phone alerts require a public URL, a caller number and an owner number".to_string(),
        );
    }
    state.get_alert_with_clock_for_prune();
    let alert_id = token_urlsafe(18);
    let alert = Arc::new(PhoneAlert::new(
        alert_id.clone(),
        anima.to_string(),
        config,
        state.alert_clock().now(),
    ));
    ALERTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(alert_id.clone(), alert.clone());
    let state_clone = state.clone();
    let alert_for_task = alert.clone();
    let subject = subject.to_string();
    let body = body.to_string();
    let voice_config = app_config.voice.clone();
    let locale = app_config.locale.clone();
    let handle = tokio::spawn(async move {
        run_alert(
            state_clone,
            alert_for_task,
            subject,
            body,
            voice_config,
            locale,
        )
        .await;
    });
    alert.inner.lock().unwrap_or_else(|e| e.into_inner()).task = Some(handle);
    Ok(alert_id)
}

impl PhoneState {
    fn get_alert_with_clock_for_prune(&self) {
        prune_alerts_with_clock(self.alert_clock());
    }
}

pub async fn start_alert(
    anima: &str,
    subject: &str,
    body: &str,
    phone_config: Option<&PhoneConfig>,
) -> Result<String, String> {
    let state = PhoneState::new(paths::data_dir());
    start_alert_with_state(&state, anima, subject, body, phone_config).await
}

async fn run_alert(
    state: PhoneState,
    alert: Arc<PhoneAlert>,
    subject: String,
    body: String,
    voice_config: VoiceConfig,
    locale: String,
) {
    let result = run_alert_inner(&state, &alert, &subject, &body, &voice_config, &locale).await;
    if let Err(_e) = result {
        // Deliberately generic: provider errors can contain request details.
    }
    alert
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .finished = true;
}

async fn run_alert_inner(
    state: &PhoneState,
    alert: &Arc<PhoneAlert>,
    subject: &str,
    body: &str,
    voice_config: &VoiceConfig,
    locale: &str,
) -> Result<(), String> {
    let _ = locale; // v1 passes locale to i18n; embedded assets are ja-only.
    let alert_text = t(
        "phone.alert_intro",
        &[
            ("anima", &alert.anima),
            ("subject", subject),
            ("body", body),
        ],
    );
    let link_placeholder = t("phone.link_placeholder", &[]);
    let prepared = speech::prepare_speech_at(
        &alert_text,
        None,
        Some(&link_placeholder),
        Some(400),
        Some(&state.data_dir),
    )?;
    {
        let mut inner = alert.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.spoken_text = prepared.spoken;
    }
    let synthesis = tokio::time::timeout(
        Duration::from_secs_f64(ALERT_TTS_TIMEOUT_SEC),
        speech::synthesize_speech_at(
            &state.data_dir,
            &alert.anima,
            &alert_text,
            voice_config,
            None,
            400,
            Some(&link_placeholder),
        ),
    )
    .await;
    if let Ok(Ok(audio)) = synthesis
        && let Ok(token) = audio_store::PHONE_AUDIO_STORE.put(&audio)
    {
        alert
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .audio_token = token;
    }

    let max_attempts = alert.config.alert_max_attempts;
    for attempt in 1..=max_attempts {
        if alert.acknowledged() {
            break;
        }
        let event = SharedAlertEvent::new();
        {
            let mut inner = alert.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.attempts = attempt;
            inner.attempt_call_sids.clear();
            inner.attempt_event = Some(event.clone());
            inner.attempt_creating = true;
        }

        let client = match twilio::create_twilio_client_at(
            &alert.config,
            &state.data_dir,
            state.twilio_api_base_url(),
        ) {
            Ok(client) => client,
            Err(_) => {
                event.set_event();
                if attempt < max_attempts && !alert.acknowledged() {
                    state
                        .alert_clock()
                        .sleep(alert.config.alert_retry_interval_sec)
                        .await;
                }
                continue;
            }
        };

        let voice_url = twilio::build_webhook_url(
            &alert.config.public_base_url,
            "/api/webhooks/twilio/voice",
            &[("alert", alert.alert_id.as_str())],
            None,
        )?;
        let status_url = twilio::build_webhook_url(
            &alert.config.public_base_url,
            "/api/webhooks/twilio/status",
            &[("alert", alert.alert_id.as_str())],
            None,
        )?;
        for number in &alert.config.owner_numbers {
            if alert.acknowledged() {
                break;
            }
            let result = match client
                .create_call(number, &alert.config.from_number, &voice_url, &status_url)
                .await
            {
                Ok(result) => result,
                Err(_) => continue,
            };
            let sid = match result.get("sid") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Number(n)) => n.to_string(),
                Some(serde_json::Value::Bool(b)) => b.to_string(),
                Some(v) if !v.is_null() => v.to_string(),
                _ => String::new(),
            };
            if !sid.is_empty() {
                let mut inner = alert.inner.lock().unwrap_or_else(|e| e.into_inner());
                if !inner.completed_call_sids.contains(&sid) {
                    inner.attempt_call_sids.insert(sid);
                }
            }
        }

        {
            let mut inner = alert.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.attempt_creating = false;
            if inner.attempt_call_sids.is_empty() {
                event.set_event();
            }
        }
        if attempt < max_attempts && !alert.acknowledged() {
            event.wait().await;
            if !alert.acknowledged() {
                state
                    .alert_clock()
                    .sleep(alert.config.alert_retry_interval_sec)
                    .await;
            }
        }
    }
    Ok(())
}

pub fn acknowledge_alert_with_clock(alert_id: &str, clock: &AlertClock) {
    if let Some(alert) = get_alert_with_clock(alert_id, clock) {
        alert.acknowledge();
    }
}

pub fn acknowledge_alert(alert_id: &str) {
    acknowledge_alert_with_clock(alert_id, &AlertClock::real());
}

pub fn notify_alert_call_status(alert: &Arc<PhoneAlert>, call_sid: &str, status: &str) {
    if !TERMINAL_CALL_STATUSES.contains(&status.to_lowercase().as_str()) || call_sid.is_empty() {
        return;
    }
    let event = {
        let mut inner = alert.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.completed_call_sids.insert(call_sid.to_string());
        let mut notify = None;
        if inner.attempt_call_sids.remove(call_sid)
            && !inner.attempt_creating
            && inner.attempt_call_sids.is_empty()
        {
            notify = inner.attempt_event.clone();
        }
        notify
    };
    if let Some(event) = event {
        event.set_event();
    }
}

pub fn notify_call_status(alert_id: &str, call_sid: &str, status: &str) {
    if let Some(alert) = get_alert(alert_id) {
        notify_alert_call_status(&alert, call_sid, status);
    }
}

pub async fn wait_alert_task(alert: &Arc<PhoneAlert>) {
    let handle = alert
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .task
        .take();
    if let Some(handle) = handle {
        let _ = handle.await;
    }
}

pub async fn wait_for_alert(alert_id: &str) {
    if let Some(alert) = get_alert(alert_id) {
        wait_alert_task(&alert).await;
    }
}

pub async fn clear_alerts() {
    let alerts: Vec<Arc<PhoneAlert>> = {
        let mut map = ALERTS.lock().unwrap_or_else(|e| e.into_inner());
        map.drain().map(|(_, a)| a).collect()
    };
    let mut handles = Vec::new();
    for alert in alerts {
        let handle = alert
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .task
            .take();
        if let Some(handle) = handle {
            handle.abort();
            handles.push(handle);
        }
    }
    for handle in handles {
        let _ = handle.await;
    }
}

pub fn clear_alerts_now() {
    let alerts: Vec<Arc<PhoneAlert>> = {
        let mut map = ALERTS.lock().unwrap_or_else(|e| e.into_inner());
        map.drain().map(|(_, a)| a).collect()
    };
    for alert in alerts {
        if let Some(handle) = alert
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .task
            .take()
        {
            handle.abort();
        }
    }
}
