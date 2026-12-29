//! Continuous mode goal runner.
//!
//! One loop per top-level anima watches active/waiting goals and starts goal turns on the
//! goal's own chat thread. The loop itself never calls a model: it only decides whether a
//! goal turn is due, then waits for chat to run it. All scheduling rules live in pure helpers
//! below so tests can inject an engine and clock.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Duration as ChronoDuration};
use serde_json::{Map, Value, json};

use crate::rt::config::{Config, ContinuousModeConfig, load_config, load_model_config_in};
use crate::rt::goals::model::{
    Goal, GoalStatus, GoalMessage, TurnUsage, Wait, parse_iso_with_offset,
};
use crate::rt::goals::prompt;
use crate::rt::goals::store::{
    GoalStore, continuous_mode_config, file_fingerprint, is_top_level, resolve_wake_path,
    wake_file_changed,
};
use crate::rt::runtime::chat::{self, ChatContext, ChatMessage, ChatSender};
use crate::rt::runtime::cycle::CycleDeps;
use crate::rt::runtime::fallback::{
    FailoverReason, classify_llm_error_message_with_now, guard_key_for_model_config,
};
use crate::rt::runtime::lanes::LaneClock;
use crate::rt::runtime::rate_guard::{self, RateGuard};
use crate::rt::runtime::supervisor::anima::AnimaRuntime;
use crate::rt::state::format_iso;
use crate::rt::triggers::inbox::check_task_state;

const POLL_INTERVAL_SECS: u64 = 15;
const MIN_TURN_GAP_SECS: i64 = 5;
const ACTION_POLL_MS: u64 = 100;
/// How long an interrupted turn may take to stop before it is dropped.
const INTERRUPT_AGAIN_MS: u64 = 30_000;
const SHUTDOWN_WAIT_MS: u64 = 500;

const KEY_WOKEN_WAITS: &str = "_woken_waits";
const KEY_WOKEN_NEXT_WAKE: &str = "_woken_next_wake";
const KEY_REVISIT_LEVEL: &str = "_revisit_level";
const KEY_LAST_PROGRESS_AT: &str = "_last_progress_at";
const KEY_LAST_TURN_ENDED_AT: &str = "_last_turn_ended_at";
const KEY_NO_REPORT_RETRY: &str = "_no_report_retry";

/// Start the goal loop for one top-level anima. Non-top-level animas return immediately.
pub async fn run_goal_loop(rt: Arc<AnimaRuntime>) {
    if !is_top_level(&rt.ctx.data_dir, &rt.ctx.anima) {
        return;
    }
    let store = GoalStore::new(&rt.ctx.data_dir, rt.ctx.clock.clone());
    recover_stale_turns(&rt, &store);
    loop {
        if rt.is_shutting_down() {
            break;
        }
        run_goal_tick(&rt).await;
        if rt.is_shutting_down() {
            break;
        }
        tokio::select! {
            _ = rt.goal_wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(POLL_INTERVAL_SECS)) => {}
            _ = rt.shutdown_started() => {}
        }
    }
}

/// Process one scheduling pass. Useful directly in tests with injected clock/engine.
pub async fn run_goal_tick(rt: &AnimaRuntime) {
    if rt.is_shutting_down() || !is_top_level(&rt.ctx.data_dir, &rt.ctx.anima) {
        return;
    }
    let config = continuous_mode_config(&rt.ctx.data_dir);
    if !config.enabled {
        return;
    }
    let store = GoalStore::new(&rt.ctx.data_dir, rt.ctx.clock.clone());
    recover_stale_turns(rt, &store);
    let goals = match store.runnable(&rt.ctx.anima) {
        Ok(goals) => goals,
        Err(_) => return,
    };
    for snapshot in goals {
        if rt.is_shutting_down() {
            break;
        }
        let anima = rt.ctx.anima.as_str();
        let mut goal = match store.get(anima, &snapshot.id) {
            Ok(goal) => goal,
            Err(_) => continue,
        };
        if !matches!(goal.status, GoalStatus::Active | GoalStatus::Waiting) {
            continue;
        }
        if goal.turn.is_some() {
            if rt.chat.is_thread_busy(&goal.thread_id) {
                continue;
            }
            match store.recover_cut_off_turn(anima, &goal.id) {
                Ok(recovered) => goal = recovered,
                Err(_) => continue,
            }
        }
        drive_goal(rt, &store, &config, goal).await;
    }
}

fn recover_stale_turns(rt: &AnimaRuntime, store: &GoalStore) {
    let anima = rt.ctx.anima.as_str();
    let goals = match store.list(anima) {
        Ok(goals) => goals,
        Err(_) => return,
    };
    for goal in goals {
        if goal.status == GoalStatus::Closed {
            continue;
        }
        if goal.turn.is_some() && !rt.chat.is_thread_busy(&goal.thread_id) {
            let _ = store.recover_cut_off_turn(anima, &goal.id);
        }
    }
}

