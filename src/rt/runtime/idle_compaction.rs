//! Chat compaction: automatic once a thread has been idle for 55 minutes, on demand
//! (`/compact`), and before a message when a Claude session has grown large.
//!
//! What a thread carries into its next message depends on the engine, so compaction does too:
//! - Mode S resumes its Claude session, so `/compact` runs inside that session.
//! - Every other mode starts a new engine session per message and gets the conversation
//!   history in the prompt, so the older turns of that history are summarized.
//!
//! A failed compaction leaves the session and the history as they were.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::config::ModelConfig;
use crate::rt::engine::{McpLaunch, Mode, RunRequest, claude, claude_session};
use crate::rt::memory::conversation::memory::ConversationMemory;
use crate::rt::memory::conversation::models::MAX_DISPLAY_TURNS;
use crate::rt::runtime::chat::{AnimaChat, ChatContext, chat_clock};
use crate::rt::runtime::cycle::{CycleDeps, compose_system_prompt_for, load_cycle_config};
use crate::rt::runtime::supervisor::anima::AnimaRuntime;
use crate::rt::state::{atomic_write_json, format_iso, parse_iso_aware};

/// Claude's prompt cache lives for one hour; compacting just before that reads the
/// conversation from the cache instead of paying for all of it again.
const IDLE_MINUTES: i64 = 55;
/// A thread left alone for longer (server was down) is not worth compacting any more.
const MAX_IDLE_HOURS: i64 = 24;
/// Claude sessions smaller than this are left alone.
const MIN_SESSION_TOKENS: i64 = 50_000;
/// A Claude session this large is compacted before its next message, however large the model's
/// window is, because every message reads the whole session again.
const MAX_SESSION_TOKENS: i64 = 200_000;
/// Turns kept verbatim by a manual `/compact` outside Mode S.
const MANUAL_KEEP_TURNS: usize = 4;
const POLL_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) const IDLE: &str = "idle_compaction";
pub(crate) const MANUAL: &str = "manual_compaction";
pub(crate) const CONTEXT_LIMIT: &str = "context_limit_compaction";

/// When a thread last answered and with what. Kept on disk so a restart does not lose it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ThreadMark {
    pub last_response_at: String,
    pub mode: String,
    pub model: String,
    pub credential: Option<String>,
    pub trigger: String,
    /// The idle period (`last_response_at`) that was already handled.
    pub handled: String,
}

fn marks_dir(anima_dir: &Path) -> PathBuf {
    anima_dir.join("state").join("chat_idle")
}

fn mark_path(anima_dir: &Path, thread_id: &str) -> PathBuf {
    marks_dir(anima_dir).join(format!("{thread_id}.json"))
}

pub(crate) fn load_mark(anima_dir: &Path, thread_id: &str) -> Option<ThreadMark> {
    let raw = fs::read_to_string(mark_path(anima_dir, thread_id)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub(crate) fn save_mark(anima_dir: &Path, thread_id: &str, mark: &ThreadMark) {
    let saved = serde_json::to_value(mark)
        .map_err(anyhow::Error::from)
        .and_then(|value| atomic_write_json(&mark_path(anima_dir, thread_id), &value));
    if let Err(err) = saved {
        eprintln!("idle compaction: failed to save the mark of thread {thread_id}: {err:#}");
    }
}

fn is_due(mark: &ThreadMark, now: DateTime<FixedOffset>) -> bool {
    if mark.handled == mark.last_response_at {
        return false;
    }
    let Some(last) = parse_iso_aware(&mark.last_response_at) else {
        return false;
    };
    let idle = now.signed_duration_since(last);
    idle >= chrono::Duration::minutes(IDLE_MINUTES)
        && idle < chrono::Duration::hours(MAX_IDLE_HOURS)
}

pub(crate) fn due_threads(anima_dir: &Path, now: DateTime<FixedOffset>) -> Vec<String> {
    let Ok(entries) = fs::read_dir(marks_dir(anima_dir)) else {
        return Vec::new();
    };
    let mut due: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()?
                .strip_suffix(".json")
                .map(str::to_string)
        })
        .filter(|thread| load_mark(anima_dir, thread).is_some_and(|mark| is_due(&mark, now)))
        .collect();
    due.sort();
    due
}

/// What to compact with: the mode, model and trigger of the thread's last answer.
#[derive(Clone)]
pub(crate) struct Target {
    pub mode: String,
    pub model: ModelConfig,
    pub trigger: String,
}

