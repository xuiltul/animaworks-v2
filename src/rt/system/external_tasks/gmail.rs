//! Gmail external tasks collector ported from v1 `sources/gmail.py` plus the
//! non-interactive Google OAuth token load/refresh path.
use super::http::{encode_pairs, send};
use super::{ExternalTask, SourceError, SourceResult, TaskSource, python_isoformat};
use crate::rt::comms::external::{env_value, get_credential};
use crate::rt::config::Config;
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const PRIORITY: i64 = 70;
const MAX_RESULTS: &str = "20";
const QUERY: &str = "is:unread in:inbox newer_than:7d";
const DEFAULT_GMAIL_BASE: &str = "https://gmail.googleapis.com";
const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REFRESH_THRESHOLD_SECS: i64 = 225;
const GMAIL_SCOPES: [&str; 3] = [
    "https://www.googleapis.com/auth/gmail.readonly",
    "https://www.googleapis.com/auth/gmail.compose",
    "https://www.googleapis.com/auth/gmail.modify",
];

pub struct GmailSource {
    config: Config,
    data_dir: PathBuf,
    env: BTreeMap<String, String>,
    base: String,
    token_path: PathBuf,
    mcp_token_path: PathBuf,
    credentials_path: PathBuf,
}

impl GmailSource {
    pub fn new(config: &Config, data_dir: &Path, env: &BTreeMap<String, String>) -> Self {
        let base = env_value(env, "ANIMAWORKS_GMAIL_BASE_URL")
            .unwrap_or_else(|| DEFAULT_GMAIL_BASE.to_string())
            .trim()
            .trim_end_matches('/')
            .to_string();
        let home = env_value(env, "HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()));
        let token_path = env_value(env, "ANIMAWORKS_GMAIL_TOKEN_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                home.join(".animaworks")
                    .join("credentials")
                    .join("gmail")
                    .join("token.json")
            });
        let mcp_token_path = env_value(env, "ANIMAWORKS_GMAIL_MCP_TOKEN_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                home.join(".mcp-cache")
                    .join("workspace-mcp")
                    .join("token.json")
            });
        let credentials_path = env_value(env, "ANIMAWORKS_GMAIL_CREDENTIALS_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                home.join(".animaworks")
                    .join("credentials")
                    .join("gmail")
                    .join("credentials.json")
            });
        Self {
            config: config.clone(),
            data_dir: data_dir.to_path_buf(),
            env: env.clone(),
            base,
            token_path,
            mcp_token_path,
            credentials_path,
        }
    }

    fn client_credential(&self, key_name: &str, env_var: &str) -> Option<String> {
        get_credential(
            &self.data_dir,
            &self.config,
            "gmail",
            "gmail",
            key_name,
            env_var,
            &self.env,
        )
        .ok()
        .filter(|value| !value.is_empty())
    }

    fn load_credentials(&self) -> SourceResult<Credentials> {
        let client_id = self.client_credential("client_id", "GMAIL_CLIENT_ID");
        let client_secret = self.client_credential("client_secret", "GMAIL_CLIENT_SECRET");

        // 1) MCP-GSuite token wins when present and parseable.
        if self.mcp_token_path.exists()
            && let Ok(raw) = std::fs::read_to_string(&self.mcp_token_path)
            && let Ok(value) = serde_json::from_str::<Value>(&raw)
            && let Value::Object(map) = value
        {
            let access = map
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::to_string);
            let refresh = map
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(str::to_string);
            let token_uri = map
                .get("token_uri")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_TOKEN_URL)
                .to_string();
            let token_client_id = map
                .get("client_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| client_id.clone());
            let token_client_secret = map
                .get("client_secret")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| client_secret.clone());
            // MCP credentials have no expiry: a non-None token is valid.
            if access.is_some() {
                return Ok(Credentials {
                    token: access,
                    refresh_token: refresh,
                    token_uri,
                    client_id: token_client_id,
                    client_secret: token_client_secret,
                    scopes: Vec::new(),
                    expiry: None,
                    expired: false,
                    source: CredentialSource::Mcp,
                });
            }
            if let (Some(refresh), Some(id), Some(secret)) =
                (refresh, token_client_id, token_client_secret)
            {
                return Ok(Credentials {
                    token: None,
                    refresh_token: Some(refresh),
                    token_uri,
                    client_id: Some(id),
                    client_secret: Some(secret),
                    scopes: Vec::new(),
                    expiry: None,
                    expired: true,
                    source: CredentialSource::Mcp,
                });
            }
        }

        // 2) Saved authorized-user token.
        if self.token_path.exists() {
            let raw = std::fs::read_to_string(&self.token_path)
                .map_err(|e| SourceError::credential_missing(format!("read Gmail token: {e}")))?;
            let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
                SourceError::credential_missing(format!("invalid Gmail token: {e}"))
            })?;
            let Value::Object(map) = parsed else {
                return Err(SourceError::credential_missing(
                    "Gmail token must be a JSON object",
                ));
            };
            for required in ["refresh_token", "client_id", "client_secret"] {
                if !map.contains_key(required) {
                    return Err(SourceError::credential_missing(format!(
                        "Authorized user info missing field {required}"
                    )));
                }
            }
            let token = map.get("token").and_then(Value::as_str).map(str::to_string);
            let refresh = map
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(str::to_string);
            let cid = map
                .get("client_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let secret = map
                .get("client_secret")
                .and_then(Value::as_str)
                .map(str::to_string);
            let expiry = match map.get("expiry").and_then(Value::as_str) {
                Some(text) if !text.is_empty() => {
                    let trimmed = text.trim_end_matches('Z');
                    let base = trimmed.split('.').next().unwrap_or(trimmed);
                    let naive =
                        NaiveDateTime::parse_from_str(base, "%Y-%m-%dT%H:%M:%S").map_err(|e| {
                            SourceError::credential_missing(format!(
                                "invalid Gmail token expiry: {e}"
                            ))
                        })?;
                    Some(naive.and_utc())
                }
                _ => Some(Utc::now() - chrono::Duration::seconds(REFRESH_THRESHOLD_SECS)),
            };
            let scopes = saved_token_scopes(&map);
            let expiry_dt = expiry;
            let expired = match expiry_dt {
                None => false,
                Some(exp) => Utc::now() >= exp - chrono::Duration::seconds(REFRESH_THRESHOLD_SECS),
            };
            return Ok(Credentials {
                token,
                refresh_token: refresh,
                token_uri: DEFAULT_TOKEN_URL.to_string(),
                client_id: cid,
                client_secret: secret,
                scopes,
                expiry: expiry_dt,
                expired,
                source: CredentialSource::Saved,
            });
        }

        Ok(Credentials {
            token: None,
            refresh_token: None,
            token_uri: DEFAULT_TOKEN_URL.to_string(),
            client_id,
            client_secret,
            scopes: Vec::new(),
            expiry: None,
            expired: true,
            source: CredentialSource::Missing,
        })
    }

    fn valid_token(&self) -> SourceResult<String> {
        let mut creds = self.load_credentials()?;
        let token_valid = creds.token.as_deref().is_some() && !creds.expired;
        if token_valid {
            return Ok(creds.token.unwrap_or_default());
        }
        let refresh_token = creds
            .refresh_token
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if creds.expired && refresh_token.is_some() {
            let refresh_token = refresh_token.unwrap_or_default();
            let client_id = creds.client_id.clone().unwrap_or_default();
            let client_secret = creds.client_secret.clone().unwrap_or_default();
            let mut pairs: Vec<(&str, &str)> = vec![
                ("grant_type", "refresh_token"),
                ("client_id", client_id.as_str()),
                ("client_secret", client_secret.as_str()),
                ("refresh_token", refresh_token.as_str()),
            ];
            let scope_joined = creds.scopes.join(" ");
            if !creds.scopes.is_empty() {
                pairs.push(("scope", scope_joined.as_str()));
            }
            let token_url = env_value(&self.env, "ANIMAWORKS_GOOGLE_TOKEN_URL")
                .unwrap_or_else(|| creds.token_uri.clone());
            let body = encode_pairs(&pairs);
            let response = send(
                "POST",
                &token_url,
                &[(
                    "Content-Type",
                    "application/x-www-form-urlencoded".to_string(),
                )],
                Some(&body),
            )
            .map_err(SourceError::collection_failed)?;
            if response.status != 200 {
                return Err(SourceError::collection_failed(format!(
                    "Google token refresh HTTP {}",
                    response.status
                )));
            }
            let value: Value = serde_json::from_str(&response.body)
                .map_err(|e| SourceError::collection_failed(format!("token refresh JSON: {e}")))?;
            let Some(access_token) = value.get("access_token").and_then(Value::as_str) else {
                return Err(SourceError::collection_failed(
                    "Google token refresh returned no access_token",
                ));
            };
            creds.token = Some(access_token.to_string());
            if let Some(new_refresh) = value.get("refresh_token").and_then(Value::as_str) {
                creds.refresh_token = Some(new_refresh.to_string());
            }
            if let Some(expires_in) = value.get("expires_in") {
                let secs = expires_in
                    .as_i64()
                    .or_else(|| expires_in.as_str().and_then(|s| s.parse::<i64>().ok()));
                creds.expiry = secs.map(|s| Utc::now() + chrono::Duration::seconds(s));
            } else {
                creds.expiry = None;
            }
            creds.expired = false;
            self.persist_token(&creds);
            return Ok(access_token.to_string());
        }
        if creds.source == CredentialSource::Missing {
            return Err(SourceError::credential_missing(
                self.missing_credentials_message(),
            ));
        }
        if self.credentials_path.exists()
            || (creds.client_id.is_some() && creds.client_secret.is_some())
        {
            return Err(SourceError::collection_failed(
                "Google OAuth requires interactive re-authorization",
            ));
        }
        Err(SourceError::credential_missing(
            self.missing_credentials_message(),
        ))
    }

    fn missing_credentials_message(&self) -> String {
        format!(
            "No OAuth credentials found. Place credentials.json or set GMAIL_CLIENT_ID / GMAIL_CLIENT_SECRET. (credentials_path={}, credentials_dir={})",
            self.credentials_path.display(),
            self.credentials_path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        )
    }

    fn persist_token(&self, creds: &Credentials) {
        let mut map = Map::new();
        if let Some(token) = &creds.token {
            map.insert("token".into(), Value::String(token.clone()));
        }
        if let Some(refresh) = &creds.refresh_token {
            map.insert("refresh_token".into(), Value::String(refresh.clone()));
        }
        map.insert("token_uri".into(), Value::String(creds.token_uri.clone()));
        if let Some(id) = &creds.client_id {
            map.insert("client_id".into(), Value::String(id.clone()));
        }
        if let Some(secret) = &creds.client_secret {
            map.insert("client_secret".into(), Value::String(secret.clone()));
        }
        map.insert(
            "scopes".into(),
            Value::Array(
                creds
                    .scopes
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect(),
            ),
        );
        map.insert(
            "universe_domain".into(),
            Value::String("googleapis.com".into()),
        );
        map.insert("account".into(), Value::String(String::new()));
        if let Some(expiry) = creds.expiry {
            map.insert("expiry".into(), Value::String(google_auth_expiry(&expiry)));
        }
        if let Some(parent) = self.token_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&self.token_path, Value::Object(map).to_string());
    }

    fn get_json(&self, token: &str, path_and_query: &str) -> Result<Option<Value>, String> {
        let url = format!("{}{}", self.base, path_and_query);
        let response = send(
            "GET",
            &url,
            &[
                ("Authorization", format!("Bearer {token}")),
                ("Accept", "application/json".to_string()),
            ],
            None,
        )?;
        if response.status != 200 {
            return Err(format!("Gmail HTTP {}", response.status));
        }
        let value: Value = serde_json::from_str(&response.body)
            .map_err(|e| format!("Gmail JSON parse failed: {e}"))?;
        Ok(Some(value))
    }

    fn fetch_emails(&self, token: &str) -> Vec<Email> {
        let query = encode_pairs(&[("q", QUERY), ("maxResults", MAX_RESULTS), ("alt", "json")]);
        let path = format!("/gmail/v1/users/me/messages?{query}");
        let list = match self.get_json(token, &path) {
            Ok(Some(value)) => value,
            _ => return Vec::new(),
        };
        let messages = match list.get("messages") {
            Some(Value::Array(items)) => items.clone(),
            _ => return Vec::new(),
        };
        if messages.is_empty() {
            return Vec::new();
        }
        let mut emails = Vec::new();
        for msg in messages {
            let Some(id_value) = msg.get("id") else {
                return Vec::new();
            };
            let id = value_text(id_value);
            if let Some(email) = self.get_email_details(token, &id) {
                emails.push(email);
            }
        }
        emails
    }

    fn get_email_details(&self, token: &str, message_id: &str) -> Option<Email> {
        let query = encode_pairs(&[
            ("format", "metadata"),
            ("metadataHeaders", "From"),
            ("metadataHeaders", "To"),
            ("metadataHeaders", "Subject"),
            ("metadataHeaders", "Date"),
            ("alt", "json"),
        ]);
        let path = format!("/gmail/v1/users/me/messages/{message_id}?{query}");
        let message = self.get_json(token, &path).ok()??;
        let message = message.as_object()?;
        let payload = message.get("payload")?.as_object()?;
        let headers = payload.get("headers")?.as_array()?;
        let mut header_map = std::collections::HashMap::new();
        for header in headers {
            let name = header.get("name")?.as_str()?;
            let value = header.get("value")?.as_str()?;
            header_map.insert(name.to_string(), value.to_string());
        }
        let id_value = message.get("id")?;
        let _thread_id = message.get("threadId")?;
        Some(Email {
            id: value_text(id_value),
            from_addr: header_map.get("From").cloned().unwrap_or_default(),
            subject: header_map.get("Subject").cloned().unwrap_or_default(),
            date: header_map.get("Date").cloned().unwrap_or_default(),
        })
    }
}

