//! MCP comms tools (v1 `core/tooling/handler_comms.py`).
use crate::data::Profile;
use crate::rt::activity::{ActivityLogger, Clock};
use crate::rt::assets;
use crate::rt::comms::attachments::{StageError, stage_outbound_file};
use crate::rt::comms::channels;
use crate::rt::comms::channels::{BoardAction, BoardRuntime, PostOptions, Principal};
use crate::rt::comms::external::send_external;
use crate::rt::comms::interactive::{
    InteractionCreateError, InteractionCreateInput, InteractionRequest, ServerConfig,
    create_interaction_resilient, post_server_json, response_json,
};
use crate::rt::comms::notifier::HumanNotifier;
use crate::rt::comms::recipients::resolve_recipient;
use crate::rt::config::{Config, load_config};
use crate::rt::engine::litellm::builtin::file_policy_error;
use crate::rt::mcp::ctx::{Handler, ToolCtx};
use crate::rt::messenger::{Messenger, SendOptions};
use crate::rt::paths;
use crate::rt::state::{
    app_offset, format_iso, now_local, parse_iso_aware, serialize_json, serialize_json_compact,
};
use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_ORIGIN_CHAIN_LENGTH: usize = 10;
const BUSY_NOTICE_MIN_ELAPSED_SECONDS: i64 = 600;

pub fn tools() -> Vec<(&'static str, Handler)> {
    vec![
        ("send_message", send_message),
        ("post_channel", post_channel),
        ("read_channel", read_channel),
        ("read_dm_history", read_dm_history),
        ("attach_file", attach_file),
        ("call_human", call_human),
    ]
}

fn clock_for(ctx: &ToolCtx) -> Clock {
    let fixed = ctx.fixed_now;
    Arc::new(move || fixed.unwrap_or_else(now_local))
}

fn error_result(error_type: &str, message: &str, suggestion: &str) -> String {
    let mut map = Map::new();
    map.insert("status".into(), Value::String("error".into()));
    map.insert("error_type".into(), Value::String(error_type.into()));
    map.insert("message".into(), Value::String(message.into()));
    if !suggestion.is_empty() {
        map.insert("suggestion".into(), Value::String(suggestion.into()));
    }
    serialize_json_compact(&Value::Object(map))
}

fn error_result_with_context(
    error_type: &str,
    message: &str,
    context: Option<Value>,
    suggestion: &str,
) -> String {
    let mut map = Map::new();
    map.insert("status".into(), Value::String("error".into()));
    map.insert("error_type".into(), Value::String(error_type.into()));
    map.insert("message".into(), Value::String(message.into()));
    if let Some(context) = context
        && python_truthy(Some(&context))
    {
        map.insert("context".into(), context);
    }
    if !suggestion.is_empty() {
        map.insert("suggestion".into(), Value::String(suggestion.into()));
    }
    serialize_json_compact(&Value::Object(map))
}

fn py_str_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        py_repr_value(&Value::String(k.clone())),
                        py_repr_value(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn py_repr_value(value: &Value) -> String {
    match value {
        Value::String(s) => format!("'{s}'"),
        other => py_str_value(other),
    }
}

fn python_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn py_or_default(args: &Value, key: &str, default: &str) -> String {
    match args.get(key) {
        None => default.to_string(),
        Some(value) => {
            if python_truthy(Some(value)) {
                py_str_value(value)
            } else {
                default.to_string()
            }
        }
    }
}

fn raw_or_default_string(args: &Value, key: &str, default: &str) -> String {
    match args.get(key) {
        None => default.to_string(),
        Some(Value::Null) => String::new(),
        Some(value) => {
            if python_truthy(Some(value)) {
                py_str_value(value)
            } else {
                String::new()
            }
        }
    }
}

fn sync_phone_alert(ctx: &ToolCtx, subject: &str, body: &str) -> String {
    let server = ServerConfig::from_ctx(&ctx.data_dir, &ctx.env);
    let future = crate::rt::phone::urgent::request_phone_alert_at(
        &server.base_url,
        server.token.as_deref(),
        &ctx.data_dir,
        subject,
        body,
        &ctx.anima,
    );
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(future),
        Err(_) => "phone: ERROR - RequestError".to_string(),
    }
}

fn urgent_phone_context(ctx: &ToolCtx, args: &Value) -> Option<Value> {
    let priority = args.get("priority");
    if priority != Some(&Value::String("urgent".to_string())) {
        return None;
    }
    let subject_value = args.get("subject");
    let body_value = args.get("body");
    if !python_truthy(subject_value) || !python_truthy(body_value) {
        return None;
    }
    let subject = py_str_value(subject_value.expect("truthy"));
    let body = py_str_value(body_value.expect("truthy"));
    let status = sync_phone_alert(ctx, &subject, &body);
    Some(json!({"phone": status}))
}

