//! Inbox lane: processes messages in `DATA/shared/inbox/<anima>/` like v1
//! `core/anima/inbox.py` (`InboxMixin`), with overflow, retry counters,
//! delegation DMs, journal/activity and archiving.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};

use crate::rt::activity::ActivityFields;
use crate::rt::goals::{GoalStatus, GoalStore, goal_id_from_thread};
use crate::rt::assets::t;
use crate::rt::messenger::{InboxItem, Messenger};
use crate::rt::model::Message;
use crate::rt::prompt_inputs::config::Config as PromptConfig;
use crate::rt::runtime::cycle::CycleResult;
use crate::rt::runtime::fallback::run_with_model_fallback;
use crate::rt::runtime::journal::StreamingJournal;
use crate::rt::state::{JsonWriteOptions, atomic_write_json_opts, format_iso};
use crate::rt::triggers::inbox::{
    Env as InboxEnv, check_task_state, extract_task_id, inbox_prompt_with_counts_and_hint,
    is_self_task_completion_notice, source_to_origin, truncate_with_thread_ctx,
};
use crate::rt::triggers::trust::ORIGIN_ANIMA;

use super::LaneCtx;

const INBOX_THREAD_ID: &str = "inbox";
const MAX_INBOX_RETRIES: usize = 3;
const NON_CRITICAL_LIMIT: usize = 10;
const OVERFLOW_MAX_AGE_DAYS: u64 = 7;
const OVERFLOW_MAX_FILES: usize = 500;

#[derive(Debug, Default)]
pub(crate) struct InboxResult {
    pub inbox_items: Vec<InboxItem>,
    pub messages: Vec<Message>,
    pub senders: BTreeSet<String>,
    pub unread_count: usize,
    pub prompt_parts: Vec<String>,
    /// Retry counters indexed by message id (lane calls `inbox_prompt_with_counts`).
    pub retry_counts: HashMap<String, usize>,
}

pub struct InboxLane {
    ctx: LaneCtx,
    lock: Arc<tokio::sync::Mutex<()>>,
    goal_wake: Option<Arc<tokio::sync::Notify>>,
}

impl InboxLane {
    pub fn new(ctx: LaneCtx, lock: Arc<tokio::sync::Mutex<()>>) -> Self {
        Self {
            ctx,
            lock,
            goal_wake: None,
        }
    }

    pub fn with_goal_wake(mut self, wake: Arc<tokio::sync::Notify>) -> Self {
        self.goal_wake = Some(wake);
        self
    }