async fn drive_goal(rt: &AnimaRuntime, store: &GoalStore, config: &ContinuousModeConfig, goal: Goal) {
    let anima = rt.ctx.anima.as_str();
    let now = rt.ctx.now();
    let offset = *now.offset();

    if goal.turn.is_some() || rt.chat.is_thread_busy(&goal.thread_id) {
        return;
    }

    match goal.status {
        GoalStatus::Active => {
            if defer_provider_block(rt, store, &goal, config) {
                return;
            }
            if rt.retry_at_not_due(&goal, now, offset) {
                return;
            }
            if goal.extra.get("_cut_off").and_then(Value::as_bool).unwrap_or(false) {
                // Recovery bypasses cooldown.
            } else if let Some(last_end) = goal
                .extra
                .get(KEY_LAST_TURN_ENDED_AT)
                .and_then(Value::as_str)
                .and_then(|raw| parse_dt(raw, offset))
                && now < last_end + ChronoDuration::seconds(MIN_TURN_GAP_SECS)
            {
                return;
            }
            let reason = if goal.extra.get("_cut_off").and_then(Value::as_bool).unwrap_or(false) {
                "recovery"
            } else if goal
                .extra
                .get(KEY_NO_REPORT_RETRY)
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "report_only"
            } else if goal.failures > 0 {
                "failure_retry"
            } else {
                "active"
            };
            let _ = start_and_run_turn(rt, store, config, &goal, reason).await;
        }
        GoalStatus::Waiting => {
            if defer_provider_block(rt, store, &goal, config) {
                return;
            }
            if rt.retry_at_not_due(&goal, now, offset) {
                return;
            }
            if goal.extra.get("_cut_off").and_then(Value::as_bool).unwrap_or(false) {
                let _ = start_and_run_turn(rt, store, config, &goal, "recovery").await;
                return;
            }
            let unread = store.unread_messages(anima, &goal.id).unwrap_or_default();
            let immediate_wake = waiting_wake_due(rt, &goal, &unread, now, offset);
            if immediate_wake {
                let _ = store.record_wake(anima, &goal.id, json!({"reason": "wake"}));
                let _ = start_and_run_turn(rt, store, config, &goal, "wake").await;
                return;
            }

            let quiet_base = quiet_base_time(&goal, now, offset);
            let quiet_due = now >= quiet_base + ChronoDuration::minutes(config.check_interval_minutes.max(1));
            if quiet_due && !unread.is_empty() {
                let _ = start_and_run_turn(rt, store, config, &goal, "message").await;
                return;
            }

            if now >= waiting_look_at(&goal, config, now, offset) {
                let _ = start_and_run_turn(rt, store, config, &goal, "revisit").await;
                return;
            }

            if quiet_due {
                let _ = store.record_check_quiet(anima, &goal.id);
            }
        }
        _ => {}
    }
}

trait GoalRetryCheck {
    fn retry_at_not_due(&self, goal: &Goal, now: DateTime<FixedOffset>, offset: FixedOffset) -> bool;
}

impl GoalRetryCheck for AnimaRuntime {
    fn retry_at_not_due(&self, goal: &Goal, now: DateTime<FixedOffset>, offset: FixedOffset) -> bool {
        goal.retry_at
            .as_deref()
            .and_then(|raw| parse_dt(raw, offset))
            .is_some_and(|retry| now < retry)
    }
}

/// When the provider is blocked (rate/usage guard), push `retry_at` out to the known reset
/// time if needed and report that the goal should wait without calling a model.
fn defer_provider_block(
    rt: &AnimaRuntime,
    store: &GoalStore,
    goal: &Goal,
    config: &ContinuousModeConfig,
) -> bool {
    let Some(guard_until) = blocked_until(rt, config) else {
        return false;
    };
    let anima = rt.ctx.anima.as_str();
    let offset = *rt.ctx.now().offset();
    let retry_until = goal
        .retry_at
        .as_deref()
        .and_then(|raw| parse_dt(raw, offset))
        .filter(|retry| *retry > guard_until)
        .unwrap_or(guard_until);
    let iso = format_iso(&retry_until);
    if goal.retry_at.as_deref() != Some(iso.as_str()) {
        let _ = store.update_silent(anima, &goal.id, |g| {
            g.retry_at = Some(iso.clone());
        });
    }
    true
}

/// Compute the next look time for a goal, used by the tool response and tests.
/// Waiting goals look at explicit wake times (next_wake_at, wait due_at, time wake) first and
/// otherwise follow the revisit schedule; active goals look again after the minimum turn gap.
/// A future provider-block `retry_at` always wins.
pub fn next_look_at(
    goal: &Goal,
    config: &ContinuousModeConfig,
    now: DateTime<FixedOffset>,
) -> Option<DateTime<FixedOffset>> {
    let offset = *now.offset();
    let base = match goal.status {
        GoalStatus::Waiting => Some(waiting_look_at(goal, config, now, offset)),
        GoalStatus::Active => {
            let ended = goal
                .extra
                .get(KEY_LAST_TURN_ENDED_AT)
                .and_then(Value::as_str)
                .and_then(|raw| parse_dt(raw, offset));
            let anchor = ended.filter(|dt| *dt > now).unwrap_or(now);
            Some(anchor + ChronoDuration::seconds(MIN_TURN_GAP_SECS))
        }
        GoalStatus::Paused | GoalStatus::Review | GoalStatus::Closed => None,
    };
    let retry = goal
        .retry_at
        .as_deref()
        .and_then(|raw| parse_dt(raw, offset))
        .filter(|retry| *retry > now);
    match (base, retry) {
        (Some(look), Some(retry)) => Some(look.max(retry)),
        (None, Some(retry)) => Some(retry),
        (base, None) => base,
    }
}

