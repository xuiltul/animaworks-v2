//! Port of v1 `core/anima/inbox.py` prompt rendering.

use super::trust::{
    ORIGIN_ANIMA, ORIGIN_EXTERNAL_PLATFORM, ORIGIN_HUMAN, ORIGIN_UNKNOWN, wrap_inbox_message,
};
use crate::rt::assets::{prompt, t};
use crate::rt::model::Message;
use crate::rt::prompt_inputs::config::Config;
use crate::rt::prompt_inputs::fsutil::PyJson;
use crate::rt::prompt_inputs::tasks::TaskStore;
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

pub struct Env<'a> {
    pub data_dir: &'a Path,
    pub anima_dir: &'a Path,
    pub now: chrono::DateTime<chrono::FixedOffset>,
}

#[derive(Clone, Debug)]
pub struct DelegationItem {
    pub message_id: String,
    pub task_id: String,
    pub state: String,
    pub unresolved: bool,
}

#[derive(Clone, Debug)]
pub struct InboxPrompt {
    pub prompt: String,
    pub presented_ids: Vec<String>,
    pub delegation_items: Vec<DelegationItem>,
}

const THREAD_CTX_BUDGET: usize = 300;
/// Longer bodies are cut with a note; instructions and evidence often run past a few thousand.
const MSG_BODY_BUDGET: usize = 20_000;

fn thread_ctx_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)(\[Thread context[^\]]*\].*?\[/Thread context\]\s*)")
            .expect("thread ctx regex")
    })
}

fn task_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:タスクID|Task ID):\s*([a-f0-9]{12})").expect("task id regex"))
}

fn urgent_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)緊急|至急|障害|失敗|期限|要対応|ブロック|\b(urgent|blocked|failed|deadline|incident)\b")
            .expect("urgent regex")
    })
}

pub(crate) fn truncate_with_thread_ctx(
    content: &str,
    ctx_budget: usize,
    body_budget: usize,
) -> String {
    let re = thread_ctx_re();
    let Some(m) = re.find(content).filter(|m| m.start() == 0) else {
        return content.chars().take(body_budget).collect();
    };
    let mut ctx_part: String = m.as_str().chars().collect();
    let body_part: String = content[m.end()..].chars().collect();
    if ctx_part.chars().count() > ctx_budget {
        let truncated: String = ctx_part.chars().take(ctx_budget).collect();
        ctx_part = format!("{}...\n", truncated.trim_end());
    }
    ctx_part.push_str(&body_part.chars().take(body_budget).collect::<String>());
    ctx_part
}

fn message_body(content: &str) -> String {
    let mut body = truncate_with_thread_ctx(content, THREAD_CTX_BUDGET, MSG_BODY_BUDGET);
    let start = thread_ctx_re()
        .find(content)
        .filter(|m| m.start() == 0)
        .map_or(0, |m| m.end());
    let total = content[start..].chars().count();
    if total > MSG_BODY_BUDGET {
        body.push_str(&format!(
            "\n[truncated: first {MSG_BODY_BUDGET} of {total} characters]"
        ));
    }
    body
}

fn extract_user_body(content: &str) -> String {
    let re = thread_ctx_re();
    match re.find(content).filter(|m| m.start() == 0) {
        None => content.trim().to_string(),
        Some(m) => content[m.end()..].trim().to_string(),
    }
}

pub(crate) fn is_self_task_completion_notice(msg: &Message, anima_name: &str) -> bool {
    if msg.source != "anima" || msg.from_person != anima_name {
        return false;
    }
    if let Some(value) = msg.meta.get("event") {
        return value.as_str() == Some("task_completed");
    }
    let body = extract_user_body(&msg.content);
    body.starts_with("タスク「") && body.contains("が完了しました")
}

pub(crate) fn source_to_origin(source: &str) -> &'static str {
    match source {
        "slack" | "chatwork" | "googlechat" | "discord" | "zoom" => ORIGIN_EXTERNAL_PLATFORM,
        "human" => ORIGIN_HUMAN,
        "anima" => ORIGIN_ANIMA,
        _ => ORIGIN_UNKNOWN,
    }
}

