//! Per-event Slack inbound handler (`events_api` envelope → inbox / board / activity).
//!
//! This is the SL1 surface consumed by the SL2 Socket Mode loop. It deliberately does not
//! own the Socket Mode connection or interactive payload handling.

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::rt::activity::Clock;
use crate::rt::config::{Config, load_config};
use crate::rt::messenger::{ExternalReceive, Messenger};
use crate::rt::model::Message;
use crate::rt::state::now_local;

use super::dedupe::DedupState;
use super::text::{
    alias_user_ids, build_slack_annotation, cached_user_name, detect_external_addressees,
    detect_mention_intent, detect_plain_anima_mentions, detect_slack_intent, event_str,
    fetch_thread_context, json_truthy, mentions_registered_bot, resolve_channel_name,
    resolve_slack_mentions,
};

const SHARED_HANDLER: &str = "__shared__";

/// Runtime dependencies for SL1. SL2 owns construction and calls [`handle_event`] per
/// `events_api` event, passing the app that received it.
#[derive(Clone)]
pub struct SlackInboundState {
    data_dir: PathBuf,
    clock: Clock,
    monotonic_secs: Arc<dyn Fn() -> f64 + Send + Sync>,
    id_source: Arc<dyn Fn() -> String + Send + Sync>,
    slack_base_url: Option<String>,
    dedupe: Arc<Mutex<DedupState>>,
    board_dedupe: Arc<Mutex<DedupState>>,
    bot_user_ids: Arc<Mutex<IndexMap<String, String>>>,
    pub(crate) user_names: Arc<Mutex<IndexMap<String, String>>>,
    pub(crate) channel_names: Arc<Mutex<IndexMap<String, String>>>,
    pub(crate) plain_anima_names: Arc<Mutex<(f64, Vec<String>)>>,
}

impl SlackInboundState {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            clock: Arc::new(now_local),
            monotonic_secs: Arc::new(monotonic_now_secs),
            id_source: Arc::new(random_hex16),
            slack_base_url: None,
            dedupe: Arc::new(Mutex::new(DedupState::default())),
            board_dedupe: Arc::new(Mutex::new(DedupState::default())),
            bot_user_ids: Arc::new(Mutex::new(IndexMap::new())),
            user_names: Arc::new(Mutex::new(IndexMap::new())),
            channel_names: Arc::new(Mutex::new(IndexMap::new())),
            plain_anima_names: Arc::new(Mutex::new((0.0, Vec::new()))),
        }
    }

    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> DateTime<FixedOffset> + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self
    }

    pub fn with_clock_arc(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_monotonic<F>(mut self, monotonic_secs: F) -> Self
    where
        F: Fn() -> f64 + Send + Sync + 'static,
    {
        self.monotonic_secs = Arc::new(monotonic_secs);
        self
    }

    /// Override IDs that v1 draws from `uuid4`/`secrets` (board records, timeline items).
    pub fn with_id_source<F>(mut self, id_source: F) -> Self
    where
        F: Fn() -> String + Send + Sync + 'static,
    {
        self.id_source = Arc::new(id_source);
        self
    }

    pub fn with_slack_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.slack_base_url = Some(base_url.into());
        self
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    pub fn monotonic_secs(&self) -> f64 {
        (self.monotonic_secs)()
    }

    pub fn next_id(&self) -> String {
        (self.id_source)()
    }

    pub(crate) fn slack_base_url(&self) -> Option<&str> {
        self.slack_base_url.as_deref()
    }

    pub fn register_bot_user(&self, name: impl Into<String>, user_id: impl Into<String>) {
        let mut bots = self.bot_user_ids.lock().unwrap_or_else(|e| e.into_inner());
        bots.insert(name.into(), user_id.into());
    }

    pub fn remove_bot_user(&self, name: &str) {
        let mut bots = self.bot_user_ids.lock().unwrap_or_else(|e| e.into_inner());
        bots.shift_remove(name);
    }

    pub fn bot_user_ids(&self) -> IndexMap<String, String> {
        self.bot_user_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Snapshot of Slack handler dedupe keys (sorted for deterministic parity checks).
    pub fn dedupe_state(&self) -> Vec<String> {
        let mut keys = self
            .dedupe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_keys((self.monotonic_secs)());
        keys.sort();
        keys
    }

    /// Snapshot of Slack board-routing dedupe keys.
    pub fn board_dedupe_state(&self) -> Vec<String> {
        let mut keys = self
            .board_dedupe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_keys((self.monotonic_secs)());
        keys.sort();
        keys
    }

    pub(crate) fn mark_board_ts(&self, ts: &str) -> bool {
        self.board_dedupe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_duplicate_ts("", ts, (self.monotonic_secs)())
    }
}

fn monotonic_now_secs() -> f64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn random_hex16() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    id.chars().take(16).collect()
}

