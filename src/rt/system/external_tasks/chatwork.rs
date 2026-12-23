//! Chatwork external tasks collector ported from v1 `sources/chatwork.py`.
use super::http::send;
use super::{
    ExternalTask, SourceError, SourceResult, TaskSource, decimal_micros, epoch_micros_iso,
};
use crate::rt::comms::external::{ExternalEndpoints, env_value, resolve_env_style_credential};
use chrono::{DateTime, FixedOffset};
use regex::Regex;
use rusqlite::{Connection, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const TASK_PRIORITY: i64 = 85;
const MENTION_PRIORITY: i64 = 80;
const LOOKBACK_DAYS: i64 = 7;
const TITLE_BODY_MAX: usize = 80;
const MENTION_LIMIT: usize = 200;
const EPOCH_ISO: &str = "1970-01-01T00:00:00+00:00";
const TOKEN_KEY: &str = "CHATWORK_API_TOKEN__owner";

pub struct ChatworkSource {
    data_dir: PathBuf,
    env: BTreeMap<String, String>,
    base: String,
}

impl ChatworkSource {
    pub fn new(data_dir: &Path, env: &BTreeMap<String, String>) -> Self {
        let endpoints = ExternalEndpoints::from_env(env);
        Self {
            data_dir: data_dir.to_path_buf(),
            env: env.clone(),
            base: format!("{}/v2", endpoints.chatwork_base.trim_end_matches('/')),
        }
    }

    fn cache_dir(&self) -> PathBuf {
        if let Some(dir) = env_value(&self.env, "ANIMAWORKS_CHATWORK_CACHE_DIR") {
            return PathBuf::from(dir);
        }
        self.data_dir.join("cache").join("chatwork")
    }

    fn token(&self) -> SourceResult<String> {
        match resolve_env_style_credential(&self.data_dir, TOKEN_KEY, &self.env) {
            Some(token) if !token.is_empty() => Ok(token),
            _ => Err(SourceError::credential_missing(format!(
                "Chatwork owner token not registered. Register {TOKEN_KEY} in the vault."
            ))),
        }
    }

    fn get(&self, token: &str, path: &str) -> SourceResult<Option<Value>> {
        let url = format!("{}{}", self.base.trim_end_matches('/'), path);
        let mut attempts = 0;
        loop {
            attempts += 1;
            let response = send(
                "GET",
                &url,
                &[
                    ("X-ChatWorkToken", token.to_string()),
                    ("Accept", "application/json".to_string()),
                ],
                None,
            )
            .map_err(SourceError::collection_failed)?;
            if response.status == 429 && attempts <= 5 {
                let wait = response
                    .headers
                    .get("retry-after")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(60);
                std::thread::sleep(Duration::from_secs(wait.min(1)));
                continue;
            }
            if response.status == 204 {
                return Ok(None);
            }
            if !(200..300).contains(&response.status) {
                return Err(SourceError::collection_failed(format!(
                    "Chatwork GET {path} HTTP {}",
                    response.status
                )));
            }
            let text = response.body.trim();
            if text.is_empty() {
                return Ok(None);
            }
            let value: Value = serde_json::from_str(text).map_err(|e| {
                SourceError::collection_failed(format!("Chatwork JSON parse failed: {e}"))
            })?;
            return Ok(Some(value));
        }
    }

    fn me(&self, token: &str) -> SourceResult<Value> {
        Ok(self.get(token, "/me")?.unwrap_or(Value::Null))
    }

    fn open_tasks(&self, token: &str) -> SourceResult<Vec<ExternalTask>> {
        let raw = self.get(token, "/my/tasks?status=open")?;
        let items = match raw {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        };
        let mut result = Vec::new();
        for item in &items {
            let Some(task_id) = item.get("task_id") else {
                continue;
            };
            if task_id.is_null() {
                continue;
            }
            let room = item.get("room").cloned().unwrap_or(Value::Null);
            let room_id_value = room.get("room_id").cloned().unwrap_or(Value::Null);
            let room_id = value_text(&room_id_value);
            let room_name_raw = room
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let room_name = match room_name_raw {
                Some(name) => name.to_string(),
                None if !room_id.is_empty() => room_id.clone(),
                None => "?".to_string(),
            };
            let body_raw = item.get("body").and_then(Value::as_str).unwrap_or("");
            let body = preview_body(body_raw, false, true);
            let message_id = item
                .get("message_id")
                .map(value_text)
                .filter(|s| !s.is_empty())
                .unwrap_or_default();
            let source_url = chatwork_url(&room_id, &message_id);
            let iso_ts = task_timestamp(item);
            result.push(ExternalTask {
                id: format!("chatwork-task-{}", value_text(task_id)),
                title: format!("{room_name}: {body}"),
                status: "open".to_string(),
                source_type: "chatwork".to_string(),
                source_icon: "chatwork".to_string(),
                source_url,
                created_at: iso_ts.clone(),
                last_updated_at: iso_ts,
                priority: TASK_PRIORITY,
            });
        }
        Ok(result)
    }

    fn unreplied_mentions(
        &self,
        token: &str,
        now: DateTime<FixedOffset>,
    ) -> SourceResult<Vec<ExternalTask>> {
        let me = match self.me(token) {
            Ok(value) => value,
            Err(_) => return Ok(Vec::new()),
        };
        let my_account_id = me.get("account_id").map(value_text).unwrap_or_default();
        if my_account_id.is_empty() {
            return Ok(Vec::new());
        }
        let Some(db_path) = self.resolve_cache_db_path(token) else {
            return Ok(Vec::new());
        };
        let conn = Connection::open(&db_path).map_err(|e| {
            SourceError::collection_failed(format!("Chatwork cache open failed: {e}"))
        })?;
        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS rooms (
                room_id TEXT PRIMARY KEY, name TEXT, type TEXT, updated_at TEXT
            );
            CREATE TABLE IF NOT EXISTS messages (
                message_id TEXT, room_id TEXT, account_id TEXT, account_name TEXT,
                body TEXT, send_time INTEGER, send_time_jst TEXT,
                PRIMARY KEY (room_id, message_id)
            );",
        );
        let mentions = self.find_unreplied(&conn, &my_account_id, MENTION_LIMIT)?;
        let cutoff = now.timestamp() - LOOKBACK_DAYS * 86400;
        let mut result = Vec::new();
        for msg in mentions {
            if msg.send_time != 0 && msg.send_time < cutoff {
                continue;
            }
            if msg.room_id.is_empty() || msg.message_id.is_empty() {
                continue;
            }
            let room_name = msg.room_name.clone().unwrap_or_else(|| msg.room_id.clone());
            let body = preview_body(&msg.body, true, false);
            let iso_ts = if msg.send_time != 0 {
                epoch_micros_iso(msg.send_time, 0)
            } else {
                super::now_utc_python_iso()
            };
            result.push(ExternalTask {
                id: format!("chatwork-msg-{}-{}", msg.room_id, msg.message_id),
                title: format!("{room_name}: {body}"),
                status: "open".to_string(),
                source_type: "chatwork".to_string(),
                source_icon: "chatwork".to_string(),
                source_url: chatwork_url(&msg.room_id, &msg.message_id),
                created_at: iso_ts.clone(),
                last_updated_at: iso_ts,
                priority: MENTION_PRIORITY,
            });
        }
        Ok(result)
    }

    fn resolve_cache_db_path(&self, token: &str) -> Option<PathBuf> {
        let cache_dir = self.cache_dir();
        let _ = std::fs::create_dir_all(&cache_dir);
        let map_path = cache_dir.join("identity_map.json");
        let fingerprint = format!("{:x}", Sha256::digest(token.as_bytes()));
        let fingerprint = fingerprint[..16].to_string();
        let mut identity_map: BTreeMap<String, String> = BTreeMap::new();
        if map_path.exists() {
            let raw = std::fs::read_to_string(&map_path).ok()?;
            let value: Value = serde_json::from_str(&raw).ok()?;
            let Value::Object(map) = value else {
                return None;
            };
            for (k, v) in map {
                identity_map.insert(k, value_text(&v));
            }
        }
        let account_id = match identity_map.get(&fingerprint) {
            Some(id) => id.clone(),
            None => {
                // v1 calls client.me() a second time when the identity map has
                // no entry for this token; mirror that request exactly.
                let me = self.me(token).ok()?;
                let id = me.get("account_id").map(value_text).unwrap_or_default();
                if id.is_empty() {
                    return None;
                }
                identity_map.insert(fingerprint, id.clone());
                if let Ok(text) = serde_json::to_string_pretty(&identity_map) {
                    let _ = std::fs::write(&map_path, text);
                }
                id
            }
        };
        Some(cache_dir.join(account_id).join("messages.db"))
    }

    fn find_mentions(
        &self,
        conn: &Connection,
        my_account_id: &str,
        limit: usize,
    ) -> SourceResult<Vec<ChatworkMessage>> {
        let mut results: Vec<ChatworkMessage> = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let pattern = format!("%[To:{my_account_id}]%");
        let mut stmt = conn
            .prepare(
                "SELECT m.message_id, m.room_id, m.account_id, m.account_name,
                        m.body, m.send_time, r.name as room_name
                 FROM messages m LEFT JOIN rooms r ON m.room_id = r.room_id
                 WHERE m.body LIKE ? AND m.account_id != ?
                   AND m.body NOT LIKE '%[toall]%'
                 ORDER BY m.send_time DESC LIMIT ?",
            )
            .map_err(|e| {
                SourceError::collection_failed(format!("Chatwork cache query failed: {e}"))
            })?;
        let rows = stmt
            .query_map(
                params![pattern, my_account_id, limit as i64],
                row_to_message,
            )
            .map_err(|e| {
                SourceError::collection_failed(format!("Chatwork cache query failed: {e}"))
            })?;
        for row in rows {
            let msg = row.map_err(|e| {
                SourceError::collection_failed(format!("Chatwork cache row failed: {e}"))
            })?;
            let key = (msg.room_id.clone(), msg.message_id.clone());
            if seen.insert(key) {
                results.push(msg);
            }
        }
        let mut room_stmt = conn
            .prepare("SELECT room_id FROM rooms WHERE type = 'direct'")
            .map_err(|e| {
                SourceError::collection_failed(format!("Chatwork cache query failed: {e}"))
            })?;
        let room_ids: Vec<String> = room_stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| {
                SourceError::collection_failed(format!("Chatwork cache query failed: {e}"))
            })?
            .filter_map(Result::ok)
            .collect();
        if !room_ids.is_empty() {
            let placeholders = room_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let query2 = format!(
                "SELECT m.message_id, m.room_id, m.account_id, m.account_name,
                        m.body, m.send_time, r.name as room_name
                 FROM messages m LEFT JOIN rooms r ON m.room_id = r.room_id
                 WHERE m.room_id IN ({placeholders}) AND m.account_id != ?
                 ORDER BY m.send_time DESC LIMIT ?"
            );
            let mut params_vec: Vec<rusqlite::types::Value> = room_ids
                .iter()
                .map(|id| rusqlite::types::Value::Text(id.clone()))
                .collect();
            params_vec.push(rusqlite::types::Value::Text(my_account_id.to_string()));
            params_vec.push(rusqlite::types::Value::Integer(limit as i64));
            let mut stmt2 = conn.prepare(&query2).map_err(|e| {
                SourceError::collection_failed(format!("Chatwork cache query failed: {e}"))
            })?;
            let rows2 = stmt2
                .query_map(
                    rusqlite::params_from_iter(params_vec.iter()),
                    row_to_message,
                )
                .map_err(|e| {
                    SourceError::collection_failed(format!("Chatwork cache query failed: {e}"))
                })?;
            for row in rows2 {
                let msg = row.map_err(|e| {
                    SourceError::collection_failed(format!("Chatwork cache row failed: {e}"))
                })?;
                let key = (msg.room_id.clone(), msg.message_id.clone());
                if seen.insert(key) {
                    results.push(msg);
                }
            }
        }
        results.sort_by_key(|msg| std::cmp::Reverse(msg.send_time));
        results.truncate(limit);
        Ok(results)
    }

    fn find_unreplied(
        &self,
        conn: &Connection,
        my_account_id: &str,
        limit: usize,
    ) -> SourceResult<Vec<ChatworkMessage>> {
        let mentions = self.find_mentions(conn, my_account_id, limit)?;
        let mut unreplied = Vec::new();
        for msg in mentions {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM messages
                     WHERE room_id = ? AND account_id = ? AND send_time > ?",
                    params![msg.room_id, my_account_id, msg.send_time],
                    |row| row.get(0),
                )
                .map_err(|e| {
                    SourceError::collection_failed(format!("Chatwork cache query failed: {e}"))
                })?;
            if count == 0 {
                unreplied.push(msg);
            }
        }
        Ok(unreplied)
    }
}