/// The thread's last answer decides; a thread without a mark uses the anima's own settings.
pub(crate) fn resolve_target(ctx: &ChatContext, thread_id: &str) -> Result<Target> {
    let anima_dir = &ctx.spec.anima_dir;
    let data_dir = &ctx.spec.data_dir;
    let mut model = crate::rt::config::load_model_config_in(data_dir, anima_dir)?;
    if let Some(mark) = load_mark(anima_dir, thread_id).filter(|mark| !mark.mode.is_empty()) {
        if model.model != mark.model {
            model.model = mark.model;
            model.credential = mark.credential;
            model.execution_mode = Some(mark.mode.to_uppercase());
        }
        return Ok(Target {
            mode: mark.mode,
            model,
            trigger: mark.trigger,
        });
    }
    let config = load_cycle_config(data_dir)?;
    let mode = crate::rt::config::resolve_execution_mode_in(
        &config,
        &model.model,
        model.execution_mode.as_deref(),
        data_dir,
    )
    .to_lowercase();
    Ok(Target {
        mode,
        model,
        trigger: "message:human".to_string(),
    })
}

/// Compact one thread. The caller holds the thread lock. `Ok(None)`: nothing to compact.
pub(crate) async fn compact_thread(
    ctx: &ChatContext,
    thread_id: &str,
    target: &Target,
    reason: &str,
    deps: &CycleDeps,
    interrupt: Option<Arc<AtomicBool>>,
) -> Result<Option<Map<String, Value>>> {
    let detail = if target.mode == "s" {
        compact_claude_session(ctx, thread_id, target, reason, deps, interrupt).await?
    } else {
        summarize_history(ctx, thread_id, target, reason).await?
    };
    let Some(detail) = detail else {
        return Ok(None);
    };
    let mut meta = Map::new();
    meta.insert("mode".into(), json!(target.mode));
    meta.insert("thread_id".into(), json!(thread_id));
    meta.insert("session_type".into(), json!("chat"));
    if let Value::Object(detail) = detail {
        meta.extend(detail);
    }
    let _ = ActivityLogger::with_clock_arc(&ctx.spec.anima_dir, chat_clock(ctx)).log(
        reason,
        ActivityFields {
            summary: format!(
                "Session compaction completed (mode={}, thread={thread_id})",
                target.mode
            ),
            meta: meta.clone(),
            ..Default::default()
        },
    );
    Ok(Some(meta))
}

async fn compact_claude_session(
    ctx: &ChatContext,
    thread_id: &str,
    target: &Target,
    reason: &str,
    deps: &CycleDeps,
    interrupt: Option<Arc<AtomicBool>>,
) -> Result<Option<Value>> {
    let spec = &ctx.spec;
    let Some(state) = claude_session::load_state(&spec.anima_dir, "chat", thread_id)
        .filter(|state| !state.session_id.is_empty())
    else {
        return Ok(None);
    };
    if reason == IDLE && state.last_tokens < MIN_SESSION_TOKENS {
        return Ok(None);
    }
    let config = load_cycle_config(&spec.data_dir)?;
    let overrides = config
        .model_context_windows
        .iter()
        .map(|(model, window)| (model.clone(), *window))
        .collect();
    let window = crate::rt::prompt::context::resolve_context_window_in(
        &spec.data_dir,
        &target.model.model,
        Some(&overrides),
    );
    let mut cycle = spec.clone();
    cycle.prompt = String::new();
    cycle.trigger = target.trigger.clone();
    cycle.thread_id = thread_id.to_string();
    // The chat's own system prompt and tools keep the request on the session's cached prefix.
    let system_prompt = compose_system_prompt_for(&cycle, deps, "s", "", window, "")?;
    let request = RunRequest {
        anima: spec
            .anima_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        anima_dir: spec.anima_dir.clone(),
        data_dir: spec.data_dir.clone(),
        mode: Mode::S,
        model: target.model.model.clone(),
        credential: target.model.credential.clone(),
        thinking_effort: target.model.effort_for_model(&spec.data_dir),
        effort_override: target.model.effort_override,
        system_prompt,
        user_prompt: "/compact".to_string(),
        cwd: spec.anima_dir.clone(),
        trigger: target.trigger.clone(),
        session_type: "chat".to_string(),
        thread_id: thread_id.to_string(),
        resume: true,
        streaming: false,
        worker_slot: None,
        idle_timeout: spec.idle_timeout,
        prior_messages: Vec::new(),
        images: Vec::new(),
        deadline: None,
        interrupt,
        mcp: match &deps.mcp_launch {
            Some(launch) => launch.clone(),
            None => McpLaunch {
                command: std::env::current_exe()?,
                args: vec!["mcp-aw".to_string()],
                env: Vec::new(),
            },
        },
        env: spec.extra_env.clone(),
    };
    let report = claude::compact(&request, &state.session_id).await?;
    claude_session::record_compaction(
        &spec.anima_dir,
        "chat",
        thread_id,
        &report.session_id,
        report.post_tokens,
        window,
    )?;
    Ok(Some(json!({
        "pre_tokens": report.pre_tokens,
        "post_tokens": report.post_tokens,
    })))
}