/// The Slack app that received the event. `name` is either `"__shared__"` or an Anima name;
/// `app_id` is the `events_api` `api_app_id` (used with `slack.app_id_mapping`). An empty
/// `token` is resolved through the v1 shared/per-Anima credential cascade.
#[derive(Debug, Clone, Default)]
pub struct AppIdentity {
    pub name: String,
    pub app_id: String,
    pub bot_user_id: String,
    pub token: String,
}

impl AppIdentity {
    pub fn shared(bot_user_id: impl Into<String>) -> Self {
        Self {
            name: SHARED_HANDLER.to_string(),
            bot_user_id: bot_user_id.into(),
            ..Self::default()
        }
    }

    pub fn per_anima(name: impl Into<String>, bot_user_id: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            bot_user_id: bot_user_id.into(),
            ..Self::default()
        }
    }
}

/// Observable side effects of handling one event (useful to SL2 and parity tests).
#[derive(Debug, Clone, Default)]
pub struct HandleOutcome {
    pub duplicate: bool,
    pub handler_name: String,
    pub inbox_message_ids: Vec<String>,
    pub board_posts: usize,
    pub notification_routed: bool,
}

/// Handle one Slack `events_api` event payload.
///
/// Accepts either the inner event object or the full Socket Mode `events_api`
/// envelope (`{"type": "events_api", "api_app_id": "...", "event": {...}}`).
pub async fn handle_event(
    state: &SlackInboundState,
    app: &AppIdentity,
    event: &Value,
) -> Result<HandleOutcome> {
    let config = load_config(Some(state.data_dir()))?;
    let mut effective_app = app.clone();
    if effective_app.app_id.is_empty()
        && let Some(app_id) = event.get("api_app_id").and_then(Value::as_str)
        && !app_id.is_empty()
    {
        effective_app.app_id = app_id.to_string();
    }
    let app_info = resolve_app_identity(state, &config, &effective_app);
    let event = if event.get("type").and_then(Value::as_str) == Some("events_api") {
        event
            .get("event")
            .filter(|inner| inner.is_object())
            .unwrap_or(event)
    } else {
        event
    };
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let mut outcome = HandleOutcome {
        handler_name: app_info.handler_name.clone(),
        ..Default::default()
    };
    if app_info.handler_name == SHARED_HANDLER {
        match event_type {
            "message" => {
                handle_shared_message(state, &config, &app_info, event, &mut outcome).await?
            }
            "app_mention" => {
                handle_shared_app_mention(state, &config, &app_info, event, &mut outcome).await?
            }
            _ => {}
        }
    } else {
        match event_type {
            "message" => {
                handle_per_anima_message(state, &config, &app_info, event, &mut outcome).await?
            }
            "app_mention" => {
                handle_per_anima_app_mention(state, &config, &app_info, event, &mut outcome).await?
            }
            _ => {}
        }
    }
    Ok(outcome)
}

fn event_has_subtype(event: &Value) -> bool {
    event
        .as_object()
        .map(|obj| obj.contains_key("subtype"))
        .unwrap_or(false)
}

fn is_registered_bot(bot_user_ids: &IndexMap<String, String>, sender: &str) -> bool {
    !sender.is_empty() && bot_user_ids.values().any(|uid| uid == sender)
}

fn is_dm_channel(channel_id: &str) -> bool {
    channel_id.starts_with('D')
}

fn routine_cloudtrail(event: &Value, config: &Config) -> bool {
    let sender = event_str(event, "user");
    if sender.is_empty() {
        return false;
    }
    let channel = event_str(event, "channel");
    if !(channel.starts_with('C') || channel.starts_with('G')) {
        return false;
    }
    if !config
        .external_messaging
        .slack_cloudtrail_observers
        .get(&channel)
        .map(|observed| observed == &sender)
        .unwrap_or(false)
    {
        return false;
    }
    let text = event.get("text").and_then(Value::as_str).unwrap_or("");
    static CLOUDTRAIL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = CLOUDTRAIL_RE.get_or_init(|| {
        regex::Regex::new(
            r"\A:information_source: AWS API Call via CloudTrail \| [a-z]+(?:-[a-z]+)+-\d+ \| Account: \d{12}\z",
        )
        .expect("cloudtrail regex")
    });
    re.is_match(text)
}