#[derive(Debug, Clone)]
struct Credentials {
    token: Option<String>,
    refresh_token: Option<String>,
    token_uri: String,
    client_id: Option<String>,
    client_secret: Option<String>,
    scopes: Vec<String>,
    expiry: Option<DateTime<Utc>>,
    expired: bool,
    source: CredentialSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CredentialSource {
    Mcp,
    Saved,
    Missing,
}

#[derive(Debug, Clone)]
struct Email {
    id: String,
    from_addr: String,
    subject: String,
    date: String,
}

fn saved_token_scopes(map: &Map<String, Value>) -> Vec<String> {
    match map.get("scopes") {
        Some(Value::String(s)) => {
            let scopes: Vec<String> = s.split_whitespace().map(str::to_string).collect();
            if scopes.is_empty() {
                GMAIL_SCOPES.iter().map(|s| s.to_string()).collect()
            } else {
                scopes
            }
        }
        Some(Value::Array(items)) if !items.is_empty() => {
            if items.iter().all(|item| item.is_string()) {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            } else {
                GMAIL_SCOPES.iter().map(|s| s.to_string()).collect()
            }
        }
        _ => GMAIL_SCOPES.iter().map(|s| s.to_string()).collect(),
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

impl TaskSource for GmailSource {
    fn collect(&self, _now: DateTime<FixedOffset>) -> SourceResult<Vec<ExternalTask>> {
        let has_token = self.token_path.exists() || self.mcp_token_path.exists();
        if !has_token {
            return Err(SourceError::credential_missing(
                "Gmail token not found (non-interactive; run OAuth once offline)",
            ));
        }
        // v1 `_fetch_emails` catches every exception from credential refresh
        // and the API call, returning an empty list on failure; only a missing
        // token file is surfaced as credential_missing.
        let Ok(token) = self.valid_token() else {
            return Ok(Vec::new());
        };
        let emails = self.fetch_emails(&token);
        Ok(emails
            .iter()
            .map(|email| email_to_task(email, Utc::now()))
            .collect())
    }
}

fn email_to_task(email: &Email, fallback_now: DateTime<Utc>) -> ExternalTask {
    let message_id = email.id.clone();
    let sender = short_sender(&email.from_addr);
    let title = if email.subject.is_empty() {
        format!("{sender}: (no subject)")
    } else {
        format!("{sender}: {}", email.subject)
    };
    let iso_ts = parse_email_date(&email.date, fallback_now);
    ExternalTask {
        id: format!("gmail-{message_id}"),
        title,
        status: "open".to_string(),
        source_type: "gmail".to_string(),
        source_icon: "gmail".to_string(),
        source_url: if message_id.is_empty() {
            None
        } else {
            Some(format!(
                "https://mail.google.com/mail/u/0/#inbox/{message_id}"
            ))
        },
        created_at: iso_ts.clone(),
        last_updated_at: iso_ts,
        priority: PRIORITY,
    }
}

fn short_sender(from_addr: &str) -> String {
    let text = from_addr.trim();
    if text.is_empty() {
        return "unknown".to_string();
    }
    if let Some((before, _after)) = text.split_once('<') {
        let name = before.trim().trim_matches('"');
        if !name.is_empty() {
            return name.to_string();
        }
    }
    text.to_string()
}

fn parse_email_date(date_header: &str, fallback_now: DateTime<Utc>) -> String {
    if date_header.is_empty() {
        return python_utc_iso(&fallback_now);
    }
    let trimmed = date_header.trim();
    let without_weekday = trimmed
        .split_once(',')
        .map(|(_, rest)| rest.trim())
        .unwrap_or(trimmed);
    let normalized = if let Some(prefix) = without_weekday
        .strip_suffix(" GMT")
        .or_else(|| without_weekday.strip_suffix(" UTC"))
        .or_else(|| without_weekday.strip_suffix(" UT"))
    {
        format!("{prefix} +0000")
    } else if let Some(prefix) = without_weekday.strip_suffix(" Z") {
        format!("{prefix} +0000")
    } else {
        without_weekday.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return python_isoformat(&dt.fixed_offset());
    }
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%d %b %Y %H:%M:%S %z") {
        return python_isoformat(&dt.fixed_offset());
    }
    for fmt in ["%d %b %Y %H:%M:%S", "%a, %d %b %Y %H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt)
            && let Some(dt) = FixedOffset::east_opt(0)
                .unwrap()
                .from_local_datetime(&naive)
                .single()
        {
            return python_isoformat(&dt);
        }
    }
    python_utc_iso(&fallback_now)
}
fn python_utc_iso(dt: &DateTime<Utc>) -> String {
    let local = dt.with_timezone(&FixedOffset::east_opt(0).unwrap());
    python_isoformat(&local)
}

/// google-auth `Credentials.to_json` expiry: the naive UTC `isoformat()` (microseconds only
/// when non-zero) plus `Z`. `from_authorized_user_info`, the Python Gmail CLI and
/// `load_credentials` above all parse it with `strptime(rstrip("Z").split(".")[0], ...)`.
fn google_auth_expiry(expiry: &DateTime<Utc>) -> String {
    let naive = expiry.naive_utc();
    if naive.and_utc().timestamp_subsec_micros() == 0 {
        format!("{}Z", naive.format("%Y-%m-%dT%H:%M:%S"))
    } else {
        format!("{}Z", naive.format("%Y-%m-%dT%H:%M:%S%.6f"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_expiry_uses_the_google_auth_format_and_reads_back() {
        let whole = DateTime::parse_from_rfc3339("2026-12-20T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(google_auth_expiry(&whole), "2026-12-20T10:00:00Z");
        let frac = DateTime::parse_from_rfc3339("2026-12-20T10:00:00.123456789Z")
            .unwrap()
            .with_timezone(&Utc);
        let text = google_auth_expiry(&frac);
        assert_eq!(text, "2026-12-20T10:00:00.123456Z");
        // The reader rule shared by google-auth and `load_credentials`.
        let base = text.trim_end_matches('Z').split('.').next().unwrap();
        assert!(NaiveDateTime::parse_from_str(base, "%Y-%m-%dT%H:%M:%S").is_ok());
    }

    #[test]
    fn sender_and_date_match_v1() {
        assert_eq!(short_sender(""), "unknown");
        assert_eq!(short_sender("Alice <alice@example.com>"), "Alice");
        assert_eq!(short_sender("\"Bob\" <b@example.com>"), "Bob");
        assert_eq!(short_sender("carol@example.com"), "carol@example.com");
        let dt = DateTime::parse_from_rfc2822("Fri, 18 Dec 2026 09:00:00 +0000").unwrap();
        let expected = python_isoformat(&dt.fixed_offset());
        assert_eq!(
            parse_email_date("Fri, 18 Dec 2026 09:00:00 +0000", Utc::now()),
            expected
        );
        // Python email.utils.parsedate_to_datetime accepts a wrong weekday.
        assert_eq!(
            parse_email_date("Mon, 18 Dec 2026 09:00:00 +0000", Utc::now()),
            expected
        );
    }
}