pub(crate) fn extract_task_id(msg: &Message) -> Option<String> {
    if let Some(tid) = msg.meta.get("task_id") {
        if let Some(s) = tid.as_str() {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        } else if !tid.is_null() {
            let s = match tid {
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
                other => other.to_string(),
            };
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    task_id_re()
        .captures(&msg.content)
        .map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .unwrap_or(None)
}

pub(crate) fn check_task_state(anima_dir: &Path, task_id: &str) -> String {
    let task = crate::rt::board::queue::TaskQueueManager::new(anima_dir, true)
        .ok()
        .and_then(|manager| manager.get_task_by_id(task_id).ok().flatten());
    let Some(task) = task else {
        return "missing".into();
    };
    match task.status.as_str() {
        "done" => "completed".into(),
        "cancelled" => "terminal".into(),
        "in_progress" => "processing".into(),
        _ => "pending".into(),
    }
}

pub(crate) fn build_reply_instruction(config: &Config, m: &Message) -> String {
    match m.source.as_str() {
        "slack" => {
            if m.intent == "observe" {
                return format!("  [{}]", t("slack.observe_only_hint", &[]));
            }
            if config.slack_auto_response() {
                return "  [auto_reply: Slack返信は自動送信されます。animaworks-tool slack sendを実行する必要はありません]".into();
            }
            let mention = if m.external_user_id.is_empty() {
                String::new()
            } else {
                format!("<@{}> ", m.external_user_id)
            };
            let thread_id = if !m.external_thread_ts.is_empty() {
                m.external_thread_ts.as_str()
            } else {
                m.source_message_id.as_str()
            };
            let mut cmd = format!(
                "animaworks-tool slack send {} '{mention}{{返信内容}}'",
                m.external_channel_id
            );
            if !thread_id.is_empty() {
                cmd.push_str(&format!(" --thread {thread_id}"));
            }
            format!("  [reply_instruction: {cmd}]")
        }
        "discord" => {
            if config.discord_auto_response() {
                return format!(
                    "  [auto_reply: {}]",
                    t("discord.auto_reply_instruction", &[])
                );
            }
            let mention = if m.external_user_id.is_empty() {
                String::new()
            } else {
                format!("<@{}> ", m.external_user_id)
            };
            let placeholder = t("inbox.reply_placeholder", &[]);
            let parts = [
                "use tool discord_channel_post with".to_string(),
                format!("channel_id=\"{}\"", m.external_channel_id),
                format!("text=\"{mention}{placeholder}\""),
            ];
            format!("  [reply_instruction: {}]", parts.join(", "))
        }
        "chatwork" => format!(
            "  [reply_instruction: animaworks-tool chatwork send {} '{{返信内容}}']",
            m.external_channel_id
        ),
        _ => String::new(),
    }
}

fn is_deferrable_inbox_message(msg: &Message) -> bool {
    if !(msg.source == "system" || msg.source == "anima") || msg.intent == "question" {
        return false;
    }
    for key in ["event", "urgent", "deadline"] {
        if msg.meta.contains_key(key) {
            return false;
        }
    }
    if urgent_re().is_match(&msg.content) {
        return false;
    }
    msg.source == "system" || msg.intent == "report"
}

fn report_key(msg: &Message) -> Option<(String, String)> {
    if msg.source != "anima" || msg.intent != "report" {
        return None;
    }
    let ref_value = msg
        .meta
        .get("report_task")
        .and_then(|v| v.as_str())
        .or_else(|| msg.meta.get("task_id").and_then(|v| v.as_str()))
        .map(|s| s.to_string())
        .or_else(|| {
            if msg.thread_id.is_empty() {
                None
            } else {
                Some(msg.thread_id.clone())
            }
        });
    let ref_value = ref_value?;
    if !msg.attachments.is_empty() {
        return None;
    }
    if !is_deferrable_inbox_message(msg) {
        return None;
    }
    Some((msg.from_person.clone(), ref_value))
}

fn message_wait_hint(anima_dir: &Path, messages: &[Message]) -> String {
    let mut threads: Vec<(String, Vec<String>)> = Vec::new();
    for message in messages {
        if message.kind == "ack" || message.source != "anima" {
            continue;
        }
        let entry = if let Some(pos) = threads.iter().position(|(s, _)| s == &message.from_person) {
            pos
        } else {
            threads.push((message.from_person.clone(), Vec::new()));
            threads.len() - 1
        };
        for key in [&message.reply_to, &message.thread_id] {
            if !key.is_empty() {
                let ref_key = format!("thread:{key}");
                if !threads[entry].1.contains(&ref_key) {
                    threads[entry].1.push(ref_key);
                }
            }
        }
    }
    if threads.is_empty() {
        return String::new();
    }
    let anima_name = anima_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let mut refs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (sender, keys) in &threads {
        refs.insert(sender.clone());
        for key in keys {
            refs.insert(key.clone());
        }
    }
    let store = TaskStore::new(anima_dir);
    let rows = store.wait_candidates("message", &refs, Some(anima_name));
    let mut exact: Vec<String> = Vec::new();
    for row in &rows {
        if let Some(r) = &row.ref_key
            && r.starts_with("thread:")
            && !exact.contains(r)
        {
            exact.push(r.clone());
        }
    }
    let mut lines: Vec<String> = Vec::new();
    if !exact.is_empty() {
        let items: Vec<PyJson> = rows
            .iter()
            .filter(|row| {
                row.ref_key
                    .as_deref()
                    .map(|r| exact.iter().any(|e| e == r))
                    .unwrap_or(false)
            })
            .map(|row| {
                PyJson::Array(vec![
                    PyJson::Str(row.task_id.clone()),
                    PyJson::Str(row.ref_key.clone().unwrap_or_default()),
                    PyJson::Str(row.summary.clone().unwrap_or_default()),
                ])
            })
            .collect();
        let items_json = PyJson::Array(items).dump();
        lines.push(t("task_wait.inbox_matches", &[("items", &items_json)]));
    }
    let mut counts: Vec<(String, i64)> = Vec::new();
    for row in &rows {
        let Some(sender) = row.ref_key.as_ref() else {
            continue;
        };
        let Some((_, keys)) = threads.iter().find(|(s, _)| s == sender) else {
            continue;
        };
        let disjoint = keys.iter().all(|k| !exact.contains(k));
        if disjoint {
            if let Some(entry) = counts.iter_mut().find(|(s, _)| s == sender) {
                entry.1 += 1;
            } else {
                counts.push((sender.clone(), 1));
            }
        }
    }
    if !counts.is_empty() {
        let counts_json = PyJson::Object(
            counts
                .into_iter()
                .map(|(k, v)| (k, PyJson::Int(v)))
                .collect(),
        )
        .dump();
        lines.push(t("task_wait.sender_counts", &[("counts", &counts_json)]));
    }
    lines.join("\n")
}

/// Build the inbox user prompt and report presented/delegation messages.
pub fn inbox_prompt(env: &Env<'_>, messages: &[Message]) -> anyhow::Result<InboxPrompt> {
    inbox_prompt_with_counts(env, messages, &HashMap::new())
}

/// v1 `process_inbox_message` prompt rendering with retry counters keyed by message id.
/// v1 counts by inbox file name; the lane maps file names to message ids because the lane
/// passes the same `Message` slice to this helper.
pub fn inbox_prompt_with_counts(
    env: &Env<'_>,
    messages: &[Message],
    retry_counts: &HashMap<String, usize>,
) -> anyhow::Result<InboxPrompt> {
    inbox_prompt_with_counts_and_hint(env, messages, retry_counts, None)
}

/// Same as [`inbox_prompt_with_counts`] but with a distinct message slice for the pending-task
/// wait hint (v1 `_message_wait_hint(anima_dir, messages)` uses the post-overflow slice).
pub(crate) fn inbox_prompt_with_counts_and_hint(
    env: &Env<'_>,
    messages: &[Message],
    retry_counts: &HashMap<String, usize>,
    hint_messages: Option<&[Message]>,
) -> anyhow::Result<InboxPrompt> {
    let config = Config::load(env.data_dir);
    let anima_name = env
        .anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    // Delegation split and framework-level handling.
    let mut delegation_items: Vec<DelegationItem> = Vec::new();
    let mut unresolved_indices: Vec<usize> = Vec::new();
    let mut non_delegation_indices: Vec<usize> = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        if msg.intent == "delegation"
            && let Some(task_id) = extract_task_id(msg)
        {
            let state = check_task_state(env.anima_dir, &task_id);
            let unresolved = state == "missing";
            delegation_items.push(DelegationItem {
                message_id: msg.id.clone(),
                task_id,
                state: state.clone(),
                unresolved,
            });
            if unresolved {
                unresolved_indices.push(idx);
            }
            continue;
        }
        non_delegation_indices.push(idx);
    }
    let mut active_indices = non_delegation_indices;
    active_indices.extend(unresolved_indices);

    // Defer self task completion notices while external inbox is present.
    let has_external = active_indices
        .iter()
        .any(|&i| matches!(messages[i].source.as_str(), "slack" | "chatwork"));
    let deferred: Vec<usize> = active_indices
        .iter()
        .copied()
        .filter(|&i| is_self_task_completion_notice(&messages[i], anima_name))
        .collect();
    if has_external && !deferred.is_empty() && deferred.len() < active_indices.len() {
        active_indices.retain(|i| !deferred.contains(i));
    }

    let mut lines: Vec<String> = Vec::new();
    let mut last_report: Option<(String, String)> = None;
    let mut last_content: Option<String> = None;
    for &idx in &active_indices {
        let message = &messages[idx];
        let origin = source_to_origin(&message.source);
        let sender = if message.external_user_id.is_empty() {
            None
        } else {
            Some(message.external_user_id.as_str())
        };
        let truncated = message_body(&message.content);
        let body = wrap_inbox_message(env.data_dir, &truncated, &message.source, origin, sender);
        let count = retry_counts.get(&message.id).copied().unwrap_or(1);
        let key = if count == 1 {
            report_key(message)
        } else {
            None
        };
        if key.is_some() && key == last_report {
            if last_content.as_deref() != Some(message.content.as_str()) {
                if let Some(last) = lines.last_mut() {
                    last.push_str(&format!("\n  ↳ {body}"));
                }
                last_content = Some(message.content.clone());
            }
            continue;
        }
        last_report = key;
        last_content = Some(message.content.clone());
        let prefix = if count >= 2 {
            t(
                "anima.unread_prefix",
                &[
                    ("from_person", &message.from_person),
                    ("count", &count.to_string()),
                ],
            )
        } else {
            format!("- {}: ", message.from_person)
        };
        let mut line = format!("{prefix}{body}");
        if matches!(message.source.as_str(), "slack" | "chatwork" | "discord")
            && !message.external_channel_id.is_empty()
        {
            let instruction = build_reply_instruction(&config, message);
            if !instruction.is_empty() {
                line.push('\n');
                line.push_str(&instruction);
            }
        }
        lines.push(line);
    }
    let anima_name = env
        .anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    lines.extend(crate::rt::goals::goal_reminder_lines(
        env.data_dir,
        anima_name,
        env.now,
    ));

    let summary = lines.join("\n");
    let mut prompt_parts: Vec<String> = Vec::new();
    if let Some(rendered) = prompt("unread_messages", &[("summary", &summary)]) {
        prompt_parts.push(rendered);
    }
    let presented: Vec<&Message> = active_indices.iter().map(|&i| &messages[i]).collect();
    let proposed_hint: Vec<Message>;
    let hint_slice: &[Message] = match hint_messages {
        Some(slice) => slice,
        None => {
            proposed_hint = presented.iter().map(|m| (*m).clone()).collect();
            &proposed_hint
        }
    };
    let hint = message_wait_hint(env.anima_dir, hint_slice);
    if !hint.is_empty() {
        prompt_parts.push(hint);
    }
    let joined = prompt_parts.join("\n\n");
    let final_prompt = prompt("inbox_message", &[("messages", &joined)])
        .ok_or_else(|| anyhow::anyhow!("missing inbox_message prompt"))?;
    Ok(InboxPrompt {
        prompt: final_prompt,
        presented_ids: presented.iter().map(|m| m.id.clone()).collect(),
        delegation_items,
    })
}

#[cfg(test)]
mod body_tests {
    use super::*;

    #[test]
    fn a_long_message_arrives_whole_and_a_cut_one_says_so() {
        let long = "あ".repeat(MSG_BODY_BUDGET);
        assert_eq!(message_body(&long), long);
        let cut = message_body(&format!("{long}い"));
        assert!(cut.starts_with(&long) && !cut.contains('い'));
        assert!(cut.ends_with("[truncated: first 20000 of 20001 characters]"));
    }
}