fn parse_dt(raw: &str, offset: FixedOffset) -> Option<DateTime<FixedOffset>> {
    parse_iso_with_offset(raw, offset)
}

fn epoch(dt: DateTime<FixedOffset>) -> f64 {
    dt.timestamp() as f64 + dt.timestamp_subsec_nanos() as f64 / 1_000_000_000.0
}

struct GoalEpochClock {
    clock: LaneClock,
}

impl rate_guard::Clock for GoalEpochClock {
    fn now(&self) -> f64 {
        epoch((self.clock)())
    }
}

fn rate_guard_for(rt: &AnimaRuntime, config: &Config) -> RateGuard {
    let epoch_clock: Arc<dyn rate_guard::Clock> = Arc::new(GoalEpochClock {
        clock: rt.ctx.clock.clone(),
    });
    RateGuard::with_clock(
        Some(config.llm_rate_guard.clone()),
        Some(rt.ctx.data_dir.join("shared").join("llm_rate_guard.json")),
        epoch_clock,
    )
    .with_actor(rt.ctx.anima.clone())
}

fn guard_key(rt: &AnimaRuntime, config: &Config) -> Option<String> {
    let model = load_model_config_in(&rt.ctx.data_dir, &rt.ctx.anima_dir).ok()?;
    Some(guard_key_for_model_config(&model, config))
}

fn guard_blocked_until(rt: &AnimaRuntime, config: &Config) -> Option<DateTime<FixedOffset>> {
    let key = guard_key(rt, config)?;
    let guard = rate_guard_for(rt, config);
    let now = rt.ctx.now();
    let until = guard.blocked_until(&key);
    if until <= epoch(now) {
        return None;
    }
    let delta_ms = ((until - epoch(now)) * 1000.0).ceil().max(1.0) as i64;
    Some(now + ChronoDuration::milliseconds(delta_ms))
}

fn blocked_until(rt: &AnimaRuntime, config: &ContinuousModeConfig) -> Option<DateTime<FixedOffset>> {
    let _ = config;
    let full = load_config(Some(rt.ctx.data_dir.as_path())).unwrap_or_default();
    guard_blocked_until(rt, &full)
}

fn quiet_base_time(goal: &Goal, now: DateTime<FixedOffset>, offset: FixedOffset) -> DateTime<FixedOffset> {
    let mut base = parse_dt(&goal.created_at, offset).unwrap_or(now);
    if let Some(updated) = parse_dt(&goal.updated_at, offset) {
        base = base.max(updated);
    }
    if let Some(last_check) = goal
        .last_check_at
        .as_deref()
        .and_then(|raw| parse_dt(raw, offset))
    {
        base = base.max(last_check);
    }
    base
}

fn revisit_delay_secs(level: i64, max_hours: i64) -> i64 {
    let base = 3600i64;
    let max = (max_hours.max(1)) * 3600;
    let shifted = base.saturating_mul(1i64.checked_shl(level.clamp(0, 20) as u32).unwrap_or(i64::MAX));
    shifted.min(max)
}