fn default_approver_ids(config: &Config) -> Vec<String> {
    let Some(interaction) = config.extra.get("interaction").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(raw) = interaction.get("default_approver_ids") else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    match raw {
        Value::Array(items) => {
            for item in items {
                let s = py_str_value(item);
                let s = s.trim();
                if !s.is_empty() {
                    out.push(s.to_string());
                }
            }
        }
        Value::Object(map) => {
            for value in map.values() {
                if let Value::Array(items) = value {
                    for item in items {
                        let s = py_str_value(item);
                        let s = s.trim();
                        if !s.is_empty() {
                            out.push(s.to_string());
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn local_call_human_key(ctx: &mut ToolCtx, sha: &Value) -> Option<String> {
    let slot = format!("{}\u{1f}{}", ctx.anima, ctx.tool_session_id);
    let mut keys = match ctx.state.extra.remove("call_human_keys") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let key = if let Some(Value::String(existing)) = keys.get(&slot) {
        existing.clone()
    } else {
        if keys.len() >= 256
            && let Some(first) = keys.keys().next().cloned()
        {
            keys.remove(&first);
        }
        let mut bytes = [0u8; 4];
        let generated = if let Ok(mut file) = fs::File::open("/dev/urandom")
            && file.read_exact(&mut bytes).is_ok()
        {
            bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
        } else {
            uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
        };
        keys.insert(slot.clone(), Value::String(generated.clone()));
        generated
    };
    ctx.state
        .extra
        .insert("call_human_keys".into(), Value::Object(keys));
    let candidate = py_str_value(sha).trim().to_lowercase();
    if candidate == key { None } else { Some(key) }
}

pub(crate) fn resolve_anima_name(raw: &str, config: Option<&Config>) -> String {
    let stripped = raw.trim();
    let lower = stripped.to_lowercase();
    let Some(config) = config else {
        return lower;
    };
    if config.animas.contains_key(&lower) {
        return lower;
    }
    for (canonical, cfg) in &config.animas {
        for alias in &cfg.aliases {
            let alias_trimmed = alias.trim();
            if alias_trimmed.to_lowercase() == lower || alias_trimmed == stripped {
                return canonical.clone();
            }
        }
    }
    lower
}

fn known_animas(animas_dir: &Path) -> BTreeSet<String> {
    let mut known = BTreeSet::new();
    let Ok(entries) = fs::read_dir(animas_dir) else {
        return known;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            known.insert(name.to_string());
        }
    }
    known
}

pub(crate) fn build_outgoing_origin_chain(origin: &str, chain: &[String]) -> Vec<String> {
    let mut out = chain.to_vec();
    if !origin.is_empty() && !out.iter().any(|v| v == origin) {
        out.push(origin.to_string());
    }
    if !out.iter().any(|v| v == "anima") {
        out.push("anima".to_string());
    }
    out.truncate(MAX_ORIGIN_CHAIN_LENGTH);
    out
}

pub(crate) fn checked_company_membership(name: &str, animas_dir: &Path) -> (bool, Option<String>) {
    if name.is_empty() {
        return (false, None);
    }
    let root = fs::canonicalize(animas_dir).unwrap_or_else(|_| animas_dir.to_path_buf());
    let lexical = root.join(name);
    let candidate = fs::canonicalize(&lexical).unwrap_or(lexical);
    if candidate.parent() != Some(root.as_path()) {
        return (false, None);
    }
    read_anima_company_checked(&candidate)
}

pub(crate) fn read_anima_company_checked(anima_dir: &Path) -> (bool, Option<String>) {
    if !anima_dir.is_dir() {
        return (false, None);
    }
    let status_path = anima_dir.join("status.json");
    if !status_path.is_file() {
        return (false, None);
    }
    let Ok(text) = fs::read_to_string(&status_path) else {
        return (false, None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (false, None);
    };
    let Some(obj) = value.as_object() else {
        return (false, None);
    };
    let company = obj
        .get("company")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (true, company)
}

pub(crate) fn company_display_name(company: &str, data_dir: &Path) -> String {
    let company = company.trim();
    if !company.is_empty() && !company.contains('/') && company != "." && company != ".." {
        let path = data_dir
            .join("companies")
            .join(company)
            .join("company.json");
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text)
            && let Some(name) = obj.get("display_name").and_then(Value::as_str)
            && !name.trim().is_empty()
        {
            return name.trim().to_string();
        }
    }
    company.to_string()
}

pub(crate) fn company_boundary_error(ctx: &ToolCtx, to: &str, animas_dir: &Path) -> Option<String> {
    let (from_readable, from_company) = checked_company_membership(&ctx.anima, animas_dir);
    let (to_readable, to_company) = checked_company_membership(to, animas_dir);
    let (cross, fail_closed, display_name) = if from_readable && to_readable {
        let cross = match (&from_company, &to_company) {
            (Some(a), Some(b)) => a != b,
            _ => false,
        };
        let display_name = if cross {
            company_display_name(to_company.as_deref().unwrap_or(""), &ctx.data_dir)
        } else {
            String::new()
        };
        (cross, false, display_name)
    } else {
        // The live server fallback in v1 is best-effort; when it is unavailable the
        // boundary check fails closed.
        (true, true, String::new())
    };
    if !cross {
        return None;
    }
    if fail_closed {
        Some(assets::t("handler.company_boundary_unverifiable", &[]))
    } else {
        Some(assets::t(
            "handler.cross_company_message_blocked",
            &[("display_name", display_name.as_str())],
        ))
    }
}

#[derive(Clone)]
struct RunTrigger {
    id: String,
    from: String,
    kind: String,
    thread_id: String,
    board_channel: String,
    board_post_id: String,
}

fn current_run_triggers(raw: Option<&str>) -> Vec<RunTrigger> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut triggers = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let id = match obj.get("id") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => continue,
        };
        let from = match obj.get("from") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => continue,
        };
        let kind = match obj.get("type") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::Null) | Some(Value::String(_)) | None => "message".to_string(),
            Some(other) => other.to_string(),
        };
        if !seen.insert((kind.clone(), id.clone())) {
            continue;
        }
        let optional_string = |key: &str| match obj.get(key) {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => String::new(),
        };
        triggers.push(RunTrigger {
            id,
            from,
            kind,
            thread_id: optional_string("thread_id"),
            board_channel: optional_string("board_channel"),
            board_post_id: optional_string("board_post_id"),
        });
    }
    triggers
}

fn resolve_dm_reply(
    to: &str,
    triggers: &[RunTrigger],
    mut reply_to: String,
    mut thread_id: String,
) -> (String, String, Option<String>) {
    let trigger_id = triggers.last().map(|t| t.id.clone());
    let message_trigger = trigger_id.filter(|id| !id.is_empty());
    // An answer to a goal goes back to that goal, whatever thread the model wrote.
    if crate::rt::goals::goal_id_from_thread(&thread_id).is_none()
        && let Some(asked) = triggers.iter().rev().find(|trigger| {
            trigger.from == to
                && (reply_to.is_empty() || trigger.id == reply_to)
                && crate::rt::goals::goal_id_from_thread(&trigger.thread_id).is_some()
        })
    {
        thread_id = asked.thread_id.clone();
    }
    if !reply_to.is_empty() || triggers.is_empty() {
        return (reply_to, thread_id, message_trigger);
    }
    for trigger in triggers.iter().rev() {
        if trigger.from != to || trigger.kind == "board_mention" {
            continue;
        }
        if trigger.id.is_empty() {
            continue;
        }
        if thread_id.is_empty() {
            thread_id = trigger.thread_id.clone();
        }
        reply_to = trigger.id.clone();
        return (reply_to, thread_id, message_trigger);
    }
    (reply_to, thread_id, message_trigger)
}

