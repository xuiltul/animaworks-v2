//! Slack external tasks collector ported from v1 `sources/slack.py` and the
//! Slack message-cache read path.
use super::http::{encode_pairs, send};
use super::{
    ExternalTask, SourceError, SourceResult, TaskSource, decimal_micros, epoch_micros_iso,
};
use crate::rt::comms::external::{ExternalEndpoints, env_value, get_credential};
use crate::rt::config::Config;
use chrono::{DateTime, FixedOffset};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PRIORITY: i64 = 80;
const LOOKBACK_DAYS: i64 = 7;
const TITLE_BODY_MAX: usize = 80;
const MENTION_LIMIT: usize = 200;

pub struct SlackSource {
    config: Config,
    data_dir: PathBuf,
    env: BTreeMap<String, String>,
    base: String,
}

impl SlackSource {
    pub fn new(config: &Config, data_dir: &Path, env: &BTreeMap<String, String>) -> Self {
        let endpoints = ExternalEndpoints::from_env(env);
        Self {
            config: config.clone(),
            data_dir: data_dir.to_path_buf(),
            env: env.clone(),
            base: endpoints.slack_base,
        }
    }

    fn cache_dir(&self) -> PathBuf {
        if let Some(dir) = env_value(&self.env, "ANIMAWORKS_SLACK_CACHE_DIR") {
            return PathBuf::from(dir);
        }
        self.data_dir.join("cache").join("slack")
    }

    fn token(&self) -> SourceResult<String> {
        get_credential(
            &self.data_dir,
            &self.config,
            "slack",
            "slack",
            "api_key",
            "SLACK_BOT_TOKEN",
            &self.env,
        )
        .map_err(SourceError::credential_missing)
    }