impl TaskSource for ChatworkSource {
    fn collect(&self, now: DateTime<FixedOffset>) -> SourceResult<Vec<ExternalTask>> {
        let token = self.token()?;
        let mut tasks = self.open_tasks(&token)?;
        tasks.extend(self.unreplied_mentions(&token, now)?);
        Ok(tasks)
    }
}

#[derive(Debug, Clone)]
struct ChatworkMessage {
    message_id: String,
    room_id: String,
    body: String,
    send_time: i64,
    room_name: Option<String>,
}

fn redact_body(text: &str) -> String {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(パスワード[^a-z0-9]{0,15})[a-z]{4}[0-9]{5}").expect("valid regex")
    });
    re.replace_all(text, "${1}********").into_owned()
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChatworkMessage> {
    let body: String = row.get::<_, Option<String>>(4)?.unwrap_or_default();
    Ok(ChatworkMessage {
        message_id: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
        room_id: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        body: redact_body(&body),
        send_time: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
        room_name: row.get(6)?,
    })
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        other => other.to_string(),
    }
}

fn chatwork_url(room_id: &str, message_id: &str) -> Option<String> {
    if room_id.is_empty() {
        return None;
    }
    if !message_id.is_empty() {
        Some(format!(
            "https://www.chatwork.com/#!rid{room_id}-{message_id}"
        ))
    } else {
        Some(format!("https://www.chatwork.com/#!rid{room_id}"))
    }
}