fn persist_replied_to(ctx: &ToolCtx, to: &str, success: bool) {
    let session_type = if ctx.session_type.is_empty() {
        "unknown"
    } else {
        ctx.session_type.as_str()
    };
    let thread = if ctx.thread_id.is_empty() {
        "default"
    } else {
        ctx.thread_id.as_str()
    };
    let dir = ctx
        .anima_dir
        .join("run")
        .join("replied_to")
        .join(session_type);
    let path = dir.join(format!("{thread}.jsonl"));
    let mut map = Map::new();
    map.insert("to".into(), Value::String(to.to_string()));
    map.insert("success".into(), Value::Bool(success));
    map.insert(
        "session_type".into(),
        Value::String(ctx.session_type.clone()),
    );
    map.insert("thread_id".into(), Value::String(ctx.thread_id.clone()));
    map.insert("request_id".into(), Value::String(ctx.request_id.clone()));
    let line = format!("{}\n", serialize_json_compact(&Value::Object(map)));
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn notify_message_sent(ctx: &ToolCtx, from_person: &str, to_person: &str, content: &str, id: &str) {
    let pid_path = ctx.data_dir.join("server.pid");
    if !pid_path.exists() {
        return;
    }
    let Ok(pid_text) = fs::read_to_string(&pid_path) else {
        return;
    };
    let Ok(pid) = pid_text.trim().parse::<i32>() else {
        return;
    };
    if pid <= 0 {
        return;
    }
    let base_url = ctx
        .env
        .get("ANIMAWORKS_SERVER_URL")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("http://localhost:18500");
    let rest = base_url.strip_prefix("http://").unwrap_or(base_url);
    let (host_port, base_path) = match rest.split_once('/') {
        Some((host, path)) => (host, format!("/{path}")),
        None => (rest, String::new()),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().unwrap_or(80)),
        None => (host_port, 80),
    };
    let Ok(mut addrs) = (host, port).to_socket_addrs() else {
        return;
    };
    let Some(addr) = addrs.next() else {
        return;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) else {
        return;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut payload = Map::new();
    payload.insert("from_person".into(), Value::String(from_person.to_string()));
    payload.insert("to_person".into(), Value::String(to_person.to_string()));
    payload.insert(
        "content".into(),
        Value::String(content.chars().take(200).collect()),
    );
    payload.insert("message_id".into(), Value::String(id.to_string()));
    let body = serialize_json_compact(&Value::Object(payload));
    let token = ctx
        .env
        .get("ANIMAWORKS_INTERNAL_AUTH")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fs::read_to_string(ctx.data_dir.join("run/internal_api.auth"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    let path = format!("{base_path}/api/internal/message-sent");
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(token) = token {
        request.push_str(&format!("X-AnimaWorks-Internal-Auth: {token}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");
    request.push_str(&body);
    // v1 `notify_server_message_sent` waits up to 5 s for the answer. Closing right after the
    // write lets the server drop the request before it wakes the recipient's inbox.
    if stream.write_all(request.as_bytes()).is_ok() {
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
    }
}

fn read_recipient_inbox_busy(
    shared_dir: &Path,
    to: &str,
    now: &DateTime<FixedOffset>,
) -> Option<(DateTime<FixedOffset>, u32, Option<DateTime<FixedOffset>>)> {
    let data_dir = shared_dir.parent()?;
    let sidecar = data_dir
        .join("run")
        .join("animas")
        .join(format!("{to}.busy.json"));
    let text = fs::read_to_string(sidecar).ok()?;
    let value = serde_json::from_str::<Value>(&text).ok()?;
    let obj = value.as_object()?;
    let lanes = obj.get("lanes").and_then(Value::as_array)?;
    if !lanes.iter().any(|v| v.as_str() == Some("inbox")) {
        return None;
    }
    let lane_started = obj.get("lane_started_at").and_then(Value::as_object);
    let mut since = lane_started
        .and_then(|lane| lane.get("inbox"))
        .and_then(Value::as_str)
        .and_then(parse_iso_aware);
    if since.is_none() {
        since = obj
            .get("busy_since")
            .and_then(Value::as_str)
            .and_then(parse_iso_aware);
    }
    let since = since?;
    if (*now - since).num_seconds() < BUSY_NOTICE_MIN_ELAPSED_SECONDS {
        return None;
    }
    let inbox_dir = shared_dir.join("inbox").join(to);
    let mut count: u32 = 0;
    let mut oldest: Option<SystemTime> = None;
    for entry in fs::read_dir(inbox_dir).ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") || !path.is_file() {
            continue;
        }
        let modified = entry.metadata().ok()?.modified().ok()?;
        count += 1;
        oldest = Some(match oldest {
            Some(current) if current <= modified => current,
            _ => modified,
        });
    }
    let oldest_at = oldest.map(|time| {
        let secs = time
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        DateTime::from_timestamp(secs, 0)
            .map(|utc| utc.with_timezone(&app_offset()))
            .unwrap_or_else(now_local)
    });
    Some((since, count, oldest_at))
}

fn build_recipient_busy_notice(
    ctx: &ToolCtx,
    to: &str,
    shared_dir: &Path,
    now: &DateTime<FixedOffset>,
) -> String {
    let Some((since, count, oldest_at)) = read_recipient_inbox_busy(shared_dir, to, now) else {
        return String::new();
    };
    let minutes = (*now - since).num_seconds().div_euclid(60);
    let elapsed = if minutes >= 60 {
        format!("{}h{:02}m", minutes / 60, minutes % 60)
    } else {
        format!("{minutes}m")
    };
    let since_text = since.format("%H:%M").to_string();
    let count_text = count.to_string();
    let mut notice = assets::t(
        "handler.send_recipient_inbox_busy",
        &[
            ("to", to),
            ("since", since_text.as_str()),
            ("elapsed", elapsed.as_str()),
            ("count", count_text.as_str()),
        ],
    );
    if let Some(oldest) = oldest_at {
        let oldest_text = oldest.format("%H:%M").to_string();
        notice.push_str(&assets::t(
            "handler.send_recipient_inbox_oldest",
            &[("oldest", oldest_text.as_str())],
        ));
    }
    let _ = ctx;
    notice
}

fn build_send_feedback(ctx: &ToolCtx, to: &str, clock: &Clock) -> String {
    let activity = ActivityLogger::with_clock_arc(ctx.anima_dir.clone(), clock.clone());
    let types = [String::from("message_sent")];
    let entries = activity.recent(2, 500, Some(&types[..]), Some(to));
    let cutoff = clock() - chrono::Duration::hours(24);
    let sent: Vec<_> = entries
        .into_iter()
        .filter(|entry| entry.to_person == to)
        .filter(|entry| parse_iso_aware(&entry.ts).is_some_and(|ts| ts >= cutoff))
        .collect();
    let count = sent.len();
    if count == 0 {
        return String::new();
    }
    let recent_summaries = &sent[count.saturating_sub(3)..];
    let count_text = count.to_string();
    let mut lines = vec![assets::t(
        "handler.send_feedback_header",
        &[("to", to), ("count", count_text.as_str())],
    )];
    let prefix = format!("→ {to}: ");
    for entry in recent_summaries.iter().rev() {
        let ts_short: String = if entry.ts.chars().count() >= 16 {
            entry.ts.chars().skip(11).take(5).collect()
        } else {
            entry.ts.clone()
        };
        let source = if !entry.summary.is_empty() {
            entry.summary.as_str()
        } else {
            entry.content.as_str()
        };
        let mut preview: String = source.chars().take(80).collect();
        if preview.starts_with(&prefix) {
            preview = preview[prefix.len()..].to_string();
        }
        lines.push(format!("  {ts_short} {preview}"));
    }
    lines.join("\n")
}

fn send_message(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let config_result = load_config(ctx.data_dir.join("config.json"));
    let config_opt = config_result.as_ref().ok();
    let raw_to = args.get("to").and_then(Value::as_str).unwrap_or("");
    let to = if !raw_to.is_empty() {
        resolve_anima_name(raw_to, config_opt)
    } else {
        raw_to.to_string()
    };
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let intent = args.get("intent").and_then(Value::as_str).unwrap_or("");
    if to == ctx.anima {
        return Ok(assets::t("handler.dm_self_addressed_error", &[]));
    }
    if intent == "delegation" {
        return Ok(assets::t("handler.delegation_intent_deprecated", &[]));
    }
    if intent != "report" && intent != "question" {
        return Ok(assets::t("handler.dm_intent_error", &[]));
    }
    if ctx.state.replied_to.contains(&to) {
        return Ok(assets::t("handler.dm_already_sent", &[("to", to.as_str())]));
    }

    let animas_dir = paths::animas_dir_in(&ctx.data_dir);
    let known = known_animas(&animas_dir);
    let config = match config_result {
        Ok(config) => config,
        Err(err) => {
            return Ok(error_result(
                "RecipientResolutionError",
                &format!("Failed to resolve recipient '{to}': {err}"),
                "Check config.json external_messaging settings",
            ));
        }
    };
    let resolved = match resolve_recipient(&to, &known, &config.external_messaging) {
        Ok(resolved) => resolved,
        Err(_) => {
            return Ok(if ctx.session_type == "chat" {
                assets::t("handler.send_msg_chat_hint", &[("to", to.as_str())])
            } else {
                assets::t("handler.send_msg_non_chat_hint", &[("to", to.as_str())])
            });
        }
    };

    if !resolved.is_internal {
        ctx.state.replied_to.insert(to.clone());
        persist_replied_to(ctx, &to, true);

        let clock = clock_for(ctx);
        let activity = ActivityLogger::with_clock_arc(ctx.anima_dir.clone(), clock.clone());
        activity.bind_context(&ctx.trigger, &ctx.session_type);
        let mut meta = Map::new();
        meta.insert("from_type".into(), Value::String("external".into()));
        meta.insert("channel".into(), Value::String(resolved.channel.clone()));
        if !intent.is_empty() {
            meta.insert("intent".into(), Value::String(intent.to_string()));
        }
        let summary_snippet: String = content.chars().take(80).collect();
        let _ = activity.log(
            "message_sent",
            crate::rt::activity::ActivityFields {
                content: content.to_string(),
                to_person: to.clone(),
                summary: format!("→ {to}: {summary_snippet}"),
                meta,
                ..Default::default()
            },
        );
        notify_message_sent(ctx, &ctx.anima, &to, content, "");
        let result = send_external(
            &ctx.data_dir,
            &ctx.env,
            &resolved,
            content,
            &ctx.anima,
            &ctx.anima,
        );
        let feedback = build_send_feedback(ctx, &to, &clock);
        if feedback.is_empty() {
            return Ok(result);
        }
        return Ok(format!("{result}\n{feedback}"));
    }

    let internal_to = resolved.name;
    if let Some(error) = company_boundary_error(ctx, &internal_to, &animas_dir) {
        return Ok(error);
    }

    let clock = clock_for(ctx);
    let shared_dir = paths::shared_dir_in(&ctx.data_dir);
    let messenger = match Messenger::with_clock_arc(&shared_dir, &ctx.anima, clock.clone()) {
        Ok(messenger) => messenger,
        Err(err) => return Ok(format!("Error: {err}")),
    };
    let triggers = current_run_triggers(ctx.env.get("ANIMAWORKS_RUN_TRIGGERS").map(String::as_str));
    let reply_to_arg = args.get("reply_to").and_then(Value::as_str).unwrap_or("");
    let thread_arg = args.get("thread_id").and_then(Value::as_str).unwrap_or("");
    let (reply_to, mut thread_id, trigger_id) = resolve_dm_reply(
        &internal_to,
        &triggers,
        reply_to_arg.to_string(),
        thread_arg.to_string(),
    );
    if thread_id.is_empty()
        && let Some(goal_id) = crate::rt::goals::goal_id_from_trigger(&ctx.trigger)
            .or_else(|| crate::rt::goals::goal_id_from_thread(&ctx.thread_id))
    {
        thread_id = crate::rt::goals::goal_thread_id(goal_id);
    }
    let mut meta = Map::new();
    if let Some(trigger_id) = trigger_id {
        meta.insert("trigger_id".into(), Value::String(trigger_id));
    }
    if intent == "report"
        && ctx.trigger.starts_with("task:")
        && let Some(task) = ctx.trigger.strip_prefix("task:")
    {
        meta.insert("report_task".into(), Value::String(task.to_string()));
    }
    let options = SendOptions {
        msg_type: "message".to_string(),
        thread_id,
        reply_to,
        intent: intent.to_string(),
        origin_chain: build_outgoing_origin_chain(&ctx.session_origin, &ctx.session_origin_chain),
        meta,
        source: "anima".to_string(),
        from_person: Some(ctx.anima.clone()),
        ..Default::default()
    };
    let message = match messenger.send_with(&internal_to, content, options) {
        Ok(message) => message,
        Err(err) => return Ok(format!("Error: {err}")),
    };
    if message.kind == "error" {
        return Ok(format!("Error: {}", message.content));
    }

    ctx.state.replied_to.insert(internal_to.clone());
    persist_replied_to(ctx, &internal_to, true);
    notify_message_sent(ctx, &ctx.anima, &internal_to, content, &message.id);

    let mut base = format!(
        "Message sent to {internal_to} (id: {}, thread: {})",
        message.id, message.thread_id
    );
    if intent == "question" {
        base.push_str(&format!("\nwaiting_for.ref=thread:{}", message.id));
    }
    let mut extras = Vec::new();
    let now = clock();
    let busy = build_recipient_busy_notice(ctx, &internal_to, &shared_dir, &now);
    if !busy.is_empty() {
        extras.push(busy);
    }
    let feedback = build_send_feedback(ctx, &internal_to, &clock);
    if !feedback.is_empty() {
        extras.push(feedback);
    }
    if extras.is_empty() {
        Ok(base)
    } else {
        let mut out = base;
        for extra in extras {
            out.push('\n');
            out.push_str(&extra);
        }
        Ok(out)
    }
}

fn expand_user_path(raw: &str) -> String {
    if (raw == "~" || raw.starts_with("~/"))
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}{}", &raw[1..]);
    }
    raw.to_string()
}

fn resolve_path_best_effort(path: &Path) -> std::path::PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = fs::canonicalize(parent)
    {
        return parent.join(name);
    }
    path.to_path_buf()
}