    fn api_call(
        &self,
        token: &str,
        method: &str,
        params: &[(String, String)],
    ) -> SourceResult<Value> {
        let url = format!("{}/api/{method}", self.base.trim_end_matches('/'));
        let mut attempts = 0;
        loop {
            attempts += 1;
            let response = if params.is_empty() {
                send(
                    "POST",
                    &url,
                    &[
                        ("Authorization", format!("Bearer {token}")),
                        ("Content-Type", "application/json;charset=utf-8".to_string()),
                    ],
                    None,
                )
            } else {
                let form = encode_pairs(
                    &params
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect::<Vec<_>>(),
                );
                send(
                    "POST",
                    &url,
                    &[
                        ("Authorization", format!("Bearer {token}")),
                        (
                            "Content-Type",
                            "application/x-www-form-urlencoded".to_string(),
                        ),
                    ],
                    Some(&form),
                )
            }
            .map_err(SourceError::collection_failed)?;
            if response.status == 429 && attempts <= 5 {
                let wait = response
                    .headers
                    .get("retry-after")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(30);
                std::thread::sleep(Duration::from_secs(wait.min(1)));
                continue;
            }
            if response.status != 200 {
                return Err(SourceError::collection_failed(format!(
                    "Slack API {method} HTTP {}",
                    response.status
                )));
            }
            let value: Value = serde_json::from_str(&response.body).map_err(|e| {
                SourceError::collection_failed(format!("Slack JSON parse failed: {e}"))
            })?;
            if value.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(SourceError::collection_failed(format!(
                    "Slack API {method} returned error: {}",
                    value
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                )));
            }
            return Ok(value);
        }
    }

    fn auth_test(&self, token: &str) -> SourceResult<String> {
        let response = self.api_call(token, "auth.test", &[])?;
        let user_id = response
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if user_id.is_empty() {
            return Err(SourceError::collection_failed(
                "Slack auth_test did not return user_id",
            ));
        }
        Ok(user_id.to_string())
    }

    fn channel_name(&self, token: &str, channel_id: &str) -> String {
        let params = vec![("channel".to_string(), channel_id.to_string())];
        match self.api_call(token, "conversations.info", &params) {
            Ok(response) => {
                let ch = response.get("channel").cloned().unwrap_or(Value::Null);
                let name = ch.get("name").and_then(Value::as_str).unwrap_or("");
                if !name.is_empty() {
                    return name.to_string();
                }
                if ch.get("is_im").and_then(Value::as_bool) == Some(true) {
                    let other = ch.get("user").and_then(Value::as_str).unwrap_or("");
                    if !other.is_empty() {
                        return format!("DM:{}", self.resolve_user_name(token, other));
                    }
                }
                channel_id.to_string()
            }
            Err(_) => channel_id.to_string(),
        }
    }

    fn resolve_user_name(&self, token: &str, user_id: &str) -> String {
        let params = vec![("user".to_string(), user_id.to_string())];
        match self.api_call(token, "users.info", &params) {
            Ok(response) => {
                let user = response.get("user").cloned().unwrap_or(Value::Null);
                let display = user
                    .get("profile")
                    .and_then(|p| p.get("display_name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        user.get("real_name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| {
                        user.get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("");
                if display.is_empty() {
                    user_id.to_string()
                } else {
                    display.to_string()
                }
            }
            Err(_) => user_id.to_string(),
        }
    }

    fn open_cache(&self) -> SourceResult<Option<Connection>> {
        let cache_dir = self.cache_dir();
        let _ = std::fs::create_dir_all(&cache_dir);
        let db_path = cache_dir.join("messages.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| SourceError::collection_failed(format!("Slack cache open failed: {e}")))?;
        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS channels (
                channel_id TEXT PRIMARY KEY, name TEXT, type TEXT,
                is_member INTEGER DEFAULT 0, updated_at TEXT
            );
            CREATE TABLE IF NOT EXISTS users (
                user_id TEXT PRIMARY KEY, name TEXT, real_name TEXT,
                is_bot INTEGER DEFAULT 0, updated_at TEXT
            );
            CREATE TABLE IF NOT EXISTS messages (
                channel_id TEXT, ts TEXT, user_id TEXT, user_name TEXT,
                text TEXT, thread_ts TEXT, reply_count INTEGER DEFAULT 0,
                ts_epoch REAL, send_time_jst TEXT, PRIMARY KEY (channel_id, ts)
            );",
        );
        Ok(Some(conn))
    }

    fn find_mentions(
        &self,
        conn: &Connection,
        my_user_id: &str,
        limit: usize,
    ) -> SourceResult<Vec<SlackMessage>> {
        let mut results: Vec<SlackMessage> = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let pattern = format!("%<@{my_user_id}>%");
        let mut stmt = conn
            .prepare(
                "SELECT m.channel_id, m.ts, m.user_id, m.user_name, m.text, m.thread_ts,
                        m.reply_count, m.ts_epoch, m.send_time_jst, c.name as channel_name
                 FROM messages m LEFT JOIN channels c ON m.channel_id = c.channel_id
                 WHERE m.text LIKE ? AND m.user_id != ?
                 ORDER BY m.ts_epoch DESC LIMIT ?",
            )
            .map_err(|e| {
                SourceError::collection_failed(format!("Slack cache query failed: {e}"))
            })?;
        let rows = stmt
            .query_map(params![pattern, my_user_id, limit as i64], row_to_message)
            .map_err(|e| {
                SourceError::collection_failed(format!("Slack cache query failed: {e}"))
            })?;
        for row in rows {
            let msg = row.map_err(|e| {
                SourceError::collection_failed(format!("Slack cache row failed: {e}"))
            })?;
            let key = (msg.channel_id.clone(), msg.ts.clone());
            if seen.insert(key) {
                results.push(msg);
            }
        }
        let mut stmt2 = conn
            .prepare(
                "SELECT m.channel_id, m.ts, m.user_id, m.user_name, m.text, m.thread_ts,
                        m.reply_count, m.ts_epoch, m.send_time_jst, c.name as channel_name
                 FROM messages m LEFT JOIN channels c ON m.channel_id = c.channel_id
                 WHERE m.channel_id IN (SELECT channel_id FROM channels WHERE type='im')
                   AND m.user_id != ?
                 ORDER BY m.ts_epoch DESC LIMIT ?",
            )
            .map_err(|e| {
                SourceError::collection_failed(format!("Slack cache query failed: {e}"))
            })?;
        let rows2 = stmt2
            .query_map(params![my_user_id, limit as i64], row_to_message)
            .map_err(|e| {
                SourceError::collection_failed(format!("Slack cache query failed: {e}"))
            })?;
        for row in rows2 {
            let msg = row.map_err(|e| {
                SourceError::collection_failed(format!("Slack cache row failed: {e}"))
            })?;
            let key = (msg.channel_id.clone(), msg.ts.clone());
            if seen.insert(key) {
                results.push(msg);
            }
        }
        results.sort_by(|a, b| {
            b.ts_epoch
                .unwrap_or(0.0)
                .total_cmp(&a.ts_epoch.unwrap_or(0.0))
        });
        results.truncate(limit);
        Ok(results)
    }

    fn find_unreplied(
        &self,
        conn: &Connection,
        my_user_id: &str,
        limit: usize,
    ) -> SourceResult<Vec<SlackMessage>> {
        let mentions = self.find_mentions(conn, my_user_id, limit)?;
        let mut unreplied = Vec::new();
        for msg in mentions {
            let count: i64 = if msg.thread_ts.as_deref().is_some_and(|t| !t.is_empty()) {
                conn.query_row(
                    "SELECT COUNT(*) FROM messages
                     WHERE channel_id = ? AND thread_ts = ? AND user_id = ? AND ts_epoch > ?",
                    params![
                        msg.channel_id,
                        msg.thread_ts.as_deref().unwrap_or(""),
                        my_user_id,
                        msg.ts_epoch.unwrap_or(0.0)
                    ],
                    |row| row.get(0),
                )
                .map_err(|e| {
                    SourceError::collection_failed(format!("Slack cache query failed: {e}"))
                })?
            } else {
                conn.query_row(
                    "SELECT COUNT(*) FROM messages
                     WHERE channel_id = ? AND user_id = ? AND ts_epoch > ?",
                    params![msg.channel_id, my_user_id, msg.ts_epoch.unwrap_or(0.0)],
                    |row| row.get(0),
                )
                .map_err(|e| {
                    SourceError::collection_failed(format!("Slack cache query failed: {e}"))
                })?
            };
            if count == 0 {
                unreplied.push(msg);
            }
        }
        Ok(unreplied)
    }
}

#[derive(Debug, Clone)]
struct SlackMessage {
    channel_id: String,
    ts: String,
    user_id: String,
    text: String,
    thread_ts: Option<String>,
    ts_epoch: Option<f64>,
    channel_name: Option<String>,
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<SlackMessage> {
    Ok(SlackMessage {
        channel_id: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
        ts: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        user_id: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        text: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        thread_ts: row.get(5)?,
        ts_epoch: row.get(7)?,
        channel_name: row.get(9)?,
        // columns 3, 6, 8 are intentionally ignored
    })
}

impl TaskSource for SlackSource {
    fn collect(&self, now: DateTime<FixedOffset>) -> SourceResult<Vec<ExternalTask>> {
        let token = self.token()?;
        let my_user_id = self.auth_test(&token)?;
        let conn = self.open_cache()?;
        let Some(conn) = conn else {
            return Ok(Vec::new());
        };
        let mentions = self.find_unreplied(&conn, &my_user_id, MENTION_LIMIT)?;
        let cutoff = now.timestamp() as f64 - (LOOKBACK_DAYS * 86400) as f64;
        let mut tasks = Vec::new();
        for msg in mentions {
            if msg.user_id == my_user_id {
                continue;
            }
            let Some(epoch) = msg.ts_epoch.or_else(|| msg.ts.parse::<f64>().ok()) else {
                continue;
            };
            if epoch < cutoff {
                continue;
            }
            let channel_id = msg.channel_id.as_str();
            let ts = msg.ts.as_str();
            if channel_id.is_empty() || ts.is_empty() {
                continue;
            }
            let channel_name = match msg.channel_name.as_deref().filter(|s| !s.is_empty()) {
                Some(name) => name.to_string(),
                None => {
                    let fetched = self.channel_name(&token, channel_id);
                    if fetched.is_empty() {
                        channel_id.to_string()
                    } else {
                        fetched
                    }
                }
            };
            let body = preview_text(&msg.text, TITLE_BODY_MAX);
            let title = format!("#{channel_name}: {body}");
            let iso_ts = ts_to_iso(ts);
            let source_url = build_permalink(channel_id, ts);
            tasks.push(ExternalTask {
                id: format!("slack-{channel_id}-{ts}"),
                title,
                status: "open".to_string(),
                source_type: "slack".to_string(),
                source_icon: "slack".to_string(),
                source_url,
                created_at: iso_ts.clone(),
                last_updated_at: iso_ts,
                priority: PRIORITY,
            });
        }
        Ok(tasks)
    }
}

fn preview_text(text: &str, max_len: usize) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return "(no text)".to_string();
    }
    if cleaned.chars().count() > max_len {
        cleaned.chars().take(max_len).collect()
    } else {
        cleaned
    }
}

fn build_permalink(channel_id: &str, ts: &str) -> Option<String> {
    if channel_id.is_empty() || ts.is_empty() {
        return None;
    }
    let digits: String = ts.replace('.', "");
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(format!("https://slack.com/archives/{channel_id}/p{digits}"))
}

fn ts_to_iso(ts: &str) -> String {
    match decimal_micros(ts) {
        Some((secs, micros)) => epoch_micros_iso(secs, micros),
        None => super::now_utc_python_iso(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_match_v1_formats() {
        assert_eq!(preview_text("  a\n b  ", 80), "a b");
        assert_eq!(preview_text("", 80), "(no text)");
        assert_eq!(
            build_permalink("C1", "1700000000.000100"),
            Some("https://slack.com/archives/C1/p1700000000000100".to_string())
        );
        assert_eq!(build_permalink("C1", "abc"), None);
    }
}