fn resolve_slack_anima(config: &Config, channel_id: &str) -> Option<String> {
    let slack_cfg = &config.external_messaging.slack;
    if let Some(value) = slack_cfg.anima_mapping.get(channel_id) {
        return if value.is_empty() {
            None
        } else {
            Some(value.clone())
        };
    }
    if slack_cfg.default_anima.is_empty() {
        None
    } else {
        Some(slack_cfg.default_anima.clone())
    }
}

fn sender_fallback_user_id(event: &Value) -> String {
    event_str(event, "user")
}

fn cached_or_original(state: &SlackInboundState, user_id: &str) -> String {
    cached_user_name(state, user_id)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| user_id.to_string())
}

fn event_external_kind(event: &Value) -> &'static str {
    if json_truthy(event.get("bot_id")) {
        "bot"
    } else {
        "user"
    }
}

struct ExternalDelivery<'a> {
    content: &'a str,
    source_message_id: &'a str,
    external_user_id: &'a str,
    external_channel_id: &'a str,
    external_thread_ts: &'a str,
    intent: &'a str,
}

async fn deliver_external(
    state: &SlackInboundState,
    anima_name: &str,
    delivery: ExternalDelivery<'_>,
    outcome: &mut HandleOutcome,
) -> Result<Option<Message>> {
    let shared_dir = state.data_dir().join("shared");
    let messenger = Messenger::with_clock_arc(&shared_dir, anima_name, state.clock().clone())?;
    let message = messenger.receive_external(ExternalReceive {
        content: delivery.content,
        source: "slack",
        source_message_id: delivery.source_message_id,
        external_user_id: delivery.external_user_id,
        external_channel_id: delivery.external_channel_id,
        external_thread_ts: delivery.external_thread_ts,
        intent: delivery.intent,
    })?;
    if let Some(ref msg) = message {
        outcome.inbox_message_ids.push(msg.id.clone());
    }
    Ok(message)
}