fn call_human(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    ctx.state
        .extra
        .insert("call_human_denied".into(), Value::Bool(false));
    let clock = clock_for(ctx);
    let now = clock();

    let config_result = load_config(ctx.data_dir.join("config.json"));
    let config_opt = config_result.as_ref().ok();
    let notifier = config_opt.and_then(|config| {
        let has_supervisor = config
            .animas
            .get(&ctx.anima)
            .is_some_and(|anima| anima.supervisor.is_some());
        if has_supervisor {
            return None;
        }
        let notifier = HumanNotifier::from_config(
            &ctx.data_dir,
            config,
            &ctx.env,
            now,
            config.human_notification.enabled,
        );
        (notifier.channel_count() > 0).then_some(notifier)
    });
    let Some(notifier) = notifier else {
        let context = urgent_phone_context(ctx, args);
        return Ok(error_result_with_context(
            "NotConfigured",
            "Human notification is not configured",
            context,
            "Enable human_notification in config.json",
        ));
    };
    if notifier.channel_count() == 0 {
        let context = urgent_phone_context(ctx, args);
        return Ok(error_result_with_context(
            "NotConfigured",
            "No notification channels configured",
            context,
            "Add channels to human_notification.channels in config.json",
        ));
    }

    let raw_subject = args.get("subject");
    let raw_body = args.get("body");
    let subject_value = if python_truthy(raw_subject) {
        py_str_value(raw_subject.expect("truthy"))
    } else {
        String::new()
    };
    let body_value = if python_truthy(raw_body) {
        py_str_value(raw_body.expect("truthy"))
    } else {
        String::new()
    };
    let priority = match args.get("priority") {
        None => "normal".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => String::new(),
        Some(value) => py_str_value(value),
    };
    let interactive = python_truthy(args.get("interactive"));
    let category = py_or_default(args, "category", "approval");
    let raw_opts = args.get("options");

    let allowed_list: Vec<String> = match args.get("allowed_users") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(py_str_value)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(value) => {
            let s = py_str_value(value);
            let s = s.trim();
            if s.is_empty() {
                Vec::new()
            } else {
                vec![s.to_string()]
            }
        }
    };

    if subject_value.is_empty() || body_value.is_empty() {
        return Ok(error_result(
            "InvalidArguments",
            "subject and body are required",
            "",
        ));
    }

    let sha_arg = args
        .get("sha")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let issued_key: Option<String> = if !notifier.has_external_channels() {
        None
    } else {
        let cli_session_id = ctx
            .env
            .get("ANIMAWORKS_TOOL_SESSION_ID")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        if !cli_session_id.is_empty() {
            let server = ServerConfig::from_ctx(&ctx.data_dir, &ctx.env);
            let payload = json!({
                "anima_name": ctx.anima,
                "session_id": cli_session_id,
                "sha": sha_arg,
            });
            let verified =
                match post_server_json(&server, "/api/internal/call-human/confirm", &payload, 10.0)
                {
                    Ok(response) if (200..300).contains(&response.status) => {
                        response_json(&response).and_then(|confirmation| {
                            let obj = confirmation.as_object()?;
                            let ok = obj.get("ok")?.as_bool()?;
                            let sha = obj.get("sha")?.as_str()?;
                            if !ok && sha.is_empty() {
                                None
                            } else {
                                Some((!sha.is_empty()).then(|| sha.to_string()))
                            }
                        })
                    }
                    _ => None,
                };
            let Some(key) = verified else {
                ctx.state
                    .extra
                    .insert("call_human_denied".into(), Value::Bool(true));
                return Ok(error_result(
                    "ConfirmationUnavailable",
                    &assets::t("handler.call_human_confirm_unavailable", &[]),
                    "",
                ));
            };
            key
        } else {
            local_call_human_key(ctx, &sha_arg)
        }
    };
    ctx.state.extra.insert(
        "call_human_denied".into(),
        Value::Bool(issued_key.is_some()),
    );
    if let Some(key) = issued_key {
        return Ok(error_result(
            "ConfirmationRequired",
            &assets::t(
                "handler.call_human_confirm_required",
                &[("sha", key.as_str())],
            ),
            "",
        ));
    }

    ctx.state.extra.remove("call_human_callback_id");
    let mut interaction_req: Option<InteractionRequest> = None;
    if interactive {
        let config = config_opt.expect("notifier requires config");
        let defaults = default_approver_ids(config);
        let mut merged: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for value in allowed_list.iter().chain(defaults.iter()) {
            if seen.insert(value.clone()) {
                merged.push(value.clone());
            }
        }
        let opts_list: Vec<String> = match raw_opts {
            Some(Value::Array(items)) => items
                .iter()
                .map(py_str_value)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            None => {
                let raw = "approve,reject,comment";
                raw.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            }
            Some(value) => py_str_value(value)
                .split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect(),
        };
        let opts_list = if opts_list.is_empty() {
            vec![
                "approve".to_string(),
                "reject".to_string(),
                "comment".to_string(),
            ]
        } else {
            opts_list
        };
        let aud = if merged.is_empty() {
            None
        } else {
            Some(json!({"slack": merged}))
        };
        let callback_id = raw_or_default_string(args, "callback_id", "");
        let input = InteractionCreateInput {
            anima_name: &ctx.anima,
            category: &category,
            options: &opts_list,
            allowed_users: aud.as_ref(),
            callback_id: &callback_id,
        };
        match create_interaction_resilient(&ctx.data_dir, &ctx.env, now, &input) {
            Ok(request) => {
                ctx.state.extra.insert(
                    "call_human_callback_id".into(),
                    Value::String(request.callback_id.clone()),
                );
                interaction_req = Some(request);
            }
            Err(InteractionCreateError::ValueError(message)) => {
                return Ok(error_result("InvalidArguments", &message, ""));
            }
            Err(InteractionCreateError::OSError(message)) => {
                return Ok(error_result_with_context(
                    "InteractionPersistError",
                    &format!("Failed to persist interactive request: {message}"),
                    None,
                    "Check that the AnimaWorks server is reachable from this process",
                ));
            }
        }
    }

    let mut results = notifier.notify(
        &subject_value,
        &body_value,
        &priority,
        &ctx.anima,
        interaction_req.as_ref(),
    );

    if priority == "urgent" {
        results.push(sync_phone_alert(ctx, &subject_value, &body_value));
    }

    if !notifier.delivers_to_web() {
        let pending = ctx
            .state
            .extra
            .entry("pending_notifications".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if !pending.is_array() {
            *pending = Value::Array(Vec::new());
        }
        if let Some(items) = pending.as_array_mut() {
            items.push(json!({
                "anima": ctx.anima,
                "subject": subject_value,
                "body": body_value,
                "priority": priority,
                "timestamp": format_iso(&now),
            }));
        }
    }

    let mut payload = Map::new();
    payload.insert("status".into(), Value::String("sent".into()));
    payload.insert(
        "results".into(),
        Value::Array(results.into_iter().map(Value::String).collect()),
    );
    if interactive && let Some(request) = interaction_req.as_ref() {
        payload.insert("interactive".into(), Value::Bool(true));
        payload.insert(
            "callback_id".into(),
            Value::String(request.callback_id.clone()),
        );
    }
    Ok(serialize_json_compact(&Value::Object(payload)))
}