    pub fn lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.lock.clone()
    }

    pub fn ctx(&self) -> &LaneCtx {
        &self.ctx
    }

    pub async fn process_inbox_message(&self) -> Result<CycleResult> {
        let _guard = self.lock.lock().await;
        let mut inbox_result: Option<InboxResult> = None;
        match self.process_locked(&mut inbox_result).await {
            Ok(result) => Ok(result),
            Err(exc) => {
                if let Some(res) = inbox_result.as_ref() {
                    let _ = self.undo_failed_inbox_presentation(&res.inbox_items).await;
                }
                let activity = self.ctx.activity();
                let mut meta = Map::new();
                meta.insert("phase".into(), json!("process_inbox_message"));
                meta.insert("error".into(), json!(truncate_chars(&exc.to_string(), 200)));
                meta.insert("session_type".into(), json!("inbox"));
                meta.insert("thread_id".into(), json!(INBOX_THREAD_ID));
                let summary = t("anima.inbox_error", &[("exc", "Error")]);
                let _ = activity.log(
                    "error",
                    ActivityFields {
                        content: String::new(),
                        summary,
                        from_person: String::new(),
                        to_person: String::new(),
                        channel: String::new(),
                        tool: String::new(),
                        via: String::new(),
                        ctx: None,
                        meta,
                        origin: String::new(),
                        origin_chain: Vec::new(),
                        safe: true,
                    },
                );
                Err(exc)
            }
        }
    }

    async fn process_locked(
        &self,
        inbox_result_slot: &mut Option<InboxResult>,
    ) -> Result<CycleResult> {
        let activity = self.ctx.activity();
        let model_config = self.ctx.model_config()?;
        let budget_result = if model_config.token_budget_monthly.is_some() {
            let spec = self.ctx.spec("", "inbox", INBOX_THREAD_ID);
            crate::rt::runtime::cycle::check_monthly_token_budget(&spec, &model_config).await?
        } else {
            None
        };

        let mut start_meta = Map::new();
        start_meta.insert("session_type".into(), json!("inbox"));
        start_meta.insert("thread_id".into(), json!(INBOX_THREAD_ID));
        activity.log(
            "inbox_processing_start",
            ActivityFields {
                content: String::new(),
                summary: t("anima.inbox_start", &[]),
                from_person: String::new(),
                to_person: String::new(),
                channel: String::new(),
                tool: String::new(),
                via: String::new(),
                ctx: None,
                meta: start_meta,
                origin: String::new(),
                origin_chain: Vec::new(),
                safe: false,
            },
        )?;

        let result = self.process_inbox_messages(budget_result.is_none()).await?;
        let shared_dir = crate::rt::paths::shared_dir_in(&self.ctx.data_dir);
        record_board_mention_picks(&shared_dir, &self.ctx.anima, &result.inbox_items);
        *inbox_result_slot = Some(result);

        let res = inbox_result_slot
            .as_ref()
            .expect("inbox result just stored");
        if res.unread_count == 0 {
            if !res.inbox_items.is_empty() {
                self.archive_processed_messages(&res.inbox_items, &res.senders, &BTreeSet::new())
                    .await?;
            }
            return Ok(CycleResult {
                trigger: "inbox".into(),
                action: "idle".into(),
                summary: "No unread messages".into(),
                ..Default::default()
            });
        }

        let senders_str = res.senders.iter().cloned().collect::<Vec<_>>().join(", ");
        let trigger = format!("inbox:{senders_str}");

        if let Some(budget_result) = budget_result {
            let mut meta = Map::new();
            meta.insert(
                "senders".into(),
                Value::Array(res.senders.iter().map(|s| json!(s)).collect()),
            );
            meta.insert("count".into(), json!(res.unread_count));
            meta.insert("trigger".into(), json!("inbox"));
            meta.insert("session_type".into(), json!("inbox"));
            meta.insert("thread_id".into(), json!(INBOX_THREAD_ID));
            activity.log(
                "inbox_processing_end",
                ActivityFields {
                    content: String::new(),
                    summary: budget_result.summary.clone(),
                    from_person: String::new(),
                    to_person: String::new(),
                    channel: String::new(),
                    tool: String::new(),
                    via: String::new(),
                    ctx: None,
                    meta,
                    origin: String::new(),
                    origin_chain: Vec::new(),
                    safe: false,
                },
            )?;
            return Ok(budget_result);
        }

        // v1 renders prompt lines from inbox_items (received order) and the wait hint from
        // messages (post-overflow order).
        let prompt_messages: Vec<Message> = res.inbox_items.iter().map(|i| i.msg.clone()).collect();
        let env = InboxEnv {
            data_dir: &self.ctx.data_dir,
            anima_dir: &self.ctx.anima_dir,
            now: self.ctx.now(),
        };
        let prompt_info = inbox_prompt_with_counts_and_hint(
            &env,
            &prompt_messages,
            &res.retry_counts,
            Some(&res.messages),
        )?;
        let prompt = prompt_info.prompt;

        let suppression_channels = board_mention_suppression_channels(&res.inbox_items);
        let run_trigger_entries: Vec<Value> = run_trigger_entries(&res.inbox_items)
            .into_iter()
            .map(Value::Object)
            .collect();

        let mut journal = StreamingJournal::with_clock_arc(
            &self.ctx.anima_dir,
            "inbox",
            "default",
            self.ctx.clock.clone(),
        );
        journal.open(&trigger, &senders_str, "")?;

        let fb = self.ctx.fallback_context()?;
        let config = self.ctx.background_config(&fb, &activity, "inbox")?;
        let mut base_spec = self.ctx.spec(prompt, trigger.clone(), INBOX_THREAD_ID);
        base_spec.extra_env.extend([
            crate::rt::engine::run_env::board_reply_channels_env(&suppression_channels),
            crate::rt::engine::run_env::run_triggers_env(&run_trigger_entries),
        ]);
        let ctx_for_run = self.ctx.clone();
        let run_result =
            run_with_model_fallback(&fb, &config, &config, "inbox", &activity, move |cfg| {
                let mut spec = base_spec.clone();
                spec.model_config_override = Some(cfg);
                let ctx = ctx_for_run.clone();
                async move { ctx.run_cycle(spec).await }
            })
            .await;

        let result = match run_result {
            Ok(result) => result,
            Err(exc) => {
                let reason =
                    crate::rt::runtime::fallback::classify_llm_error_message(&exc.to_string()).0;
                CycleResult {
                    trigger: trigger.clone(),
                    action: "error".into(),
                    stop_kind: "stream_error".into(),
                    summary: exc.to_string(),
                    reason: reason.value().to_string(),
                    ..Default::default()
                }
            }
        };

        // Non-streaming cycle: successful cycles use the final summary as the
        // accumulated response text; failed cycles have no streamed text.
        let accumulated_text = if action_error_cycle_failed(&result) {
            String::new()
        } else {
            result.summary.clone()
        };
        let journal_result = (|| -> Result<()> {
            journal.write_text(&accumulated_text)?;
            journal.finalize(&truncate_chars(&result.summary, 500))?;
            Ok(())
        })();
        let close_result = journal.close();
        journal_result?;
        close_result?;

        let cycle_failed = action_error_cycle_failed(&result);

        if !cycle_failed && !accumulated_text.trim().is_empty() {
            let mut meta = Map::new();
            meta.insert("trigger".into(), json!(trigger));
            meta.insert("session_type".into(), json!("inbox"));
            meta.insert("thread_id".into(), json!(INBOX_THREAD_ID));
            activity.log(
                "response_sent",
                ActivityFields {
                    content: truncate_chars(&accumulated_text, 2000),
                    summary: truncate_chars(&accumulated_text, 200),
                    from_person: String::new(),
                    to_person: senders_str.clone(),
                    channel: "inbox".into(),
                    tool: String::new(),
                    via: String::new(),
                    ctx: None,
                    meta,
                    origin: String::new(),
                    origin_chain: Vec::new(),
                    safe: false,
                },
            )?;
            record_inbox_answers(
                &self.ctx.data_dir,
                &self.ctx.anima_dir,
                &shared_dir,
                &res.inbox_items,
                &self.ctx.anima,
                &accumulated_text,
                self.ctx.now(),
            );
        }

        if !cycle_failed && !accumulated_text.trim().is_empty() {
            let cfg = PromptConfig::load(&self.ctx.data_dir);
            if cfg.slack_auto_response() || cfg.discord_auto_response() {
                warn_auto_responders_once(&shared_dir);
            }
        }

        if cycle_failed {
            self.undo_failed_inbox_presentation(&res.inbox_items)
                .await?;
        } else if !accumulated_text.trim().is_empty() || !BTreeSet::<String>::new().is_empty() {
            self.archive_processed_messages(&res.inbox_items, &res.senders, &BTreeSet::new())
                .await?;
        } else {
            let counts_path = self
                .ctx
                .anima_dir
                .join("state")
                .join("inbox_read_counts.json");
            let counts: Map<String, Value> = fs::read_to_string(&counts_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let all_exhausted = !res.inbox_items.is_empty()
                && res.inbox_items.iter().all(|item| {
                    let key = item.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    counts.get(key).and_then(Value::as_i64).unwrap_or(0) > MAX_INBOX_RETRIES as i64
                });
            if all_exhausted {
                self.archive_processed_messages(&res.inbox_items, &res.senders, &BTreeSet::new())
                    .await?;
            }
        }

        let mut end_meta = Map::new();
        end_meta.insert(
            "senders".into(),
            Value::Array(res.senders.iter().map(|s| json!(s)).collect()),
        );
        end_meta.insert("count".into(), json!(res.unread_count));
        end_meta.insert("trigger".into(), json!(trigger));
        end_meta.insert("session_type".into(), json!("inbox"));
        end_meta.insert("thread_id".into(), json!(INBOX_THREAD_ID));
        end_meta.insert(
            "status".into(),
            json!(if cycle_failed { "failed" } else { "completed" }),
        );
        end_meta.insert("reason".into(), json!(result.reason));
        end_meta.insert("stop_kind".into(), json!(result.stop_kind));
        activity.log(
            "inbox_processing_end",
            ActivityFields {
                content: String::new(),
                summary: truncate_chars(&result.summary, 200),
                from_person: String::new(),
                to_person: String::new(),
                channel: String::new(),
                tool: String::new(),
                via: String::new(),
                ctx: None,
                meta: end_meta,
                origin: String::new(),
                origin_chain: Vec::new(),
                safe: false,
            },
        )?;
        Ok(result)
    }

    pub(crate) async fn process_inbox_messages(&self, track_retries: bool) -> Result<InboxResult> {
        let messenger = messenger(&self.ctx)?;
        if !messenger.has_unread() {
            return Ok(InboxResult::default());
        }

        let mut received = messenger.receive_with_paths();
        // Messages addressed to a goal chat thread go straight into that goal's queue; only
        // non-closed goals claim them, closed goals keep the normal inbox path.
        let mut inbox_items: Vec<InboxItem> = Vec::with_capacity(received.len());
        if !received.is_empty() {
            let store = GoalStore::new(&self.ctx.data_dir, self.ctx.clock.clone());
            let mut routed_any = false;
            let open_goals: Vec<_> = store
                .list(&self.ctx.anima)
                .unwrap_or_default()
                .into_iter()
                .filter(|goal| goal.status != GoalStatus::Closed)
                .collect();
            for item in received.drain(..) {
                let mut routed = false;
                if let Some(goal_id) = goal_id_from_thread(&item.msg.thread_id)
                    && let Ok(goal) = store.get(&self.ctx.anima, &goal_id)
                    && goal.status != GoalStatus::Closed
                {
                    match store.enqueue_message_status(
                        &self.ctx.anima,
                        &goal_id,
                        &item.msg.id,
                        &item.msg.content,
                        &item.msg.from_person,
                    ) {
                        Ok(_) => {
                            routed = true;
                            routed_any = true;
                            // The message is already durable in the goal queue; an archive
                            // failure leaves the source file for an idempotent retry and
                            // must not send this copy down the normal inbox path too.
                            let _ = messenger.archive_paths(std::slice::from_ref(&item));
                        }
                        Err(_) => {}
                    }
                }
                if !routed {
                    // The one a goal waits for may write without naming the goal. It gets a copy;
                    // the message may be about something else, so it stays in the inbox too.
                    for goal in &open_goals {
                        if crate::rt::goals::runner::awaits_sender(goal, &item.msg.from_person)
                            && store
                                .enqueue_message_status(
                                    &self.ctx.anima,
                                    &goal.id,
                                    &item.msg.id,
                                    &item.msg.content,
                                    &item.msg.from_person,
                                )
                                .is_ok_and(|(_, created)| created)
                        {
                            routed_any = true;
                        }
                    }
                    inbox_items.push(item);
                }
            }
            if routed_any {
                if let Some(wake) = &self.goal_wake {
                    wake.notify_one();
                }
                if inbox_items.is_empty() {
                    return Ok(InboxResult::default());
                }
            }
        }
        let mut messages: Vec<Message> = inbox_items.iter().map(|i| i.msg.clone()).collect();
        let mut unread_count = messages.len();
        let mut senders: BTreeSet<String> =
            messages.iter().map(|m| m.from_person.clone()).collect();

        if track_retries {
            let critical: Vec<Message> = messages
                .iter()
                .filter(|m| m.intent == "delegation")
                .cloned()
                .collect();
            let non_critical: Vec<Message> = messages
                .iter()
                .filter(|m| m.intent != "delegation")
                .cloned()
                .collect();
            let now = self.ctx.now();
            let (kept, _overflow_count) =
                overflow_to_files(&self.ctx.anima_dir, now, &non_critical).await;
            let mut next = critical;
            next.extend(kept);
            messages = next;
            unread_count = messages.len();
            senders = messages.iter().map(|m| m.from_person.clone()).collect();
        }

        // Delegation DM framework-level handling.
        let mut delegation_items: Vec<InboxItem> = Vec::new();
        let mut non_delegation_items: Vec<InboxItem> = Vec::new();
        for item in inbox_items.drain(..) {
            if item.msg.intent == "delegation" && extract_task_id(&item.msg).is_some() {
                delegation_items.push(item);
            } else {
                non_delegation_items.push(item);
            }
        }
        if !delegation_items.is_empty() {
            let unresolved = handle_delegation_dms(&self.ctx, &messenger, &delegation_items).await;
            non_delegation_items.extend(unresolved);
            inbox_items = non_delegation_items;
            messages = inbox_items.iter().map(|i| i.msg.clone()).collect();
            unread_count = messages.len();
            senders = messages.iter().map(|m| m.from_person.clone()).collect();
        } else {
            inbox_items = non_delegation_items;
        }

        // Defer self-generated task notices while external inbox is waiting.
        let external_present = inbox_items
            .iter()
            .any(|item| matches!(item.msg.source.as_str(), "slack" | "chatwork"));
        let deferred_internal: Vec<InboxItem> = inbox_items
            .iter()
            .filter(|item| is_self_task_completion_notice(&item.msg, &self.ctx.anima))
            .cloned()
            .collect();
        if external_present
            && !deferred_internal.is_empty()
            && deferred_internal.len() < inbox_items.len()
        {
            let _ = messenger.archive_paths(&deferred_internal);
            inbox_items.retain(|item| {
                !deferred_internal
                    .iter()
                    .any(|d| d.path == item.path && d.msg.id == item.msg.id)
            });
            messages = inbox_items.iter().map(|i| i.msg.clone()).collect();
            unread_count = messages.len();
            senders = messages.iter().map(|m| m.from_person.clone()).collect();
        }

        let counts_path = self
            .ctx
            .anima_dir
            .join("state")
            .join("inbox_read_counts.json");
        let mut read_counts: Map<String, Value> = Map::new();
        if track_retries {
            read_counts = fs::read_to_string(&counts_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            for item in &inbox_items {
                let key = item
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                let current = read_counts.get(&key).and_then(Value::as_i64).unwrap_or(0);
                read_counts.insert(key, json!(current + 1));
            }
            let inbox_dir = self.ctx.data_dir.join("shared/inbox").join(&self.ctx.anima);
            read_counts.retain(|key, _| inbox_dir.join(key).exists());
        }

        let mut stale_items: Vec<InboxItem> = Vec::new();
        let mut kept_items: Vec<InboxItem> = Vec::new();
        let mut stale_keys: HashSet<String> = HashSet::new();
        for item in inbox_items.drain(..) {
            let key = item
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if track_retries
                && read_counts.get(&key).and_then(Value::as_i64).unwrap_or(0)
                    > MAX_INBOX_RETRIES as i64
            {
                stale_items.push(item);
                // serde_json's preserve_order Map::remove is a swap-remove;
                // retain after the loop preserves v1 dict insertion order.
                stale_keys.insert(key);
            } else {
                kept_items.push(item);
            }
        }
        if !stale_keys.is_empty() {
            read_counts.retain(|key, _| !stale_keys.contains(key));
        }
        if !stale_items.is_empty() {
            let now = self.ctx.now();
            let mut write_ok = true;
            for item in &stale_items {
                if write_overflow_file(&self.ctx.anima_dir, now, &item.msg)
                    .await
                    .is_none()
                {
                    write_ok = false;
                }
            }
            if write_ok {
                let _ = messenger.archive_paths(&stale_items);
            }
            inbox_items = kept_items;
            messages = inbox_items.iter().map(|i| i.msg.clone()).collect();
            unread_count = messages.len();
            senders = messages.iter().map(|m| m.from_person.clone()).collect();
        } else {
            inbox_items = kept_items;
        }

        if track_retries {
            let _ = atomic_write_json_opts(
                &counts_path,
                &Value::Object(read_counts.clone()),
                &JsonWriteOptions::compact(),
            );
        }

        if !track_retries {
            return Ok(InboxResult {
                inbox_items,
                messages,
                senders,
                unread_count,
                prompt_parts: Vec::new(),
                retry_counts: HashMap::new(),
            });
        }

        let mut retry_counts: HashMap<String, usize> = HashMap::new();
        for item in &inbox_items {
            let key = item.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let count = read_counts.get(key).and_then(Value::as_i64).unwrap_or(1) as usize;
            retry_counts.insert(item.msg.id.clone(), count);
        }

        let prompt_messages: Vec<Message> = inbox_items.iter().map(|i| i.msg.clone()).collect();
        let env = InboxEnv {
            data_dir: &self.ctx.data_dir,
            anima_dir: &self.ctx.anima_dir,
            now: self.ctx.now(),
        };
        let prompt_info = inbox_prompt_with_counts_and_hint(
            &env,
            &prompt_messages,
            &retry_counts,
            Some(&messages),
        )?;
        let prompt_parts = vec![prompt_info.prompt];

        let now = self.ctx.now();
        let msg_ts = now.format("%H:%M").to_string();
        let recordable: Vec<&Message> = messages.iter().filter(|m| m.kind != "ack").collect();
        for msg in recordable.iter().take(50) {
            let episode = format!(
                "{}\n",
                t(
                    "anima.msg_received_episode",
                    &[
                        ("ts", msg_ts.as_str()),
                        ("from_person", msg.from_person.as_str()),
                        (
                            "content",
                            truncate_with_thread_ctx(&msg.content, 300, 1000).as_str(),
                        ),
                    ],
                )
            );
            let date = now.format("%Y-%m-%d").to_string();
            let _ = crate::rt::state::append_episode(&self.ctx.anima_dir, &date, &episode);
        }

        for msg in recordable.iter().take(50) {
            let origin = source_to_origin(&msg.source);
            let origin_chain = if msg.origin_chain.is_empty() {
                vec![origin.to_string()]
            } else {
                msg.origin_chain.clone()
            };
            let mut meta = Map::new();
            meta.insert("from_type".into(), json!(msg.source));
            meta.insert("message_id".into(), json!(msg.id));
            meta.insert(
                "trigger".into(),
                json!(format!("inbox:{}", msg.from_person)),
            );
            meta.insert("session_type".into(), json!("inbox"));
            meta.insert("thread_id".into(), json!(INBOX_THREAD_ID));
            if msg.kind == "board_mention" {
                for key in ["board_channel", "board_post_id"] {
                    if let Some(value) = msg.meta.get(key).and_then(Value::as_str)
                        && !value.is_empty()
                    {
                        meta.insert(key.into(), json!(value));
                    }
                }
            }
            let activity = self.ctx.activity();
            activity.log(
                "message_received",
                ActivityFields {
                    content: msg.content.clone(),
                    summary: truncate_chars(&msg.content, 200),
                    from_person: msg.from_person.clone(),
                    to_person: self.ctx.anima.clone(),
                    channel: "inbox".into(),
                    tool: String::new(),
                    via: String::new(),
                    ctx: None,
                    meta,
                    origin: origin.to_string(),
                    origin_chain,
                    safe: false,
                },
            )?;
        }

        Ok(InboxResult {
            inbox_items,
            messages,
            senders,
            unread_count,
            prompt_parts,
            retry_counts,
        })
    }

    async fn archive_processed_messages(
        &self,
        inbox_items: &[InboxItem],
        senders: &BTreeSet<String>,
        replied_to: &BTreeSet<String>,
    ) -> Result<()> {
        let messenger = messenger(&self.ctx)?;
        let _archived = messenger.archive_paths(inbox_items)?;
        let _unreplied: BTreeSet<String> = senders.difference(replied_to).cloned().collect();
        Ok(())
    }

    async fn undo_failed_inbox_presentation(&self, items: &[InboxItem]) -> Result<()> {
        let path = self
            .ctx
            .anima_dir
            .join("state")
            .join("inbox_read_counts.json");
        if items.is_empty() || !path.exists() {
            return Ok(());
        }
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(_) => return Ok(()),
        };
        let parsed: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => return Ok(()),
        };
        let Some(mut counts) = parsed.as_object().cloned() else {
            return Ok(());
        };
        let mut removed_keys: HashSet<String> = HashSet::new();
        for item in items {
            let key = item.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if let Some(value) = counts.get(key)
                && let Some(count) = value.as_i64()
            {
                if count > 1 {
                    counts.insert(key.to_string(), json!(count - 1));
                } else {
                    removed_keys.insert(key.to_string());
                }
            }
        }
        if !removed_keys.is_empty() {
            counts.retain(|key, _| !removed_keys.contains(key));
        }
        let _ = atomic_write_json_opts(&path, &Value::Object(counts), &JsonWriteOptions::compact());
        Ok(())
    }
}