async fn handle_per_anima_message(
    state: &SlackInboundState,
    config: &Config,
    app: &ResolvedApp,
    event: &Value,
    outcome: &mut HandleOutcome,
) -> Result<()> {
    let anima_name = app.handler_name.clone();
    if event_has_subtype(event) {
        return Ok(());
    }
    let sender = sender_fallback_user_id(event);
    let bots = state.bot_user_ids();
    let ts = event_str(event, "ts");
    let channel_id = event_str(event, "channel");
    if is_registered_bot(&bots, &sender) {
        if !is_dm_channel(&channel_id) {
            let bot_name = bots
                .iter()
                .find(|(_, uid)| uid.as_str() == sender)
                .map(|(name, _)| name.clone())
                .unwrap_or_else(|| "anima".to_string());
            let raw_text = event_str(event, "text");
            let text = resolve_slack_mentions(state, &raw_text, &app.token).await;
            if super::board::route_to_board(
                state,
                config,
                &channel_id,
                &text,
                &bot_name,
                &ts,
                "bot",
            ) {
                outcome.board_posts += 1;
            }
        }
        return Ok(());
    }
    if super::dedupe::is_duplicate_ts(&state.dedupe, &anima_name, &ts, state.monotonic_secs()) {
        outcome.duplicate = true;
        return Ok(());
    }
    let route = super::notification::route_thread_reply(state, config, &app.token, event).await;
    if route.routed {
        outcome.notification_routed = true;
        if let Some(message_id) = route.message_id {
            outcome.inbox_message_ids.push(message_id);
        }
        return Ok(());
    }
    let raw_text = event_str(event, "text");
    let mut text = raw_text.clone();
    let thread_ts = event_str(event, "thread_ts");
    let is_dm = is_dm_channel(&channel_id);
    let mentioned_other =
        mentions_registered_bot(&text, &bots, &[anima_name.as_str(), SHARED_HANDLER]);
    let aliases = alias_user_ids(config);
    let mention_intent = detect_mention_intent(&text, &app.bot_user_id, &aliases);
    let external_addressees =
        detect_external_addressees(state, &raw_text, &bots, &aliases, &app.token).await;
    let channel_name = resolve_channel_name(state, &app.token, &channel_id).await;
    if !thread_ts.is_empty() {
        let ctx = fetch_thread_context(state, &app.token, &channel_id, &thread_ts).await;
        if !ctx.is_empty() {
            text = format!("{ctx}{text}");
        }
    }
    text = resolve_slack_mentions(state, &text, &app.token).await;
    let mut is_default = false;
    if !is_dm && mention_intent.is_empty() && !mentioned_other {
        let default_anima = &config.external_messaging.slack.default_anima;
        is_default = !default_anima.is_empty() && default_anima == &anima_name;
    }
    let should_deliver = is_dm || !mention_intent.is_empty() || is_default;
    if !is_dm && (!mention_intent.is_empty() || is_default) {
        let user_name = cached_or_original(state, &sender);
        let kind = event_external_kind(event);
        if super::board::route_to_board(state, config, &channel_id, &text, &user_name, &ts, kind) {
            outcome.board_posts += 1;
        }
    }
    if is_default && routine_cloudtrail(event, config) {
        return Ok(());
    }
    if should_deliver {
        let annotation = build_slack_annotation(
            &channel_id,
            !mention_intent.is_empty(),
            &channel_name,
            &external_addressees,
        );
        let annotated = format!("{annotation}{text}");
        let intent = if !mention_intent.is_empty() {
            mention_intent
        } else if is_dm {
            "question"
        } else {
            "observe"
        };
        let message = deliver_external(
            state,
            &anima_name,
            ExternalDelivery {
                content: &annotated,
                source_message_id: &ts,
                external_user_id: &sender,
                external_channel_id: &channel_id,
                external_thread_ts: &thread_ts,
                intent,
            },
            outcome,
        )
        .await?;
        super::human::record_human_slack_delivery(
            state,
            config,
            message.as_ref(),
            &anima_name,
            &raw_text,
            &sender,
        );
        super::human::record_inbound_slack_mirror(
            state,
            config,
            super::human::MirrorRecord {
                anima_name: &anima_name,
                text: &text,
                slack_user_id: &sender,
                channel_id: &channel_id,
                thread_ts: &thread_ts,
                source_message_id: &ts,
            },
        );
    }
    Ok(())
}

async fn handle_per_anima_app_mention(
    state: &SlackInboundState,
    config: &Config,
    app: &ResolvedApp,
    event: &Value,
    outcome: &mut HandleOutcome,
) -> Result<()> {
    let anima_name = app.handler_name.clone();
    let sender = sender_fallback_user_id(event);
    let bots = state.bot_user_ids();
    if is_registered_bot(&bots, &sender) {
        return Ok(());
    }
    let ts = event_str(event, "ts");
    if super::dedupe::is_duplicate_ts(&state.dedupe, &anima_name, &ts, state.monotonic_secs()) {
        outcome.duplicate = true;
        return Ok(());
    }
    let raw_text = event_str(event, "text");
    let mut text = raw_text.clone();
    let channel_id = event_str(event, "channel");
    let thread_ts = event_str(event, "thread_ts");
    let channel_name = resolve_channel_name(state, &app.token, &channel_id).await;
    if !thread_ts.is_empty() {
        let ctx = fetch_thread_context(state, &app.token, &channel_id, &thread_ts).await;
        if !ctx.is_empty() {
            text = format!("{ctx}{text}");
        }
    }
    text = resolve_slack_mentions(state, &text, &app.token).await;
    let mirror_text = text.clone();
    let annotation = build_slack_annotation(&channel_id, true, &channel_name, &[]);
    let content = format!("{annotation}{text}");
    let message = deliver_external(
        state,
        &anima_name,
        ExternalDelivery {
            content: &content,
            source_message_id: &ts,
            external_user_id: &sender,
            external_channel_id: &channel_id,
            external_thread_ts: &thread_ts,
            intent: "question",
        },
        outcome,
    )
    .await?;
    super::human::record_human_slack_delivery(
        state,
        config,
        message.as_ref(),
        &anima_name,
        &raw_text,
        &sender,
    );
    super::human::record_inbound_slack_mirror(
        state,
        config,
        super::human::MirrorRecord {
            anima_name: &anima_name,
            text: &mirror_text,
            slack_user_id: &sender,
            channel_id: &channel_id,
            thread_ts: &thread_ts,
            source_message_id: &ts,
        },
    );
    Ok(())
}

