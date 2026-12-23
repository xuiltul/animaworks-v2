//! Replays `scripts/golden/inbox_rate.py`: frozen-time v1 limiter traces are
//! compared raw text by running the same scripted steps through
//! `InboxRateLimiter` with explicit DATA directories.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, FixedOffset};
use serde_json::{Value, json};

use super::{InboxRateLimiter, InboxRunOutcome};

const BASE_ISO: &str = "2026-01-02T03:04:05+09:00";

fn base_dt() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(BASE_ISO).expect("base timestamp")
}

fn at_time(at: f64) -> DateTime<FixedOffset> {
    base_dt() + Duration::milliseconds((at * 1000.0).round() as i64)
}

fn fmt_bool(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

fn fmt_num(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn fmt_time(value: Option<DateTime<FixedOffset>>) -> String {
    let Some(dt) = value else {
        return "-".to_string();
    };
    let mut out = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = dt.timestamp_subsec_nanos();
    if nanos != 0 {
        out.push_str(&format!(".{:06}", nanos / 1000));
    }
    let offset = dt.offset().local_minus_utc();
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.abs();
    out.push_str(&format!("{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60));
    out
}

fn seconds(seconds: f64) -> Duration {
    Duration::milliseconds((seconds * 1000.0).round() as i64)
}

#[derive(Clone)]
struct Snapshot {
    pending: bool,
    accepting: bool,
    running: bool,
    wake: bool,
    deferred_due: Option<DateTime<FixedOffset>>,
    trigger_due: bool,
    failure_retry_until: Option<DateTime<FixedOffset>>,
    quiet_started: Option<DateTime<FixedOffset>>,
    quiet_last: Option<DateTime<FixedOffset>>,
    quiet_count: usize,
    anima_busy: bool,
    disabled_skip_log: Option<DateTime<FixedOffset>>,
    silent: bool,
    unread: usize,
    enabled: bool,
}

impl Snapshot {
    fn from_limiter(limiter: &InboxRateLimiter) -> Self {
        Self {
            pending: limiter.pending_trigger,
            accepting: limiter.accepting_work,
            running: limiter.running,
            wake: limiter.wake_requested,
            deferred_due: limiter.deferred_due_at,
            trigger_due: limiter.deferred_trigger_due,
            failure_retry_until: limiter.failure_retry_until,
            quiet_started: limiter.quiet_wait_started_at,
            quiet_last: limiter.quiet_wait_last_arrival_at,
            quiet_count: limiter.quiet_wait_message_count,
            anima_busy: limiter.anima_busy,
            disabled_skip_log: limiter.last_disabled_skip_log,
            silent: limiter.silent,
            unread: limiter.unread_count(),
            enabled: limiter.anima_enabled(),
        }
    }
}

fn compute_next_due(
    state: &Snapshot,
    now: DateTime<FixedOffset>,
    quiet_seconds: f64,
    max_wait_seconds: f64,
) -> Option<DateTime<FixedOffset>> {
    if !state.accepting || state.running {
        return None;
    }
    if state.wake {
        return Some(now);
    }
    let mut due = now + seconds(45.0);
    if let Some(deferred) = state.deferred_due {
        due = due.min(deferred);
    }
    if let Some(started) = state.quiet_started {
        if quiet_seconds <= 0.0 {
            due = due.min(now);
        } else {
            let last = state.quiet_last.unwrap_or(started);
            let quiet_deadline = last + seconds(quiet_seconds);
            let max_deadline = started + seconds(max_wait_seconds);
            let deadline = quiet_deadline.min(max_deadline);
            due = due.min(deadline);
        }
    }
    Some(due)
}

fn begin_decision(
    state: &Snapshot,
    began: bool,
    now: DateTime<FixedOffset>,
    quiet_seconds: f64,
    max_wait_seconds: f64,
) -> String {
    if began {
        return "run now".to_string();
    }
    if state.running {
        return "skip (running)".to_string();
    }
    if !state.accepting {
        return "skip (quiesced)".to_string();
    }
    if state.unread == 0 {
        return "skip (no unread)".to_string();
    }
    if !state.enabled {
        return "skip (disabled)".to_string();
    }
    if let Some(deferred) = state.deferred_due
        && deferred > now
    {
        return format!("defer until {}", fmt_time(Some(deferred)));
    }
    if let Some(started) = state.quiet_started {
        let last = state.quiet_last.unwrap_or(started);
        let deadline = (last + seconds(quiet_seconds)).min(started + seconds(max_wait_seconds));
        if deadline > now {
            return format!("defer until {}", fmt_time(Some(deadline)));
        }
    }
    "skip".to_string()
}

fn finish_decision(state: &Snapshot, now: DateTime<FixedOffset>) -> String {
    if let Some(deferred) = state.deferred_due
        && deferred > now
    {
        return format!("defer until {}", fmt_time(Some(deferred)));
    }
    if state.wake {
        return "wake now".to_string();
    }
    "idle".to_string()
}

fn format_state(state: &Snapshot) -> String {
    [
        format!("pending={}", fmt_bool(state.pending)),
        format!("accepting={}", fmt_bool(state.accepting)),
        format!("running={}", fmt_bool(state.running)),
        format!("wake={}", fmt_bool(state.wake)),
        format!("deferred_due={}", fmt_time(state.deferred_due)),
        format!("trigger_due={}", fmt_bool(state.trigger_due)),
        format!(
            "failure_retry_until={}",
            fmt_time(state.failure_retry_until)
        ),
        format!("quiet_started={}", fmt_time(state.quiet_started)),
        format!("quiet_last={}", fmt_time(state.quiet_last)),
        format!("quiet_count={}", state.quiet_count),
        format!("anima_busy={}", fmt_bool(state.anima_busy)),
        format!("disabled_skip_log={}", fmt_time(state.disabled_skip_log)),
        format!("silent={}", fmt_bool(state.silent)),
        format!("unread={}", state.unread),
        format!("enabled={}", fmt_bool(state.enabled)),
    ]
    .join(" ")
}

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture dirs");
    }
    fs::write(path, serde_json::to_string(value).expect("serialize json")).expect("write json");
}

fn step(
    limiter: &mut InboxRateLimiter,
    step: &Value,
    now: DateTime<FixedOffset>,
    quiet_seconds: f64,
    max_wait_seconds: f64,
    anima_dir: &Path,
    inbox_dir: &Path,
) -> (String, String) {
    let op = step["op"].as_str().expect("op");
    match op {
        "add_file" | "message" => {
            let filename = step["file"].as_str().expect("file");
            write_json(&inbox_dir.join(filename), &step["message"]);
            if op == "message" {
                limiter.on_message(now);
            }
            (format!("{op} {filename}"), "-".to_string())
        }
        "remove_file" => {
            let filename = step["file"].as_str().expect("file");
            fs::remove_file(inbox_dir.join(filename)).expect("remove message");
            (format!("remove_file {filename}"), "-".to_string())
        }
        "set_enabled" => {
            let enabled = step["enabled"].as_bool().expect("enabled");
            write_json(&anima_dir.join("status.json"), &json!({"enabled": enabled}));
            (
                format!("set_enabled {}", fmt_bool(enabled)),
                "-".to_string(),
            )
        }
        "set_lock_busy" => {
            let busy = step["busy"].as_bool().expect("busy");
            limiter.set_anima_lock_busy(busy);
            (format!("set_lock_busy {}", fmt_bool(busy)), "-".to_string())
        }
        "lock_released" => {
            limiter.on_lock_released(now);
            ("lock_released".to_string(), "-".to_string())
        }
        "next_due" => {
            let state = Snapshot::from_limiter(limiter);
            let due = compute_next_due(&state, now, quiet_seconds, max_wait_seconds);
            ("next_due".to_string(), fmt_time(due))
        }
        "begin" => {
            let began = limiter.begin(now);
            let state = Snapshot::from_limiter(limiter);
            (
                "begin".to_string(),
                begin_decision(&state, began, now, quiet_seconds, max_wait_seconds),
            )
        }
        "finish" => {
            let success = step.get("success").and_then(Value::as_bool).unwrap_or(true);
            let action = step.get("action").and_then(Value::as_str).unwrap_or("");
            let reason = step.get("reason").and_then(Value::as_str).unwrap_or("");
            let outcome = InboxRunOutcome {
                success,
                action: action.to_string(),
                reason: reason.to_string(),
            };
            limiter.finish(&outcome, now);
            let state = Snapshot::from_limiter(limiter);
            let reason_text = if reason.is_empty() { "-" } else { reason };
            (
                format!(
                    "finish success={} action={action} reason={reason_text}",
                    fmt_bool(success)
                ),
                finish_decision(&state, now),
            )
        }
        "quiesce" => {
            limiter.quiesce();
            ("quiesce".to_string(), "quiesced".to_string())
        }
        other => panic!("unknown op: {other}"),
    }
}

fn run_scenario(script: &Value) -> String {
    let name = script["name"].as_str().expect("scenario name");
    let quiet_seconds = script["quiet_seconds"].as_f64().expect("quiet_seconds");
    let max_wait_seconds = script["max_wait_seconds"]
        .as_f64()
        .expect("max_wait_seconds");
    let tmp = tempfile::tempdir().expect("tempdir");
    let data = tmp.path();
    let anima_dir = data.join("animas/alice");
    let inbox_dir = data.join("shared/inbox/alice");
    fs::create_dir_all(&anima_dir).expect("anima dir");
    fs::create_dir_all(&inbox_dir).expect("inbox dir");
    write_json(&anima_dir.join("status.json"), &json!({"enabled": true}));
    write_json(
        &data.join("config.json"),
        &json!({
            "inbox": {
                "inbox_quiet_seconds": quiet_seconds,
                "inbox_quiet_max_wait_seconds": max_wait_seconds,
            }
        }),
    );
    let mut limiter = InboxRateLimiter::new(&anima_dir, data);
    let mut lines = vec![format!(
        "scenario={name} quiet_seconds={} max_wait_seconds={}",
        fmt_num(quiet_seconds),
        fmt_num(max_wait_seconds)
    )];
    for item in script["steps"].as_array().expect("steps") {
        let at = item["at"].as_f64().expect("at");
        let now = at_time(at);
        let (event, decision) = step(
            &mut limiter,
            item,
            now,
            quiet_seconds,
            max_wait_seconds,
            &anima_dir,
            &inbox_dir,
        );
        let state = Snapshot::from_limiter(&limiter);
        lines.push(format!(
            "{} | {event} | decision={decision} | state={}",
            fmt_time(Some(now)),
            format_state(&state)
        ));
    }
    lines.join("\n") + "\n"
}

fn golden_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/inbox_rate")
}

#[test]
fn replays_v1_rate_limiter_goldens() {
    let fixture = golden_fixture();
    let scripts_dir = fixture.join("seed/scripts");
    let mut scripts: Vec<PathBuf> = fs::read_dir(&scripts_dir)
        .expect("read scripts")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    scripts.sort();
    assert!(!scripts.is_empty(), "expected seed scripts");
    for path in scripts {
        let script: Value = serde_json::from_str(&fs::read_to_string(&path).expect("read script"))
            .expect("parse script");
        let name = script["name"].as_str().expect("name");
        let actual = run_scenario(&script);
        let expected_path = fixture.join("expected").join(format!("{name}.txt"));
        let expected = fs::read_to_string(&expected_path).expect("read expected");
        assert_eq!(actual, expected, "rate limiter golden mismatch for {name}");
    }
}