fn messenger(ctx: &LaneCtx) -> Result<Messenger> {
    let shared = crate::rt::paths::shared_dir_in(&ctx.data_dir);
    Messenger::with_clock_arc(shared, ctx.anima.clone(), ctx.clock.clone())
}

fn board_mention_channel(item: &InboxItem) -> String {
    if item.msg.kind != "board_mention" {
        return String::new();
    }
    if let Some(channel) = item.msg.meta.get("board_channel").and_then(Value::as_str)
        && !channel.is_empty()
    {
        return channel.to_string();
    }
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re =
        RE.get_or_init(|| regex::Regex::new(r"^\[board_reply:channel=([^,\]\s]+),from=").unwrap());
    re.captures(&item.msg.content)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

fn board_mention_suppression_channels(items: &[InboxItem]) -> BTreeSet<String> {
    items
        .iter()
        .map(board_mention_channel)
        .filter(|c| !c.is_empty())
        .collect()
}

fn record_board_mention_picks(shared_dir: &Path, anima_name: &str, items: &[InboxItem]) {
    let reader = format!("anima:{anima_name}");
    for item in items {
        if item.msg.kind != "board_mention" {
            continue;
        }
        let Some(channel) = item.msg.meta.get("board_channel").and_then(Value::as_str) else {
            continue;
        };
        let Some(post_id) = item.msg.meta.get("board_post_id").and_then(Value::as_str) else {
            continue;
        };
        if channel.is_empty() || post_id.is_empty() {
            continue;
        }
        let _ = crate::rt::comms::channels::add_picked(shared_dir, channel, &reader, post_id);
    }
}

fn record_inbox_answers(
    data_dir: &Path,
    anima_dir: &Path,
    shared_dir: &Path,
    items: &[InboxItem],
    anima_name: &str,
    text: &str,
    now: DateTime<FixedOffset>,
) {
    if text.trim().is_empty() {
        return;
    }
    let cfg = PromptConfig::load(data_dir);
    let Some(hub) = cfg.at(&["hub"]).and_then(Value::as_object) else {
        return;
    };
    let enabled = hub.get("timeline_enabled").map(py_truthy).unwrap_or(false);
    if !enabled {
        return;
    }
    let company = hub
        .get("company")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if company.is_empty() {
        return;
    }
    let status = fs::read_to_string(anima_dir.join("status.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let anima_company = status
        .as_ref()
        .and_then(|v| v.get("company"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if anima_company != company {
        return;
    }
    let mut answered: BTreeSet<String> = BTreeSet::new();
    for item in items {
        let msg = &item.msg;
        let board_post_id = msg
            .meta
            .get("board_post_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if msg.source == "anima" && board_post_id.is_empty() {
            continue;
        }
        let mut refs = vec![msg.id.clone()];
        if !board_post_id.is_empty() {
            refs.push(board_post_id.to_string());
        }
        for ref_ in refs {
            if ref_.is_empty() {
                continue;
            }
            let human = find_human_timeline_item(shared_dir, company, &ref_, now);
            let Some(human) = human else { continue };
            let human_id = human.get("id").and_then(Value::as_str).unwrap_or("");
            if human_id.is_empty() || answered.contains(human_id) {
                continue;
            }
            answered.insert(human_id.to_string());
            let person = human.get("from").and_then(Value::as_str).unwrap_or("");
            if person.is_empty() {
                continue;
            }
            let _ = append_answered_timeline_item(
                shared_dir,
                company,
                anima_name,
                person,
                text,
                human.get("via").and_then(Value::as_str),
                human_id,
                now,
            );
        }
    }
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn timeline_month_paths(shared_dir: &Path, now: DateTime<FixedOffset>) -> [PathBuf; 2] {
    use chrono::{Datelike, Duration as ChronoDuration};
    let today = now.date_naive();
    let current = format!("{:04}-{:02}", today.year(), today.month());
    let first = chrono::NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
    let previous_date = first - ChronoDuration::days(1);
    let previous = format!("{:04}-{:02}", previous_date.year(), previous_date.month());
    [
        shared_dir.join("timeline").join(format!("{current}.jsonl")),
        shared_dir
            .join("timeline")
            .join(format!("{previous}.jsonl")),
    ]
}

fn find_human_timeline_item(
    shared_dir: &Path,
    company: &str,
    ref_: &str,
    now: DateTime<FixedOffset>,
) -> Option<Value> {
    let mut best: Option<(f64, Value)> = None;
    for path in timeline_month_paths(shared_dir, now) {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(item) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if item.get("company").and_then(Value::as_str) != Some(company) {
                continue;
            }
            if item.get("kind").and_then(Value::as_str) != Some("human") {
                continue;
            }
            if item.get("ref").and_then(Value::as_str) != Some(ref_) {
                continue;
            }
            let ts = item.get("ts").and_then(Value::as_str).unwrap_or("");
            let rank = crate::rt::state::parse_iso_aware(ts)
                .map(|dt| dt.timestamp() as f64)
                .unwrap_or(0.0);
            if best.as_ref().is_none_or(|(r, _)| rank > *r) {
                best = Some((rank, item));
            }
        }
    }
    best.map(|(_, item)| item)
}

#[allow(clippy::too_many_arguments)]
fn append_answered_timeline_item(
    shared_dir: &Path,
    company: &str,
    anima_name: &str,
    person: &str,
    text: &str,
    via: Option<&str>,
    about: &str,
    now: DateTime<FixedOffset>,
) -> Option<String> {
    let ts = format_iso(&now);
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ts.hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    COUNTER.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
    let id = format!("tl_{:016x}", hasher.finish());
    let text_trimmed = text.trim();
    let text_value: String = text_trimmed.chars().take(4000).collect();
    let mut item = Map::new();
    item.insert("id".into(), json!(id));
    item.insert("ts".into(), json!(ts));
    item.insert("from".into(), json!(anima_name));
    item.insert("company".into(), json!(company));
    item.insert("kind".into(), json!("answered"));
    item.insert("text".into(), json!(text_value));
    item.insert("about".into(), json!(about));
    item.insert("urgent".into(), json!(false));
    item.insert("ref".into(), Value::Null);
    item.insert("source".into(), json!("anima"));
    item.insert("priority".into(), Value::Null);
    item.insert("delivered".into(), Value::Null);
    item.insert("to".into(), json!(person));
    item.insert(
        "via".into(),
        match via {
            Some(v) => json!(v),
            None => Value::Null,
        },
    );
    item.insert("label".into(), Value::Null);
    item.insert("key".into(), Value::Null);
    item.insert("callback_id".into(), Value::Null);
    let month = ts.get(..7).unwrap_or("");
    let path = shared_dir.join("timeline").join(format!("{month}.jsonl"));
    crate::rt::state::append_jsonl_locked(&path, Some(&Value::Object(item)), None, false, false)
        .ok()?;
    Some(id)
}

fn run_trigger_entries(items: &[InboxItem]) -> Vec<Map<String, Value>> {
    let mut triggers = Vec::new();
    for item in items {
        let msg = &item.msg;
        let mut trigger = Map::new();
        trigger.insert("id".into(), json!(msg.id));
        trigger.insert("from".into(), json!(msg.from_person));
        trigger.insert("type".into(), json!(msg.kind));
        if !msg.thread_id.is_empty() {
            trigger.insert("thread_id".into(), json!(msg.thread_id));
        }
        for key in ["board_channel", "board_post_id"] {
            if let Some(value) = msg.meta.get(key).and_then(Value::as_str)
                && !value.is_empty()
            {
                trigger.insert(key.into(), json!(value));
            }
        }
        triggers.push(trigger);
    }
    triggers
}

async fn handle_delegation_dms(
    ctx: &LaneCtx,
    messenger: &Messenger,
    items: &[InboxItem],
) -> Vec<InboxItem> {
    let mut unresolved: Vec<InboxItem> = Vec::new();
    for item in items {
        let msg = &item.msg;
        let Some(task_id) = extract_task_id(msg) else {
            continue;
        };
        let state = check_task_state(&ctx.anima_dir, &task_id);
        if state == "missing" {
            unresolved.push(item.clone());
            continue;
        }
        let now = ctx.now();
        let msg_ts = now.format("%H:%M").to_string();
        let episode = format!(
            "{}\n",
            t(
                "anima.msg_received_episode",
                &[
                    ("ts", msg_ts.as_str()),
                    ("from_person", msg.from_person.as_str()),
                    (
                        "content",
                        truncate_with_thread_ctx(&msg.content, 300, 1000).as_str(),
                    ),
                ],
            )
        );
        let date = now.format("%Y-%m-%d").to_string();
        let _ = crate::rt::state::append_episode(&ctx.anima_dir, &date, &episode);
        let chain = if msg.origin_chain.is_empty() {
            vec![ORIGIN_ANIMA.to_string()]
        } else {
            msg.origin_chain.clone()
        };
        let mut meta = Map::new();
        meta.insert("from_type".into(), json!(msg.source));
        meta.insert("message_id".into(), json!(msg.id));
        meta.insert("delegation_state".into(), json!(state));
        meta.insert("task_id".into(), json!(task_id));
        meta.insert("trigger".into(), json!("inbox:delegation"));
        meta.insert("session_type".into(), json!("inbox"));
        meta.insert("thread_id".into(), json!(INBOX_THREAD_ID));
        let activity = ctx.activity();
        let _ = activity.log(
            "message_received",
            ActivityFields {
                content: msg.content.clone(),
                summary: format!(
                    "[delegation DM - framework handled, state={state}] {}",
                    truncate_chars(&msg.content, 150)
                ),
                from_person: msg.from_person.clone(),
                to_person: ctx.anima.clone(),
                channel: "inbox".into(),
                tool: String::new(),
                via: String::new(),
                ctx: None,
                meta,
                origin: ORIGIN_ANIMA.to_string(),
                origin_chain: chain,
                safe: false,
            },
        );
    }
    let resolved: Vec<InboxItem> = items
        .iter()
        .filter(|item| {
            !unresolved
                .iter()
                .any(|u| u.path == item.path && u.msg.id == item.msg.id)
        })
        .cloned()
        .collect();
    let _ = messenger.archive_paths(&resolved);
    unresolved
}

async fn overflow_to_files(
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
    messages: &[Message],
) -> (Vec<Message>, usize) {
    cleanup_overflow(anima_dir).await;
    if messages.len() <= NON_CRITICAL_LIMIT {
        return (messages.to_vec(), 0);
    }
    let kept = messages[..NON_CRITICAL_LIMIT].to_vec();
    let overflow = &messages[NON_CRITICAL_LIMIT..];
    let mut wrote_all = true;
    for msg in overflow {
        if write_overflow_file(anima_dir, now, msg).await.is_none() {
            wrote_all = false;
            break;
        }
    }
    if wrote_all {
        (kept, overflow.len())
    } else {
        (messages.to_vec(), 0)
    }
}

async fn write_overflow_file(
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
    msg: &Message,
) -> Option<PathBuf> {
    let root = anima_dir.join("state").join("overflow_inbox");
    let timestamp = format_iso(&now);
    let stamp: String = timestamp
        .chars()
        .take(19)
        .filter(|c| *c != ':' && *c != '-')
        .map(|c| if c == 'T' { '_' } else { c })
        .collect();
    let sender_raw = if msg.from_person.is_empty() {
        "unknown".to_string()
    } else {
        msg.from_person.clone()
    };
    let mut sender: String = sender_raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if sender.is_empty() {
        sender = "unknown".into();
    }
    let base = format!("{stamp}_{sender}");
    let content = format!(
        "---\nfrom: {}\nts: {}\nintent: {}\ntype: {}\n---\n\n{}",
        if msg.from_person.is_empty() {
            "unknown".to_string()
        } else {
            msg.from_person.clone()
        },
        timestamp,
        msg.intent,
        msg.kind,
        msg.content
    );
    if fs::create_dir_all(&root).is_err() {
        return None;
    }
    let mut path = root.join(format!("{base}.md"));
    let mut counter = 2;
    while path.exists() {
        path = root.join(format!("{base}_{counter}.md"));
        counter += 1;
    }
    fs::write(&path, content).ok()?;
    Some(path)
}

async fn cleanup_overflow(anima_dir: &Path) {
    let root = anima_dir.join("state").join("overflow_inbox");
    if !root.exists() {
        return;
    }
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        if let Ok(meta) = fs::metadata(&path)
            && let Ok(mtime) = meta.modified()
        {
            files.push((mtime, path));
        }
    }
    files.sort_by_key(|(mtime, _)| *mtime);
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(OVERFLOW_MAX_AGE_DAYS * 86400))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    for (mtime, path) in &files {
        if *mtime < cutoff {
            let _ = fs::remove_file(path);
        }
    }
    let mut remaining: Vec<(SystemTime, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        if let Ok(meta) = fs::metadata(&path)
            && let Ok(mtime) = meta.modified()
        {
            remaining.push((mtime, path));
        }
    }
    remaining.sort_by_key(|(mtime, _)| *mtime);
    if remaining.len() > OVERFLOW_MAX_FILES {
        let excess = remaining.len() - OVERFLOW_MAX_FILES;
        for (_, path) in remaining.into_iter().take(excess) {
            let _ = fs::remove_file(path);
        }
    }
}

fn warn_auto_responders_once(_shared_dir: &Path) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "inbox lane: Slack/Discord auto responders are not ported; skipping auto-response"
        );
    }
}

fn action_error_cycle_failed(result: &CycleResult) -> bool {
    result.action == "error" || !result.reason.is_empty()
}

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

#[cfg(test)]
#[path = "inbox_golden_tests.rs"]
mod golden_tests;