async fn handle_shared_message(
    state: &SlackInboundState,
    config: &Config,
    app: &ResolvedApp,
    event: &Value,
    outcome: &mut HandleOutcome,
) -> Result<()> {
    if event_has_subtype(event) {
        return Ok(());
    }
    let sender = sender_fallback_user_id(event);
    let bots = state.bot_user_ids();
    if is_registered_bot(&bots, &sender) {
        return Ok(());
    }
    let ts = event_str(event, "ts");
    if super::dedupe::is_duplicate_ts(&state.dedupe, SHARED_HANDLER, &ts, state.monotonic_secs()) {
        outcome.duplicate = true;
        return Ok(());
    }
    let route = super::notification::route_thread_reply(state, config, &app.token, event).await;
    if route.routed {
        outcome.notification_routed = true;
        if let Some(message_id) = route.message_id {
            outcome.inbox_message_ids.push(message_id);
        }
        return Ok(());
    }
    let channel_id = event_str(event, "channel");
    let Some(anima_name) = resolve_slack_anima(config, &channel_id) else {
        return Ok(());
    };
    let raw_text = event_str(event, "text");
    let mut text = raw_text.clone();
    let thread_ts = event_str(event, "thread_ts");
    let mentioned_per_anima_bot = mentions_registered_bot(&text, &bots, &[SHARED_HANDLER]);
    if !channel_id.is_empty() && !is_dm_channel(&channel_id) && mentioned_per_anima_bot {
        return Ok(());
    }
    let aliases = alias_user_ids(config);
    let mention_intent = detect_mention_intent(&text, &app.bot_user_id, &aliases);
    let external_addressees =
        detect_external_addressees(state, &raw_text, &bots, &aliases, &app.token).await;
    let channel_name = resolve_channel_name(state, &app.token, &channel_id).await;
    if !thread_ts.is_empty() {
        let ctx = fetch_thread_context(state, &app.token, &channel_id, &thread_ts).await;
        if !ctx.is_empty() {
            text = format!("{ctx}{text}");
        }
    }
    text = resolve_slack_mentions(state, &text, &app.token).await;
    let user_name = cached_or_original(state, &sender);
    let kind = event_external_kind(event);
    if super::board::route_to_board(state, config, &channel_id, &text, &user_name, &ts, kind) {
        outcome.board_posts += 1;
    }
    let plain_targets = detect_plain_anima_mentions(state, &raw_text);
    if !plain_targets.is_empty() {
        let annotation = build_slack_annotation(&channel_id, true, &channel_name, &[]);
        let annotated = format!("{annotation}{text}");
        let ext_thread = if thread_ts.is_empty() {
            ts.clone()
        } else {
            thread_ts.clone()
        };
        for target in &plain_targets {
            let source_message_id = format!("{ts}#{target}");
            let message = deliver_external(
                state,
                target,
                ExternalDelivery {
                    content: &annotated,
                    source_message_id: &source_message_id,
                    external_user_id: &sender,
                    external_channel_id: &channel_id,
                    external_thread_ts: &ext_thread,
                    intent: "question",
                },
                outcome,
            )
            .await?;
            super::human::record_human_slack_delivery(
                state,
                config,
                message.as_ref(),
                target,
                &raw_text,
                &sender,
            );
            super::human::record_inbound_slack_mirror(
                state,
                config,
                super::human::MirrorRecord {
                    anima_name: target,
                    text: &text,
                    slack_user_id: &sender,
                    channel_id: &channel_id,
                    thread_ts: &thread_ts,
                    source_message_id: &ts,
                },
            );
        }
        return Ok(());
    }
    if mention_intent.is_empty()
        && !config
            .external_messaging
            .slack
            .anima_mapping
            .contains_key(&channel_id)
        && routine_cloudtrail(event, config)
    {
        return Ok(());
    }
    let annotation = build_slack_annotation(
        &channel_id,
        !mention_intent.is_empty(),
        &channel_name,
        &external_addressees,
    );
    let annotated = format!("{annotation}{text}");
    let intent = if !mention_intent.is_empty() {
        mention_intent
    } else {
        let detected = detect_slack_intent(&annotated, &channel_id, &app.bot_user_id);
        if detected.is_empty() {
            "observe"
        } else {
            detected
        }
    };
    let message = deliver_external(
        state,
        &anima_name,
        ExternalDelivery {
            content: &annotated,
            source_message_id: &ts,
            external_user_id: &sender,
            external_channel_id: &channel_id,
            external_thread_ts: &thread_ts,
            intent,
        },
        outcome,
    )
    .await?;
    super::human::record_human_slack_delivery(
        state,
        config,
        message.as_ref(),
        &anima_name,
        &raw_text,
        &sender,
    );
    super::human::record_inbound_slack_mirror(
        state,
        config,
        super::human::MirrorRecord {
            anima_name: &anima_name,
            text: &text,
            slack_user_id: &sender,
            channel_id: &channel_id,
            thread_ts: &thread_ts,
            source_message_id: &ts,
        },
    );
    Ok(())
}