fn board_runtime(ctx: &ToolCtx) -> BoardRuntime {
    let now = ctx.fixed_now.unwrap_or_else(now_local);
    BoardRuntime::new(ctx.data_dir.clone(), ctx.env.clone(), now)
}

fn board_reply_channels(ctx: &ToolCtx) -> BTreeSet<String> {
    let mut channels = BTreeSet::new();
    if let Some(raw) = ctx.env.get("ANIMAWORKS_BOARD_REPLY_CHANNELS")
        && !raw.is_empty()
    {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                channels.insert(trimmed.to_string());
            }
        }
    }
    channels
}

fn py_int_value(value: Option<&Value>, default: i64) -> i64 {
    match value {
        None | Some(Value::Null) => default,
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                0
            }
        }
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .or_else(|_| s.trim().parse::<f64>().map(|f| f as i64))
            .unwrap_or(default),
        _ => default,
    }
}

fn reply_metadata_for_channel(
    channel: &str,
    triggers: &[RunTrigger],
) -> (Option<String>, Option<Value>) {
    let filtered: Vec<&RunTrigger> = triggers.iter().filter(|t| !t.id.is_empty()).collect();
    if filtered.is_empty() {
        return (None, None);
    }
    let mut reply_to = None;
    for trigger in filtered.iter().rev() {
        if trigger.kind == "board_mention"
            && trigger.board_channel == channel
            && !trigger.board_post_id.is_empty()
        {
            reply_to = Some(trigger.board_post_id.clone());
            break;
        }
    }
    let last = filtered[filtered.len() - 1];
    let trigger_meta = if last.kind == "board_mention" {
        if last.board_post_id.is_empty() {
            None
        } else {
            Some(json!({"type": "board_mention", "id": last.board_post_id}))
        }
    } else if last.id.is_empty() {
        None
    } else {
        Some(json!({"type": "message", "id": last.id}))
    };
    (reply_to, trigger_meta)
}

pub(crate) fn cross_company_communication_error(ctx: &ToolCtx, peers: &[String]) -> Option<String> {
    let animas_dir = paths::animas_dir_in(&ctx.data_dir);
    let sorted: BTreeSet<&String> = peers.iter().collect();
    for peer in sorted {
        if let Some(error) = company_boundary_error(ctx, peer, &animas_dir) {
            return Some(error);
        }
    }
    None
}

fn channel_company_boundary_error(ctx: &ToolCtx, channel: &str) -> Option<String> {
    let shared_dir = paths::shared_dir_in(&ctx.data_dir);
    let animas_dir = paths::animas_dir_in(&ctx.data_dir);
    let principal = Principal::anima(&ctx.anima, &animas_dir);
    let decision = channels::board_access_at(
        &shared_dir,
        channel,
        &principal,
        BoardAction::Read,
        &ctx.data_dir,
    );
    if decision.allowed {
        return None;
    }
    if decision.reason == "company_unreadable" {
        return Some(assets::t("handler.company_boundary_unverifiable", &[]));
    }
    if !matches!(
        decision.reason.as_str(),
        "cross_company" | "company_mismatch" | "company_assigned_legacy"
    ) {
        return None;
    }
    let meta = channels::load_channel_meta(&shared_dir, channel);
    if decision.reason == "cross_company"
        && let Some(meta) = meta.as_ref()
        && !meta.members.is_empty()
        && let Some(error) = cross_company_communication_error(ctx, &meta.members)
    {
        return Some(error);
    }
    let company = meta
        .as_ref()
        .map(|m| m.company.as_str())
        .unwrap_or("")
        .to_string();
    if !company.is_empty() {
        let display_name = company_display_name(&company, &ctx.data_dir);
        return Some(assets::t(
            "handler.cross_company_message_blocked",
            &[("display_name", display_name.as_str())],
        ));
    }
    Some(assets::t(
        "handler.channel_company_unset",
        &[("channel", channel)],
    ))
}

