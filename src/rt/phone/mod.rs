//! Phone channel runtime port (PH1: urgent outbound alerts and the Twilio
//! webhooks they depend on). v1 sources: `core/phone/*`,
//! `core/voice/{speech_text,voice_config,tts_irodori,audio_codec}.py`,
//! `server/routes/phone.py` and the internal phone alert route.
pub mod alert;
pub mod audio_store;
pub mod routes;
pub mod session;
pub mod speech;
pub mod stream;
pub mod stream_tokens;
pub mod twilio;
pub mod urgent;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use crate::rt::config::{Config, load_config};
use crate::rt::internal_auth::InternalAuth;

type SleepFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type SleepFn = Arc<dyn Fn(f64) -> SleepFuture + Send + Sync>;
type NowFn = Arc<dyn Fn() -> f64 + Send + Sync>;

/// Injectable monotonic clock and sleeper used by the alert retry loop and
/// alert retention pruning (v1 uses `time.monotonic` + `asyncio.sleep`).
#[derive(Clone)]
pub struct AlertClock {
    now_fn: NowFn,
    sleep_fn: SleepFn,
}

impl AlertClock {
    pub fn new(
        now_fn: impl Fn() -> f64 + Send + Sync + 'static,
        sleep_fn: impl Fn(f64) -> SleepFuture + Send + Sync + 'static,
    ) -> Self {
        Self {
            now_fn: Arc::new(now_fn),
            sleep_fn: Arc::new(sleep_fn),
        }
    }

    pub fn real() -> Self {
        Self::new(
            || {
                // SystemTime monotonic enough for retention; elapsed is not
                // required across process restarts (alerts are in-memory).
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64()
            },
            |secs| {
                Box::pin(async move {
                    if secs.is_finite() && secs > 0.0 {
                        tokio::time::sleep(std::time::Duration::from_secs_f64(secs)).await;
                    }
                })
            },
        )
    }

    pub fn now(&self) -> f64 {
        (self.now_fn)()
    }

    pub async fn sleep(&self, secs: f64) {
        (self.sleep_fn)(secs).await
    }
}

impl Default for AlertClock {
    fn default() -> Self {
        Self::real()
    }
}

/// Shared runtime state passed to the phone routes and alert task.
///
/// Default instances load `{data_dir}/config.json` on each request through
/// `load_config`; tests can override the config and Twilio API base URL.
#[derive(Clone)]
pub struct PhoneState {
    data_dir: PathBuf,
    config_override: Option<Arc<Config>>,
    internal_auth: Option<Arc<InternalAuth>>,
    internal_auth_mode: Option<String>,
    twilio_api_base_url: Option<String>,
    stream_token_override: Option<String>,
    clock: AlertClock,
    app: Option<Arc<crate::App>>,
    vad: Option<stream::PhoneVad>,
}

impl PhoneState {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            config_override: None,
            internal_auth: None,
            internal_auth_mode: None,
            twilio_api_base_url: None,
            stream_token_override: None,
            clock: AlertClock::real(),
            app: None,
            vad: None,
        }
    }

    pub fn with_config(mut self, config: Config) -> Self {
        self.config_override = Some(Arc::new(config));
        self
    }

    pub fn with_internal_auth(mut self, auth: InternalAuth) -> Self {
        self.internal_auth = Some(Arc::new(auth));
        self
    }

    pub fn with_internal_auth_mode(mut self, mode: impl Into<String>) -> Self {
        self.internal_auth_mode = Some(mode.into());
        self
    }

    pub fn with_twilio_base_url(mut self, base: impl Into<String>) -> Self {
        self.twilio_api_base_url = Some(base.into());
        self
    }

    pub fn with_stream_token_override(mut self, token: impl Into<String>) -> Self {
        self.stream_token_override = Some(token.into());
        self
    }

    pub fn with_alert_clock(mut self, clock: AlertClock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_app(mut self, app: Arc<crate::App>) -> Self {
        self.app = Some(app);
        self
    }

    pub fn with_vad(mut self, vad: stream::PhoneVad) -> Self {
        self.vad = Some(vad);
        self
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    pub fn config(&self) -> anyhow::Result<Config> {
        if let Some(config) = &self.config_override {
            return Ok((**config).clone());
        }
        load_config(Some(self.data_dir.as_path()))
    }

    pub fn internal_auth(&self) -> Option<&Arc<InternalAuth>> {
        self.internal_auth.as_ref()
    }

    pub fn internal_auth_mode(&self, config: &Config) -> String {
        self.internal_auth_mode
            .clone()
            .unwrap_or_else(|| config.server.internal_api_auth.clone())
    }

    pub fn twilio_api_base_url(&self) -> Option<&str> {
        self.twilio_api_base_url.as_deref()
    }

    pub fn stream_token_override(&self) -> Option<&str> {
        self.stream_token_override.as_deref()
    }

    pub fn alert_clock(&self) -> &AlertClock {
        &self.clock
    }

    pub fn app(&self) -> Option<&Arc<crate::App>> {
        self.app.as_ref()
    }

    pub fn vad(&self) -> Option<stream::PhoneVad> {
        self.vad.clone()
    }
}

impl Default for PhoneState {
    fn default() -> Self {
        Self::new(crate::rt::paths::data_dir())
    }
}

impl PhoneState {
    pub fn get_alert(&self, alert_id: &str) -> Option<Arc<alert::PhoneAlert>> {
        alert::get_alert_with_clock(alert_id, &self.clock)
    }

    pub async fn start_alert(
        &self,
        anima: &str,
        subject: &str,
        body: &str,
        phone_config: Option<&crate::rt::config::PhoneConfig>,
    ) -> Result<String, String> {
        alert::start_alert_with_state(self, anima, subject, body, phone_config).await
    }

    pub fn acknowledge_alert(&self, alert_id: &str) {
        if let Some(alert) = self.get_alert(alert_id) {
            alert.acknowledge();
        }
    }

    pub fn notify_call_status(&self, alert_id: &str, call_sid: &str, status: &str) {
        if let Some(alert) = self.get_alert(alert_id) {
            alert::notify_alert_call_status(&alert, call_sid, status);
        }
    }

    pub async fn wait_for_alert(&self, alert_id: &str) {
        if let Some(alert) = self.get_alert(alert_id) {
            alert::wait_alert_task(&alert).await;
        }
    }
}

// The runtime server mounts `routes::router` on TCP (server WP). It is not mounted on the
// read-only preview server, which runs on the production DATA.
#[cfg(test)]
pub use routes::router;

#[cfg(test)]
mod stream_tests;
#[cfg(test)]
mod tests;