fn task_timestamp(item: &Value) -> String {
    for key in ["limit_time", "created", "created_at", "date", "send_time"] {
        let Some(raw) = item.get(key) else {
            continue;
        };
        match raw {
            Value::Null => continue,
            Value::String(s) if s.is_empty() || s == "0" => continue,
            Value::Number(n) if n.as_f64() == Some(0.0) => continue,
            Value::Number(n) => {
                if let Some((secs, micros)) = decimal_micros(&n.to_string()) {
                    return epoch_micros_iso(secs, micros);
                }
            }
            Value::String(s) => {
                if let Some((secs, micros)) = decimal_micros(s) {
                    return epoch_micros_iso(secs, micros);
                }
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
            _ => {}
        }
    }
    EPOCH_ISO.to_string()
}

fn unix_to_iso(ts: f64) -> String {
    if let Some((secs, micros)) = decimal_micros(&format!("{ts}")) {
        epoch_micros_iso(secs, micros)
    } else {
        EPOCH_ISO.to_string()
    }
}

fn preview_body(body: &str, strip_to_tags: bool, strip_bracket_tags: bool) -> String {
    static TO_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static BRACKET_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let to_re = TO_RE.get_or_init(|| Regex::new(r"\[To:\d+\][^\n]*\n?").expect("valid regex"));
    let bracket_re = BRACKET_RE.get_or_init(|| Regex::new(r"\[.*?\]").expect("valid regex"));
    let mut text = body.to_string();
    if strip_to_tags {
        text = to_re.replace_all(&text, "").into_owned();
    }
    if strip_bracket_tags {
        text = bracket_re.replace_all(&text, "").into_owned();
    }
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return "(no text)".to_string();
    }
    if cleaned.chars().count() > TITLE_BODY_MAX {
        cleaned.chars().take(TITLE_BODY_MAX).collect()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_and_redaction_match_v1() {
        assert_eq!(
            preview_body("[To:1] hi\nnext [info]", true, false),
            "next [info]"
        );
        assert_eq!(preview_body("[info] hello", false, true), "hello");
        assert_eq!(redact_body("パスワード: abcd12345"), "パスワード: ********");
    }
}