fn post_channel(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let channel = args.get("channel").and_then(Value::as_str).unwrap_or("");
    let text = args.get("text").and_then(Value::as_str).unwrap_or("");
    if channel.is_empty() || text.is_empty() {
        return Ok(error_result(
            "InvalidArguments",
            "channel and text are required",
            "",
        ));
    }
    if let Err(err) = channels::validate_channel_name(channel) {
        return Ok(error_result("InvalidArguments", &err, ""));
    }
    let current_posted = ctx.state.posted_channels.clone();
    if current_posted.contains(channel) {
        let mut alt: Vec<&str> = ["general", "ops"]
            .into_iter()
            .filter(|c| *c != channel && !current_posted.contains(*c))
            .collect();
        alt.sort_unstable();
        let alt_hint = if alt.is_empty() {
            String::new()
        } else {
            let list = alt
                .iter()
                .map(|c| format!("#{c}"))
                .collect::<Vec<_>>()
                .join(", ");
            assets::t("handler.post_alt_hint", &[("channels", list.as_str())])
        };
        return Ok(assets::t(
            "handler.post_already_posted",
            &[("channel", channel), ("alt_hint", alt_hint.as_str())],
        ));
    }
    let shared_dir = paths::shared_dir_in(&ctx.data_dir);
    let animas_dir = paths::animas_dir_in(&ctx.data_dir);
    let principal = Principal::anima(&ctx.anima, &animas_dir);
    let runtime = board_runtime(ctx);
    let triggers = current_run_triggers(ctx.env.get("ANIMAWORKS_RUN_TRIGGERS").map(String::as_str));
    let (reply_to, trigger_meta) = reply_metadata_for_channel(channel, &triggers);
    let notify = !board_reply_channels(ctx).contains(channel);
    let post_ids: Vec<String> = ctx
        .env
        .get("ANIMAWORKS_BOARD_POST_IDS")
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let post_index = ctx
        .state
        .extra
        .get("board_post_id_index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let candidate_post_id = post_ids.get(post_index).cloned();
    let used_candidate = candidate_post_id.is_some();
    let options = PostOptions {
        request_id: None,
        origin: "internal".to_string(),
        notify,
        reply_to,
        trigger: trigger_meta,
        post_id: candidate_post_id,
    };
    let mut result = channels::post_to_board_in_shared_dir(
        &shared_dir,
        channel,
        text,
        &principal,
        &runtime,
        &options,
    );
    if result.error.as_deref() == Some("write_failed") {
        // A sandboxed tool process cannot write shared/channels. v1 routes
        // every Board post through the server-side writer
        // (`board_client.post_via_server`).
        result = post_channel_via_server(ctx, channel, text, !notify);
    }
    if used_candidate && result.error.as_deref() != Some("not_found") {
        ctx.state
            .extra
            .insert("board_post_id_index".into(), json!((post_index + 1) as u64));
    }
    if !result.committed && !result.duplicate {
        let error = result.error.unwrap_or_default();
        if error == "not_found" {
            return Ok(assets::t(
                "handler.channel_not_found",
                &[("channel", channel)],
            ));
        }
        if let Some(reason) = error.strip_prefix("denied:") {
            if reason == "company_unreadable" {
                return Ok(assets::t("handler.company_boundary_unverifiable", &[]));
            }
            if matches!(
                reason,
                "cross_company" | "company_mismatch" | "company_assigned_legacy"
            ) && let Some(company_error) = channel_company_boundary_error(ctx, channel)
            {
                return Ok(company_error);
            }
            return Ok(assets::t(
                "handler.channel_acl_denied",
                &[("channel", channel)],
            ));
        }
        if error == "invalid_name" {
            let detail = format!(
                "Invalid channel name: {}",
                py_repr_value(&Value::String(channel.to_string()))
            );
            return Ok(error_result("InvalidArguments", &detail, ""));
        }
        let detail = if error.is_empty() {
            "Board post failed".to_string()
        } else {
            error
        };
        return Ok(assets::t(
            "handler.channel_post_failed",
            &[("detail", detail.as_str())],
        ));
    }
    ctx.state.posted_channels.insert(channel.to_string());
    let mut posted_text = if result.duplicate {
        assets::t("handler.channel_post_duplicate", &[("channel", channel)])
    } else {
        assets::t("handler.channel_post_success", &[("channel", channel)])
    };
    if !result.notified.is_empty() {
        let names = result.notified.join(", ");
        posted_text.push('\n');
        posted_text.push_str(&assets::t(
            "handler.channel_post_notified",
            &[("names", names.as_str())],
        ));
    }
    if !result.not_notified.is_empty() {
        let details = result
            .not_notified
            .iter()
            .map(|(name, reason)| format!("{name} ({reason})"))
            .collect::<Vec<_>>()
            .join(", ");
        posted_text.push('\n');
        posted_text.push_str(&assets::t(
            "handler.channel_post_not_notified",
            &[("details", details.as_str())],
        ));
    }
    Ok(posted_text)
}

/// `POST /api/internal/post-channel` (v1 `board_client.post_via_server`),
/// with HTTP errors mapped back to the local post's error codes.
fn post_channel_via_server(
    ctx: &ToolCtx,
    channel: &str,
    text: &str,
    suppress_mentions: bool,
) -> channels::PostResult {
    let triggers = ctx
        .env
        .get("ANIMAWORKS_RUN_TRIGGERS")
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| json!([]));
    let payload = json!({
        "from_anima": ctx.anima,
        "channel": channel,
        "text": text,
        "source": "anima",
        "from_name": null,
        "request_id": null,
        "suppress_mentions": suppress_mentions,
        "triggers": triggers,
    });
    let failed = |error: String| channels::PostResult {
        error: Some(error),
        ..Default::default()
    };
    let (status, body) = match crate::rt::mcp::tasks_host::post_internal_json(
        &ctx.data_dir,
        "post-channel",
        &payload,
    ) {
        Ok(response) => response,
        Err(err) => return failed(format!("{err:#}")),
    };
    let body: Value = serde_json::from_str(&body).unwrap_or(Value::String(body));
    if !(200..300).contains(&status) {
        let detail = body
            .get("detail")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {status}"));
        return failed(match status {
            404 => "not_found".to_string(),
            400 if detail == "Invalid channel name" => "invalid_name".to_string(),
            _ => detail,
        });
    }
    let Some(post) = body.get("post").and_then(Value::as_object) else {
        return failed("Invalid Board post response".to_string());
    };
    let strings = |key: &str| -> Vec<String> {
        post.get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let pairs = |key: &str| {
        post.get(key)
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                    .collect()
            })
            .unwrap_or_default()
    };
    channels::PostResult {
        committed: post
            .get("committed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        duplicate: post
            .get("duplicate")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        id: post.get("id").and_then(Value::as_str).map(str::to_string),
        error: post
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string),
        notified: strings("notified"),
        not_notified: pairs("not_notified"),
        hooks: pairs("hooks"),
    }
}