async fn summarize_history(
    ctx: &ChatContext,
    thread_id: &str,
    target: &Target,
    reason: &str,
) -> Result<Option<Value>> {
    let spec = &ctx.spec;
    let helper = crate::web_conversation_ops::production_helper(
        spec.data_dir.clone(),
        spec.extra_env.clone(),
        spec.anima_dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string),
    );
    let memory = ConversationMemory::new(&spec.anima_dir, target.model.clone(), thread_id, helper)
        .with_clock(chat_clock(ctx))
        .with_data_dir(&spec.data_dir);
    // Idle: fold the turns the prompt no longer shows. Manual: the user asked for a short context.
    let keep = if reason == MANUAL {
        MANUAL_KEEP_TURNS
    } else {
        MAX_DISPLAY_TURNS
    };
    if memory.load().turns.len() <= keep {
        return Ok(None);
    }
    let result = memory.summarize_older_turns(keep).await?;
    Ok(Some(serde_json::to_value(result)?))
}

/// Compact one due thread. A thread that is answering is left for the next round.
pub(crate) async fn compact_idle_thread(
    chat: &AnimaChat,
    ctx: &ChatContext,
    thread_id: &str,
    deps: &CycleDeps,
) {
    let lock = chat.thread_lock(thread_id).await;
    let Ok(_guard) = lock.try_lock() else {
        return;
    };
    let anima_dir = &ctx.spec.anima_dir;
    // Read again under the lock: an answer may have finished in between.
    let Some(mut mark) = load_mark(anima_dir, thread_id).filter(|mark| is_due(mark, ctx.now()))
    else {
        return;
    };
    let result = match resolve_target(ctx, thread_id) {
        Ok(target) => compact_thread(ctx, thread_id, &target, IDLE, deps, None).await,
        Err(err) => Err(err),
    };
    if let Err(err) = result {
        eprintln!(
            "idle compaction failed for {}/{thread_id}, the conversation is unchanged: {err:#}",
            anima_dir.display()
        );
    }
    // One attempt per idle period, so a failing engine is not called every 30 seconds.
    mark.handled = mark.last_response_at.clone();
    save_mark(anima_dir, thread_id, &mark);
}

pub async fn run_idle_compaction_loop(rt: Arc<AnimaRuntime>) {
    let deps = CycleDeps::production();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
            _ = rt.shutdown_started() => return,
        }
        let ctx = ChatContext::from_lane_ctx(&rt.ctx);
        for thread_id in due_threads(&rt.ctx.anima_dir, ctx.now()) {
            // Shutdown drops the run, which kills the CLI and leaves the session as it was.
            tokio::select! {
                _ = compact_idle_thread(&rt.chat, &ctx, &thread_id, &deps) => {}
                _ = rt.shutdown_started() => return,
            }
        }
    }
}

/// Records the end of an answer when dropped, on every exit path and under the thread lock.
pub(crate) struct ResponseMark {
    pub anima_dir: PathBuf,
    pub thread_id: String,
    pub clock: crate::rt::activity::Clock,
    pub mark: ThreadMark,
}

impl Drop for ResponseMark {
    fn drop(&mut self) {
        self.mark.last_response_at = format_iso(&(self.clock)());
        save_mark(&self.anima_dir, &self.thread_id, &self.mark);
    }
}

/// The Claude session has reached `MAX_SESSION_TOKENS`, or is so full that the cycle would
/// discard it; compact it before the message.
pub(crate) fn near_context_limit(anima_dir: &Path, thread_id: &str, model: &ModelConfig) -> bool {
    claude_session::load_state(anima_dir, "chat", thread_id).is_some_and(|state| {
        !state.session_id.is_empty()
            && (state.last_tokens >= MAX_SESSION_TOKENS
                || state.last_ratio >= model.context_absolute_ceiling)
    })
}

#[cfg(test)]
#[path = "idle_compaction_tests.rs"]
mod tests;