async fn handle_shared_app_mention(
    state: &SlackInboundState,
    config: &Config,
    app: &ResolvedApp,
    event: &Value,
    outcome: &mut HandleOutcome,
) -> Result<()> {
    let ts = event_str(event, "ts");
    if super::dedupe::is_duplicate_ts(&state.dedupe, SHARED_HANDLER, &ts, state.monotonic_secs()) {
        outcome.duplicate = true;
        return Ok(());
    }
    let channel_id = event_str(event, "channel");
    let Some(anima_name) = resolve_slack_anima(config, &channel_id) else {
        return Ok(());
    };
    let raw_text = event_str(event, "text");
    let mut text = raw_text.clone();
    let sender = sender_fallback_user_id(event);
    let thread_ts = event_str(event, "thread_ts");
    let channel_name = resolve_channel_name(state, &app.token, &channel_id).await;
    if !thread_ts.is_empty() {
        let ctx = fetch_thread_context(state, &app.token, &channel_id, &thread_ts).await;
        if !ctx.is_empty() {
            text = format!("{ctx}{text}");
        }
    }
    text = resolve_slack_mentions(state, &text, &app.token).await;
    let mirror_text = text.clone();
    let annotation = build_slack_annotation(&channel_id, true, &channel_name, &[]);
    let content = format!("{annotation}{text}");
    let message = deliver_external(
        state,
        &anima_name,
        ExternalDelivery {
            content: &content,
            source_message_id: &ts,
            external_user_id: &sender,
            external_channel_id: &channel_id,
            external_thread_ts: &thread_ts,
            intent: "question",
        },
        outcome,
    )
    .await?;
    super::human::record_human_slack_delivery(
        state,
        config,
        message.as_ref(),
        &anima_name,
        &raw_text,
        &sender,
    );
    super::human::record_inbound_slack_mirror(
        state,
        config,
        super::human::MirrorRecord {
            anima_name: &anima_name,
            text: &mirror_text,
            slack_user_id: &sender,
            channel_id: &channel_id,
            thread_ts: &thread_ts,
            source_message_id: &ts,
        },
    );
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedApp {
    pub handler_name: String,
    pub bot_user_id: String,
    pub token: String,
}

fn resolve_app_identity(
    state: &SlackInboundState,
    config: &crate::rt::config::Config,
    app: &AppIdentity,
) -> ResolvedApp {
    let slack_cfg = &config.external_messaging.slack;
    let mapped = if app.app_id.is_empty() {
        None
    } else {
        slack_cfg
            .app_id_mapping
            .get(&app.app_id)
            .filter(|name| !name.is_empty())
            .cloned()
    };
    let handler_name = if let Some(name) = mapped {
        name
    } else if !app.name.is_empty() && app.name != SHARED_HANDLER {
        app.name.clone()
    } else {
        SHARED_HANDLER.to_string()
    };
    let token = if !app.token.is_empty() {
        app.token.clone()
    } else if handler_name == SHARED_HANDLER {
        super::client::resolve_shared_bot_token(state, config)
    } else {
        super::client::resolve_per_anima_bot_token(state, &handler_name)
    };
    let bot_user_id = if !app.bot_user_id.is_empty() {
        app.bot_user_id.clone()
    } else {
        state
            .bot_user_ids()
            .get(&handler_name)
            .cloned()
            .unwrap_or_default()
    };
    ResolvedApp {
        handler_name,
        bot_user_id,
        token,
    }
}