fn read_channel(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let raw_channel = args.get("channel").and_then(Value::as_str).unwrap_or("");
    if raw_channel.is_empty() {
        return Ok(error_result("InvalidArguments", "channel is required", ""));
    }
    let lower = raw_channel.trim().to_lowercase();
    if lower == "inbox" || lower.starts_with("inbox/") || lower.starts_with("inbox\\") {
        return Ok(error_result(
            "InvalidArguments",
            &assets::t("handler.channel_inbox_cli", &[("channel", raw_channel)]),
            "",
        ));
    }
    if let Err(err) = channels::validate_channel_name(raw_channel) {
        return Ok(error_result("InvalidArguments", &err, ""));
    }
    let channel = raw_channel;
    let shared_dir = paths::shared_dir_in(&ctx.data_dir);
    let animas_dir = paths::animas_dir_in(&ctx.data_dir);
    let principal = Principal::anima(&ctx.anima, &animas_dir);
    let decision = channels::board_access_at(
        &shared_dir,
        channel,
        &principal,
        BoardAction::Read,
        &ctx.data_dir,
    );
    if !decision.allowed {
        if decision.reason == "company_unreadable" {
            return Ok(assets::t("handler.company_boundary_unverifiable", &[]));
        }
        if matches!(
            decision.reason.as_str(),
            "cross_company" | "company_mismatch" | "company_assigned_legacy"
        ) && let Some(company_error) = channel_company_boundary_error(ctx, channel)
        {
            return Ok(company_error);
        }
        return Ok(assets::t(
            "handler.channel_acl_denied",
            &[("channel", channel)],
        ));
    }
    let files_dir = shared_dir.join("channels");
    let jsonl_path = files_dir.join(format!("{channel}.jsonl"));
    let meta_path = files_dir.join(format!("{channel}.meta.json"));
    if !jsonl_path.is_file() && !meta_path.is_file() {
        return Ok(assets::t(
            "handler.channel_not_found",
            &[("channel", channel)],
        ));
    }
    let limit = {
        let parsed = py_int_value(args.get("limit"), 20);
        if parsed < 1 { 20 } else { parsed as usize }
    };
    let human_only = python_truthy(args.get("human_only"));
    let latest = python_truthy(args.get("latest"));
    let reader = format!("anima:{}", ctx.anima);
    let runtime = board_runtime(ctx);
    if latest || human_only {
        let messages = channels::read_channel(
            &shared_dir,
            channel,
            limit,
            human_only,
            "anima",
            &ctx.anima,
            &animas_dir,
        )
        .unwrap_or_default();
        if messages.is_empty() {
            return Ok(assets::t("handler.channel_empty", &[("channel", channel)]));
        }
        for message in &messages {
            if let Some(id) = message.get("id").and_then(Value::as_str)
                && !id.is_empty()
            {
                channels::add_picked(&shared_dir, channel, &reader, id);
            }
        }
        return Ok(serialize_json(&Value::Array(messages), Some(2), false));
    }
    let entries = channels::read_board_entries(&shared_dir, channel);
    if entries.is_empty() {
        return Ok(assets::t("handler.channel_empty", &[("channel", channel)]));
    }
    let (unread, _to_me) =
        channels::unread_summary(&shared_dir, channel, &reader, Some(&ctx.anima));
    let reads = channels::load_reads(&shared_dir, channel);
    let record = reads
        .get("readers")
        .and_then(Value::as_object)
        .and_then(|r| r.get(&reader))
        .cloned();
    let mut summary_key = "handler.channel_read_first";
    let messages: Vec<Value> = if record.as_ref().is_some_and(Value::is_object) {
        summary_key = "handler.channel_read_continuation";
        let upto_ts = record
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("upto_ts"))
            .map(|v| {
                if python_truthy(Some(v)) {
                    py_str_value(v)
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();
        channels::entries_after_ts(&entries, &upto_ts)
            .into_iter()
            .take(limit)
            .collect()
    } else {
        let start = entries.len().saturating_sub(limit);
        entries[start..].to_vec()
    };
    let picked: HashSet<String> = reads
        .get("picked")
        .and_then(Value::as_object)
        .and_then(|p| p.get(&reader))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let unread_returned = messages
        .iter()
        .filter(|m| {
            let is_self = m.get("from").and_then(Value::as_str) == Some(ctx.anima.as_str());
            let is_picked = m
                .get("id")
                .and_then(Value::as_str)
                .map(|id| picked.contains(id))
                .unwrap_or(false);
            !is_self && !is_picked
        })
        .count() as i64;
    if let Some(last) = messages.last() {
        let post_ts = last
            .get("ts")
            .map(|v| {
                if python_truthy(Some(v)) {
                    py_str_value(v)
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();
        let post_id = last.get("id").and_then(Value::as_str);
        channels::advance_upto(
            &shared_dir,
            channel,
            &reader,
            post_id,
            &post_ts,
            runtime.now,
        );
    }
    if messages.is_empty() && unread == 0 {
        return Ok(format!(
            "{}\n[]",
            assets::t("handler.channel_read_none", &[("channel", channel)])
        ));
    }
    let headline = if summary_key == "handler.channel_read_continuation" {
        let remaining = std::cmp::max(0, unread - unread_returned);
        assets::t(
            summary_key,
            &[
                ("channel", channel),
                ("unread", unread.to_string().as_str()),
                ("shown", messages.len().to_string().as_str()),
                ("remaining", remaining.to_string().as_str()),
            ],
        )
    } else {
        assets::t(
            summary_key,
            &[
                ("channel", channel),
                ("unread", unread.to_string().as_str()),
                ("shown", messages.len().to_string().as_str()),
            ],
        )
    };
    Ok(format!(
        "{headline}\n{}",
        serialize_json(&Value::Array(messages), Some(2), false)
    ))
}

fn read_dm_history(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let peer = args.get("peer").and_then(Value::as_str).unwrap_or("");
    if peer.is_empty() {
        return Ok(error_result("InvalidArguments", "peer is required", ""));
    }
    if let Some(company_error) = cross_company_communication_error(ctx, &[peer.to_string()]) {
        return Ok(company_error);
    }
    let limit = py_int_value(args.get("limit"), 20);
    let direction = args
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("both");
    let hours = match args.get("hours") {
        None | Some(Value::Null) => None,
        Some(_) => Some(py_int_value(args.get("hours"), 0)),
    };
    let keyword = args.get("keyword").and_then(Value::as_str);
    let shared_dir = paths::shared_dir_in(&ctx.data_dir);
    let runtime = board_runtime(ctx);
    let query = channels::DmHistoryQuery {
        limit,
        direction,
        hours,
        keyword,
    };
    match channels::read_dm_history(&shared_dir, &ctx.anima, peer, &query, runtime.now) {
        Ok(messages) if messages.is_empty() => Ok(format!("No DM history with {peer}")),
        Ok(messages) => Ok(serialize_json(&Value::Array(messages), Some(2), false)),
        Err(err) => Ok(format!("Error: {err}")),
    }
}

fn attach_file(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let raw_path = match args.get("path").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => value,
        _ => {
            return Ok(error_result(
                "InvalidArguments",
                &assets::t("tooling.attach_file.path_required", &[]),
                "",
            ));
        }
    };
    let expanded = expand_user_path(raw_path);
    let mut source = std::path::PathBuf::from(expanded);
    if !source.is_absolute() {
        source = ctx.anima_dir.join(source);
    }
    source = resolve_path_best_effort(&source);

    let anima_name = ctx
        .anima_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(ctx.anima.as_str())
        .to_string();
    let profile = Profile {
        dir: ctx.anima_dir.clone(),
        name: anima_name,
        model: String::new(),
        execution_mode: String::new(),
        supervisor: None,
        role: None,
        enabled: true,
        heartbeat_interval_minutes: None,
        background_model: None,
        credential: None,
        background_credential: None,
    };
    if let Err(err) = crate::policy::file(&profile, &source, false) {
        return Ok(file_policy_error(&source, &err.to_string()));
    }
    if !source.is_file() {
        let path_text = source.to_string_lossy().to_string();
        return Ok(error_result(
            "FileNotFound",
            &assets::t(
                "tooling.attach_file.not_found",
                &[("path", path_text.as_str())],
            ),
            &assets::t("tooling.attach_file.not_found_suggestion", &[]),
        ));
    }
    let trigger = ctx.trigger.trim();
    if !trigger.starts_with("message:") && !trigger.starts_with("goal:") {
        return Ok(error_result(
            "ToolBlocked",
            &assets::t("tooling.attach_file.chat_only", &[]),
            &assets::t("tooling.attach_file.chat_only_suggestion", &[]),
        ));
    }
    let display_name = match args.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => {
            return Ok(error_result(
                "InvalidArguments",
                &assets::t("tooling.attach_file.invalid_name", &[]),
                "",
            ));
        }
    };
    let display_name = display_name.filter(|name| !name.is_empty());
    let clock = clock_for(ctx);
    let now = clock();
    let staged = match stage_outbound_file(
        &ctx.anima_dir,
        &source,
        display_name,
        &ctx.request_id,
        &ctx.thread_id,
        &now,
    ) {
        Ok(staged) => staged,
        Err(StageError::Invalid(message)) => {
            return Ok(error_result("InvalidArguments", &message, ""));
        }
        Err(StageError::Io(error)) => {
            return Ok(error_result(
                "FileIOError",
                &assets::t(
                    "tooling.attach_file.stage_failed",
                    &[("error", error.as_str())],
                ),
                "",
            ));
        }
    };
    let mut result = Map::new();
    result.insert("status".into(), Value::String("ok".into()));
    result.insert("attached".into(), staged.to_value());
    result.insert(
        "message".into(),
        Value::String(assets::t(
            "tooling.attach_file.attached",
            &[("name", staged.name.as_str())],
        )),
    );
    Ok(serialize_json_compact(&Value::Object(result)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_to_a_goal_keeps_the_goal_whatever_thread_was_written() {
        let asked = |id: &str, thread: &str| RunTrigger {
            id: id.into(),
            from: "alice".into(),
            kind: "message".into(),
            thread_id: thread.into(),
            board_channel: String::new(),
            board_post_id: String::new(),
        };
        let runs = [asked("m1", "goal-g0123456789"), asked("m2", "default")];
        let thread = |to: &str, reply_to: &str, given: &str| {
            resolve_dm_reply(to, &runs, reply_to.into(), given.into()).1
        };
        assert_eq!(thread("alice", "m1", "inbox"), "goal-g0123456789");
        assert_eq!(thread("alice", "m1", ""), "goal-g0123456789");
        assert_eq!(thread("alice", "m2", "inbox"), "inbox");
        assert_eq!(thread("bob", "m1", "inbox"), "inbox");
    }
    use std::collections::BTreeMap;

    fn ctx_for(anima: &str, session: &str) -> ToolCtx {
        let env = BTreeMap::from([
            (
                "ANIMAWORKS_ANIMA_DIR".to_string(),
                format!("/tmp/animas/{anima}"),
            ),
            ("ANIMAWORKS_DATA_DIR".to_string(), "/tmp/data".to_string()),
        ]);
        let mut ctx = ToolCtx::from_map(env).unwrap();
        ctx.tool_session_id = session.to_string();
        ctx
    }

    #[test]
    fn local_call_human_key_issues_reuses_and_accepts_normalized_sha() {
        let mut ctx = ctx_for("alice", "sess-1");
        let issued = local_call_human_key(&mut ctx, &json!("")).unwrap();
        assert_eq!(issued.len(), 8);
        assert!(
            issued
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(
            local_call_human_key(&mut ctx, &json!("not-the-key")),
            Some(issued.clone())
        );
        assert_eq!(
            local_call_human_key(&mut ctx, &json!(issued.to_uppercase())),
            None
        );
        assert_eq!(
            local_call_human_key(&mut ctx, &json!(format!("  {issued}  "))),
            None
        );
        let keys = ctx
            .state
            .extra
            .get("call_human_keys")
            .and_then(Value::as_object)
            .unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(
            keys.get("alice\u{1f}sess-1").and_then(Value::as_str),
            Some(issued.as_str())
        );
    }

    #[test]
    fn local_call_human_keys_cap_at_256_sessions_and_pop_oldest() {
        let mut ctx = ctx_for("alice", "new-session");
        let mut map = Map::new();
        for i in 0..256 {
            map.insert(
                format!("alice\u{1f}old-{i}"),
                Value::String(format!("{i:08x}")),
            );
        }
        ctx.state
            .extra
            .insert("call_human_keys".into(), Value::Object(map));
        let issued = local_call_human_key(&mut ctx, &json!("")).unwrap();
        let keys = ctx
            .state
            .extra
            .get("call_human_keys")
            .and_then(Value::as_object)
            .unwrap();
        assert_eq!(keys.len(), 256);
        assert!(!keys.contains_key("alice\u{1f}old-0"));
        assert!(keys.contains_key("alice\u{1f}old-1"));
        assert_eq!(
            keys.get("alice\u{1f}new-session").and_then(Value::as_str),
            Some(issued.as_str())
        );
    }

    #[test]
    fn local_call_human_keys_matching_existing_session_does_not_evict() {
        let mut ctx = ctx_for("alice", "existing");
        let mut map = Map::new();
        for i in 0..255 {
            map.insert(
                format!("alice\u{1f}old-{i}"),
                Value::String(format!("{i:08x}")),
            );
        }
        map.insert(
            "alice\u{1f}existing".to_string(),
            Value::String("abcd1234".to_string()),
        );
        ctx.state
            .extra
            .insert("call_human_keys".into(), Value::Object(map));
        assert_eq!(local_call_human_key(&mut ctx, &json!("ABCD1234")), None);
        let keys = ctx
            .state
            .extra
            .get("call_human_keys")
            .and_then(Value::as_object)
            .unwrap();
        assert_eq!(keys.len(), 256);
        assert!(keys.contains_key("alice\u{1f}old-0"));
        assert_eq!(
            keys.get("alice\u{1f}existing").and_then(Value::as_str),
            Some("abcd1234")
        );
    }

    /// The server can drop a request whose client hung up before the answer, and with it the
    /// recipient's inbox wake. The notification waits for the answer, as
    /// v1 `notify_server_message_sent` does.
    #[test]
    fn message_sent_notification_waits_for_the_server_answer() {
        use std::net::TcpListener;
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("server.pid"), "4242").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            let complete = |request: &[u8]| {
                let text = String::from_utf8_lossy(request);
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    return false;
                };
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("Content-Length: "))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                body.len() >= length
            };
            loop {
                let n = stream.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
                if n == 0 || complete(&request) {
                    break;
                }
            }
            // A client that already hung up reads as end of stream here.
            stream
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let hung_up = matches!(stream.read(&mut buf), Ok(0));
            let body = "{\"status\":\"ok\"}";
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            (String::from_utf8_lossy(&request).into_owned(), hung_up)
        });
        let env = BTreeMap::from([
            (
                "ANIMAWORKS_ANIMA_DIR".to_string(),
                "/tmp/animas/rin".to_string(),
            ),
            (
                "ANIMAWORKS_DATA_DIR".to_string(),
                tmp.path().display().to_string(),
            ),
            (
                "ANIMAWORKS_SERVER_URL".to_string(),
                format!("http://127.0.0.1:{port}"),
            ),
            ("ANIMAWORKS_INTERNAL_AUTH".to_string(), "tok".to_string()),
        ]);
        let ctx = ToolCtx::from_map(env).unwrap();

        notify_message_sent(&ctx, "rin", "sakura", "hello", "m1");

        let (request, hung_up) = server.join().unwrap();
        assert!(request.starts_with("POST /api/internal/message-sent HTTP/1.1\r\n"));
        assert!(request.contains("sakura"), "{request}");
        assert!(
            !hung_up,
            "the notification closed before the server answered"
        );
    }
}