/// When a waiting goal is looked at even if nothing happens: the nearest time it named itself,
/// at most `max_revisit_hours` after its last turn, else the revisit schedule.
fn waiting_look_at(
    goal: &Goal,
    config: &ContinuousModeConfig,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> DateTime<FixedOffset> {
    match explicit_next_look(goal, now, offset) {
        Some(explicit) => {
            let last = last_turn_base(goal, now, offset);
            explicit.min(last + ChronoDuration::hours(config.max_revisit_hours.max(1)))
        }
        None => revisit_due(goal, config, now, offset),
    }
}

fn last_turn_base(
    goal: &Goal,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> DateTime<FixedOffset> {
    [KEY_LAST_TURN_ENDED_AT, KEY_LAST_PROGRESS_AT]
        .iter()
        .filter_map(|key| goal.extra.get(*key).and_then(Value::as_str))
        .filter_map(|raw| parse_dt(raw, offset))
        .max()
        .or_else(|| parse_dt(&goal.updated_at, offset))
        .or_else(|| parse_dt(&goal.created_at, offset))
        .unwrap_or(now)
}

fn revisit_due(
    goal: &Goal,
    config: &ContinuousModeConfig,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> DateTime<FixedOffset> {
    let level = goal
        .extra
        .get(KEY_REVISIT_LEVEL)
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    last_turn_base(goal, now, offset) + ChronoDuration::seconds(revisit_delay_secs(level, config.max_revisit_hours))
}

fn marked_wait_tokens(goal: &Goal, wait_id: &str) -> Vec<String> {
    goal.extra
        .get(KEY_WOKEN_WAITS)
        .and_then(Value::as_object)
        .and_then(|m| m.get(wait_id))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn wait_token_marked(goal: &Goal, wait_id: &str, token: &str) -> bool {
    marked_wait_tokens(goal, wait_id).iter().any(|t| t == token)
}

fn wait_satisfied_tokens(
    rt: &AnimaRuntime,
    wait: &Wait,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> Vec<String> {
    let mut tokens = Vec::new();
    if let Some(due_raw) = wait.due_at.as_deref().filter(|raw| !raw.trim().is_empty())
        && parse_dt(due_raw, offset).is_some_and(|due| due <= now)
    {
        tokens.push(format!("due:{due_raw}"));
    }
    match wait.wake.kind.as_str() {
        "time" => {
            if let Some(at_raw) = wait.wake.at.as_deref().filter(|raw| !raw.trim().is_empty())
                && parse_dt(at_raw, offset).is_some_and(|at| at <= now)
            {
                tokens.push(format!("time:{at_raw}"));
            }
        }
        "task" => {
            if let Some(task_id) = wait.wake.task_id.as_deref().filter(|id| !id.trim().is_empty()) {
                let state = check_task_state(&rt.ctx.anima_dir, task_id);
                if matches!(state.as_str(), "completed" | "terminal") {
                    tokens.push(format!("task:{task_id}:terminal"));
                }
            }
        }
        "file" => {
            if wake_file_changed(&rt.ctx.data_dir, &rt.ctx.anima, &wait.wake) == Some(true) {
                if let Some(path_raw) = wait.wake.path.as_deref()
                    && let Ok(path) = resolve_wake_path(&rt.ctx.data_dir, &rt.ctx.anima, path_raw)
                    && let Ok(fp) = serde_json::to_string(&file_fingerprint(&path))
                {
                    tokens.push(format!("file:{fp}"));
                }
            }
        }
        _ => {}
    }
    tokens
}

fn sender_matches(from: Option<&[String]>, sender: &str) -> bool {
    let Some(names) = from else {
        return true;
    };
    if names.is_empty() {
        return true;
    }
    let sender_trim = sender.trim();
    names.iter().any(|name| {
        let name = name.trim();
        !name.is_empty()
            && (sender_trim == name
                || sender_trim
                    .rsplit_once(':')
                    .is_some_and(|(_, tail)| tail == name)
                || sender_trim
                    .rsplit_once(':')
                    .is_some_and(|(_, tail)| tail.trim() == name))
    })
}

/// Whether the goal waits for a message from this sender by name.
pub(crate) fn awaits_sender(goal: &Goal, sender: &str) -> bool {
    goal.waits.iter().any(|wait| {
        wait.wake.kind == "message"
            && wait
                .wake
                .from
                .as_deref()
                .is_some_and(|names| !names.is_empty() && sender_matches(Some(names), sender))
    })
}

fn message_wait_matches(wait: &Wait, unread: &[GoalMessage]) -> bool {
    if wait.wake.kind != "message" || unread.is_empty() {
        return false;
    }
    let from = wait.wake.from.as_deref();
    unread.iter().any(|message| sender_matches(from, &message.sender))
}

fn waiting_wake_due(
    rt: &AnimaRuntime,
    goal: &Goal,
    unread: &[GoalMessage],
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> bool {
    for wait in &goal.waits {
        let marked = marked_wait_tokens(goal, &wait.id);
        let tokens = wait_satisfied_tokens(rt, wait, now, offset);
        if tokens.iter().any(|token| !marked.iter().any(|m| m == token)) {
            return true;
        }
        if message_wait_matches(wait, unread) {
            return true;
        }
    }
    if let Some(raw) = goal.next_wake_at.as_deref()
        && parse_dt(raw, offset).is_some_and(|dt| dt <= now)
    {
        let already = goal
            .extra
            .get(KEY_WOKEN_NEXT_WAKE)
            .and_then(Value::as_str)
            .is_some_and(|marked| marked == raw);
        if !already {
            return true;
        }
    }
    false
}

fn explicit_next_look(
    goal: &Goal,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> Option<DateTime<FixedOffset>> {
    let mut candidates: Vec<DateTime<FixedOffset>> = Vec::new();
    if let Some(raw) = goal.next_wake_at.as_deref() {
        let already = goal
            .extra
            .get(KEY_WOKEN_NEXT_WAKE)
            .and_then(Value::as_str)
            .is_some_and(|marked| marked == raw);
        if !already
            && let Some(dt) = parse_dt(raw, offset)
            && dt > now
        {
            candidates.push(dt);
        }
    }
    for wait in &goal.waits {
        if let Some(raw) = wait.due_at.as_deref().filter(|raw| !raw.trim().is_empty()) {
            let token = format!("due:{raw}");
            if !wait_token_marked(goal, &wait.id, &token)
                && let Some(dt) = parse_dt(raw, offset)
                && dt > now
            {
                candidates.push(dt);
            }
        }
        if wait.wake.kind == "time"
            && let Some(raw) = wait.wake.at.as_deref().filter(|raw| !raw.trim().is_empty())
        {
            let token = format!("time:{raw}");
            if !wait_token_marked(goal, &wait.id, &token)
                && let Some(dt) = parse_dt(raw, offset)
                && dt > now
            {
                candidates.push(dt);
            }
        }
    }
    candidates.into_iter().min()
}

fn wake_markers_for_start(
    rt: &AnimaRuntime,
    goal: &Goal,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> (Map<String, Value>, Option<String>) {
    let mut waits = Map::new();
    for wait in &goal.waits {
        let tokens = wait_satisfied_tokens(rt, wait, now, offset);
        if !tokens.is_empty() {
            waits.insert(
                wait.id.clone(),
                Value::Array(tokens.into_iter().map(Value::String).collect()),
            );
        }
    }
    let marked_next = goal
        .next_wake_at
        .as_deref()
        .filter(|raw| parse_dt(raw, offset).is_some_and(|dt| dt <= now))
        .map(str::to_string);
    (waits, marked_next)
}

struct TurnRun {
    result: Result<Value, String>,
    usage: TurnUsage,
    message_ids: Vec<String>,
    turn_id: String,
    shutdown: bool,
    action_interrupted: bool,
}

enum TurnWaitEnd {
    Finished(Result<Value, String>),
    ActionInterrupted(Result<Value, String>),
    Shutdown,
}

async fn start_and_run_turn(
    rt: &AnimaRuntime,
    store: &GoalStore,
    config: &ContinuousModeConfig,
    goal: &Goal,
    reason: &str,
) -> bool {
    let anima = rt.ctx.anima.as_str();
    if rt.is_shutting_down() || rt.chat.is_thread_busy(&goal.thread_id) {
        return false;
    }
    let fresh = match store.get(anima, &goal.id) {
        Ok(goal) => goal,
        Err(_) => return false,
    };
    if fresh.turn.is_some() || !matches!(fresh.status, GoalStatus::Active | GoalStatus::Waiting) {
        return false;
    }
    let Some(brief) = prompt::load_goal_brief(store, anima, &goal.id, reason, false) else {
        return false;
    };
    let message_ids = brief.message_ids.clone();
    let begun = match store.begin_turn(anima, &goal.id, reason, false) {
        Ok(goal) => goal,
        Err(_) => return false,
    };

    let turn_id = begun.turn.as_ref().map(|turn| turn.id.clone()).unwrap_or_default();

    let now = rt.ctx.now();
    let offset = *now.offset();
    let now_iso = format_iso(&now);
    let (waits_map, next_mark) = wake_markers_for_start(rt, &begun, now, offset);
    let _ = store.update_silent(anima, &goal.id, |g| {
        g.extra.remove("_cut_off");
        g.retry_at = None;
        if reason == "revisit" {
            let level = g.extra.get(KEY_REVISIT_LEVEL).and_then(Value::as_i64).unwrap_or(0).max(0);
            g.extra.insert(KEY_REVISIT_LEVEL.to_string(), json!(level));
            g.extra.insert(KEY_LAST_PROGRESS_AT.to_string(), json!(now_iso));
        }
        if waits_map.is_empty() {
            g.extra.remove(KEY_WOKEN_WAITS);
        } else {
            g.extra.insert(KEY_WOKEN_WAITS.to_string(), Value::Object(waits_map));
        }
        match next_mark {
            Some(raw) if g.next_wake_at.as_deref() == Some(raw.as_str()) => {
                g.extra.insert(KEY_WOKEN_NEXT_WAKE.to_string(), json!(raw));
            }
            _ => {
                let same_value = g.next_wake_at.as_deref().is_some_and(|raw| {
                    g.extra.get(KEY_WOKEN_NEXT_WAKE).and_then(Value::as_str) == Some(raw)
                });
                if !same_value {
                    g.extra.remove(KEY_WOKEN_NEXT_WAKE);
                }
            }
        }
        if reason == "message" {
            g.last_check_at = Some(now_iso.clone());
        }
    });

    let ctx = ChatContext::from_lane_ctx(&rt.ctx);
    let deps = match &rt.chat_deps {
        Some(make) => make(),
        None => CycleDeps::production(),
    };
    let message = ChatMessage {
        content: brief.text,
        display_message: None,
        from_person: "goal".to_string(),
        images: Vec::new(),
        attachment_paths: Vec::new(),
        files: Vec::new(),
        intent: String::new(),
        thread_id: goal.thread_id.clone(),
        source: String::new(),
        voice_mode: false,
        model: None,
        effort: None,
        sender: ChatSender::Goal {
            goal_id: goal.id.clone(),
        },
    };
    let started = std::time::Instant::now();
    let thread_id = goal.thread_id.clone();
    let mut future = Box::pin(chat::process_message_with_deps(
        &rt.chat, &ctx, message, deps,
    ));
    // The engine works in its own task, so this waits until it has really stopped: giving up
    // earlier would free the thread for a second turn beside it.
    let mut interrupted_at: Option<std::time::Instant> = None;
    let wait_end = loop {
        tokio::select! {
            result = &mut future => {
                let result = result.map_err(|e| e.to_string());
                break if interrupted_at.is_some() {
                    TurnWaitEnd::ActionInterrupted(result)
                } else {
                    TurnWaitEnd::Finished(result)
                };
            }
            _ = rt.shutdown_started() => {
                rt.chat.interrupt(&thread_id);
                let _ = tokio::time::timeout(Duration::from_millis(SHUTDOWN_WAIT_MS), &mut future).await;
                break TurnWaitEnd::Shutdown;
            }
            _ = tokio::time::sleep(Duration::from_millis(ACTION_POLL_MS)) => {
                let action = store.get(anima, &goal.id).ok().map(|g| g.status);
                let due = interrupted_at
                    .is_none_or(|at| at.elapsed() >= Duration::from_millis(INTERRUPT_AGAIN_MS));
                if due && (interrupted_at.is_some()
                    || matches!(action, Some(GoalStatus::Paused) | Some(GoalStatus::Closed)))
                {
                    rt.chat.interrupt(&thread_id);
                    interrupted_at = Some(std::time::Instant::now());
                }
            }
        }
    };

    if matches!(wait_end, TurnWaitEnd::Shutdown) {
        let run = TurnRun {
            result: Ok(Value::Null),
            usage: TurnUsage::default(),
            message_ids,
            turn_id: turn_id.clone(),
            shutdown: true,
            action_interrupted: true,
        };
        // Leave goal.turn set for restart recovery.
        finalize_shutdown(store, anima, &goal.id);
        return finish_turn_run(rt, store, config, &goal.id, reason, started, run, false).await;
    }

    let action_interrupted = matches!(wait_end, TurnWaitEnd::ActionInterrupted(_));
    let result = match wait_end {
        TurnWaitEnd::Finished(result) | TurnWaitEnd::ActionInterrupted(result) => result,
        TurnWaitEnd::Shutdown => unreachable!(),
    };
    let usage = match &result {
        Ok(value) => usage_for_result(value, started),
        Err(_) => TurnUsage {
            duration_ms: started.elapsed().as_millis() as i64,
            ..TurnUsage::default()
        },
    };
    let run = TurnRun {
        result,
        usage,
        message_ids,
        turn_id: turn_id.clone(),
        shutdown: false,
        action_interrupted,
    };
    finish_turn_run(rt, store, config, &goal.id, reason, started, run, true).await
}

fn finalize_shutdown(store: &GoalStore, anima: &str, id: &str) {
    let _ = store.update_silent(anima, id, |_g| {
        // Leave turn intact so recovery knows it was cut off. Messages stay unread.
    });
}

fn usage_for_result(value: &Value, started: std::time::Instant) -> TurnUsage {
    let mut usage = TurnUsage::from_value(value.get("usage"));
    if usage.duration_ms == 0 {
        usage.duration_ms = value
            .get("duration_ms")
            .and_then(Value::as_i64)
            .unwrap_or(started.elapsed().as_millis() as i64);
    }
    usage
}

async fn finish_turn_run(
    rt: &AnimaRuntime,
    store: &GoalStore,
    config: &ContinuousModeConfig,
    goal_id: &str,
    reason: &str,
    _started: std::time::Instant,
    run: TurnRun,
    allow_continue: bool,
) -> bool {
    let anima = rt.ctx.anima.as_str();
    if run.shutdown {
        return true;
    }
    let now = rt.ctx.now();
    let offset = *now.offset();
    let now_iso = format_iso(&now);

    let current = match store.get(anima, goal_id) {
        Ok(goal) => goal,
        Err(_) => return false,
    };

    if current.status == GoalStatus::Closed {
        let _ = store.finish_turn(anima, goal_id, None, run.usage);
        return true;
    }

    // A human was first on the thread. Their run takes the turn over and finishes it.
    if run.result.as_ref().is_ok_and(|value| {
        value.get("action").and_then(Value::as_str) == Some(chat::GOAL_THREAD_BUSY)
    }) {
        return false;
    }

    // Messages of a turn that was interrupted or failed stay unread: it may not have handled them.
    if current.status == GoalStatus::Paused || run.action_interrupted {
        if current.turn.is_some() {
            let _ = store.finish_turn(anima, goal_id, None, run.usage);
        }
        let _ = store.update_silent(anima, goal_id, |g| {
            g.extra.insert(KEY_LAST_TURN_ENDED_AT.to_string(), json!(now_iso));
            g.extra.remove(KEY_NO_REPORT_RETRY);
        });
        return true;
    }

    let is_failure = match &run.result {
        Err(_) => true,
        Ok(value) => {
            let action = value.get("action").and_then(Value::as_str).unwrap_or("");
            let stop = value.get("stop_kind").and_then(Value::as_str).unwrap_or("");
            action == "error" && stop != "interrupted" && stop != "empty_response"
        }
    };

    if is_failure {
        handle_failure(rt, store, &current, &run, now, offset, now_iso);
        return true;
    }

    if !allow_continue {
        return true;
    }

    let interrupted = run
        .result
        .as_ref()
        .is_ok_and(|value| value.get("stop_kind").and_then(Value::as_str) == Some("interrupted"));
    let report_seen = current
        .turn
        .as_ref()
        .and_then(|turn| turn.extra.get("_report_seen"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        // A human sent the goal back while the turn was ending: that settled the turn.
        || current.turn.as_ref().is_none_or(|turn| turn.id != run.turn_id);
    let no_report_retry = current
        .extra
        .get(KEY_NO_REPORT_RETRY)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let was_revisit = current
        .turn
        .as_ref()
        .map(|turn| turn.reason.as_str() == "revisit" || reason == "revisit")
        .unwrap_or(reason == "revisit");

    let finished = match store.finish_turn(anima, goal_id, None, run.usage) {
        Ok(goal) => goal,
        Err(_) => return true,
    };
    if !run.message_ids.is_empty() && !interrupted {
        let _ = store.mark_delivered(anima, goal_id, &run.message_ids);
    }

    if report_seen {
        finalize_revisit(store, anima, goal_id, &finished, was_revisit, &now_iso);
        let _ = store.update_silent(anima, goal_id, |g| {
            g.extra.insert(KEY_LAST_TURN_ENDED_AT.to_string(), json!(now_iso));
            g.extra.remove(KEY_NO_REPORT_RETRY);
        });
        let _ = ensure_stalled_waiting(store, anima, goal_id, config, &now_iso);
        return true;
    }

    // No report: ask once more in the same thread for the report only.
    let needs_retry = !no_report_retry;
    let _ = store.update_silent(anima, goal_id, |g| {
        g.extra.insert(KEY_LAST_TURN_ENDED_AT.to_string(), json!(now_iso));
        if needs_retry {
            g.extra.insert(KEY_NO_REPORT_RETRY.to_string(), json!(true));
        } else {
            g.extra.remove(KEY_NO_REPORT_RETRY);
        }
    });
    if !needs_retry {
        finalize_revisit(store, anima, goal_id, &finished, was_revisit, &now_iso);
        let _ = store.set_waiting(anima, goal_id, "no_report", "server");
        let _ = store.update_silent(anima, goal_id, |g| {
            g.extra.insert(KEY_LAST_TURN_ENDED_AT.to_string(), json!(now_iso));
        });
        return true;
    }

    if rt.is_shutting_down() {
        return true;
    }
    let fresh = match store.get(anima, goal_id) {
        Ok(goal) => goal,
        Err(_) => return true,
    };
    if !matches!(fresh.status, GoalStatus::Active | GoalStatus::Waiting) || fresh.turn.is_some() {
        return true;
    }
    let _ = Box::pin(start_and_run_turn(rt, store, config, &fresh, "report_only")).await;
    true
}

fn ensure_stalled_waiting(
    store: &GoalStore,
    anima: &str,
    id: &str,
    config: &ContinuousModeConfig,
    now_iso: &str,
) -> Result<(), ()> {
    let Ok(goal) = store.get(anima, id) else {
        return Ok(());
    };
    if matches!(goal.status, GoalStatus::Active | GoalStatus::Waiting)
        && goal.stalled_turns >= config.max_turns_without_progress.max(1)
        && goal.status_reason != "stalled"
    {
        let _ = store.set_waiting(anima, id, "stalled", "server");
        let _ = store.update_silent(anima, id, |g| {
            g.extra.insert(KEY_LAST_TURN_ENDED_AT.to_string(), json!(now_iso));
        });
    }
    Ok(())
}

fn finalize_revisit(
    store: &GoalStore,
    anima: &str,
    id: &str,
    finished: &Goal,
    was_revisit: bool,
    now_iso: &str,
) {
    let markers_present = finished.extra.contains_key(KEY_REVISIT_LEVEL);
    if !was_revisit {
        return;
    }
    if markers_present {
        let level = finished
            .extra
            .get(KEY_REVISIT_LEVEL)
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        let _ = store.update_silent(anima, id, |g| {
            g.extra.insert(KEY_REVISIT_LEVEL.to_string(), json!(level + 1));
            g.extra.insert(KEY_LAST_PROGRESS_AT.to_string(), json!(now_iso));
        });
    }
}

fn handle_failure(
    rt: &AnimaRuntime,
    store: &GoalStore,
    goal: &Goal,
    run: &TurnRun,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
    now_iso: String,
) {
    let anima = rt.ctx.anima.as_str();
    let raw_reason = match &run.result {
        Ok(value) => value
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Err(_) => String::new(),
    };
    let detail = match &run.result {
        Ok(value) => {
            let summary = value
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("");
            let other = value.get("error").and_then(Value::as_str).unwrap_or("");
            if !summary.trim().is_empty() {
                summary.to_string()
            } else if !other.trim().is_empty() {
                other.to_string()
            } else {
                raw_reason.clone()
            }
        }
        Err(err) => err.clone(),
    };
    let normalized_reason = raw_reason.replace('_', " ");
    let combined = format!("{normalized_reason} {detail}").trim().to_string();
    let now_epoch = epoch(now);
    let (classified, hint) = classify_llm_error_message_with_now(&combined, now_epoch);
    let mapped = map_failover_reason(&raw_reason);
    let effective_reason = if classified != FailoverReason::Unknown {
        classified
    } else if mapped != FailoverReason::Unknown {
        mapped
    } else {
        FailoverReason::Unknown
    };
    let reason_label = if effective_reason != FailoverReason::Unknown {
        effective_reason.value().to_string()
    } else if !raw_reason.trim().is_empty() {
        raw_reason.trim().to_string()
    } else {
        "error".to_string()
    };

    let failures_after = goal.failures + 1;
    let base_secs = match failures_after {
        1 => 60,
        2 => 300,
        3 => 900,
        _ => 3600,
    };
    let known_delay = match effective_reason {
        FailoverReason::RateLimit | FailoverReason::Overloaded => hint
            .reset_in_s
            .or(hint.backoff_s)
            .filter(|v| *v > 0.0)
            .map(|v| v.ceil() as i64),
        FailoverReason::QuotaExhausted => hint
            .reset_in_s
            .or(hint.backoff_s)
            .filter(|v| *v > 0.0)
            .map(|v| v.ceil() as i64),
        FailoverReason::Auth
        | FailoverReason::Billing
        | FailoverReason::ModelUnavailable => hint
            .reset_in_s
            .or(hint.backoff_s)
            .filter(|v| *v > 0.0)
            .map(|v| v.ceil() as i64),
        _ => None,
    };
    let delay_secs = known_delay.unwrap_or(base_secs).max(1);
    let mut retry_dt = now + ChronoDuration::seconds(delay_secs);
    let full_config = load_config(Some(rt.ctx.data_dir.as_path())).unwrap_or_default();
    if let Some(guard_until) = guard_blocked_until(rt, &full_config) {
        // Rate/usage reset hints are already exact known reset times; the guard may add its
        // safety margin, but a pre-seeded provider block should still be respected.
        let is_known_reset = matches!(
            effective_reason,
            FailoverReason::RateLimit | FailoverReason::Overloaded | FailoverReason::QuotaExhausted
        ) && known_delay.is_some();
        if !is_known_reset || guard_until > retry_dt + ChronoDuration::seconds(10) {
            if guard_until > retry_dt {
                retry_dt = guard_until;
            }
        }
    }
    let retry_iso = format_iso(&retry_dt);
    let _ = store.fail_turn(anima, &goal.id, &reason_label, Some(&retry_iso));
    record_failure_usage(store, anima, &goal.id, &run.usage, now);
    let _ = store.update_silent(anima, &goal.id, |g| {
        g.extra.insert(KEY_LAST_TURN_ENDED_AT.to_string(), json!(now_iso));
    });
    let _ = offset;
}

fn map_failover_reason(raw: &str) -> FailoverReason {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auth" => FailoverReason::Auth,
        "billing" => FailoverReason::Billing,
        "quota_exhausted" | "quota" => FailoverReason::QuotaExhausted,
        "rate_limit" | "ratelimit" => FailoverReason::RateLimit,
        "overloaded" => FailoverReason::Overloaded,
        "context_overflow" => FailoverReason::ContextOverflow,
        "payload_too_large" => FailoverReason::PayloadTooLarge,
        "content_policy" => FailoverReason::ContentPolicy,
        "timeout" => FailoverReason::Timeout,
        "network" => FailoverReason::Network,
        "server_error" => FailoverReason::ServerError,
        "invalid_request" => FailoverReason::InvalidRequest,
        "model_unavailable" => FailoverReason::ModelUnavailable,
        _ => FailoverReason::Unknown,
    }
}

fn record_failure_usage(
    store: &GoalStore,
    anima: &str,
    id: &str,
    usage: &TurnUsage,
    now: DateTime<FixedOffset>,
) {
    let today = now.date_naive();
    let today_key = today.format("%Y-%m-%d").to_string();
    let cutoff = today - ChronoDuration::days(29);
    let _ = store.update_silent(anima, id, |g| {
        let day = g.usage.entry(today_key.clone()).or_default();
        day.turns += 1;
        day.input_tokens += usage.input_tokens;
        day.output_tokens += usage.output_tokens;
        day.cache_read_tokens += usage.cache_read_tokens;
        day.cache_write_tokens += usage.cache_write_tokens;
        day.duration_ms += usage.duration_ms;
        g.usage.retain(|key, _| {
            chrono::NaiveDate::parse_from_str(key, "%Y-%m-%d")
                .map(|date| date >= cutoff)
                .unwrap_or(false)
        });
        while g.usage.len() > 30 {
            if let Some(first) = g.usage.keys().next().cloned() {
                g.usage.remove(&first);
            } else {
                break;
            }
        }
    });
}
