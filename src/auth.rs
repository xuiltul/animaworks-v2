//! v1 browser auth rules (`server/app.py` `auth_guard`, `server/localhost.py`,
//! `core/auth/manager.py`, `core/auth/models.py`) implemented read-only.
use chrono::{DateTime, FixedOffset, NaiveDateTime, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
};

const AUTH_USER_DEFAULT_ROLE: &str = "user";
const SESSION_TTL_DAYS_DEFAULT: i64 = 90;
pub const AUTH_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn default_auth_mode() -> String {
    "local_trust".to_string()
}

fn default_true() -> bool {
    true
}

fn default_role() -> String {
    AUTH_USER_DEFAULT_ROLE.to_string()
}

fn default_token_version() -> i64 {
    1
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AuthUser {
    pub username: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub bio: String,
    #[serde(default)]
    pub password_hash: Option<String>,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default)]
    pub created_at: Option<String>,
}

impl AuthUser {
    fn has_password(&self) -> bool {
        self.password_hash.as_deref().is_some_and(|v| !v.is_empty())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Session {
    pub username: String,
    #[serde(default)]
    pub created_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AuthConfig {
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    #[serde(default = "default_true")]
    pub trust_localhost: bool,
    #[serde(default)]
    pub owner: Option<AuthUser>,
    #[serde(default)]
    pub users: Vec<AuthUser>,
    #[serde(default = "default_token_version")]
    pub token_version: i64,
    #[serde(default)]
    pub sessions: IndexMap<String, Session>,
    #[serde(default)]
    pub secret_key: String,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            auth_mode: default_auth_mode(),
            trust_localhost: true,
            owner: None,
            users: Vec::new(),
            token_version: 1,
            sessions: IndexMap::new(),
            secret_key: String::new(),
        }
    }
}

/// The authenticated request user v1 stores in `request.state.user`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestUser {
    pub username: String,
    pub display_name: String,
    pub bio: String,
    pub role: String,
    pub has_password: bool,
    pub auth_via: String,
}

impl RequestUser {
    pub fn from_auth_user(user: &AuthUser, auth_via: &str) -> Self {
        Self {
            username: user.username.clone(),
            display_name: user.display_name.clone(),
            bio: user.bio.clone(),
            role: user.role.clone(),
            has_password: user.has_password(),
            auth_via: auth_via.to_string(),
        }
    }
}

/// v1 `load_auth` (`core/auth/manager.py:91-125`), read-only: missing file is the default
/// `AuthConfig` (local_trust, trust_localhost=true); corrupt/unreadable JSON is an error.
pub fn load_auth(root: &Path) -> Result<AuthConfig, String> {
    let path = root.join("auth.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AuthConfig::default()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let value: Value = serde_json::from_str(&text).map_err(|e| format!("parse auth.json: {e}"))?;
    if !value.is_object() {
        return Err("auth.json is not an object".to_string());
    }
    let mut config: AuthConfig =
        serde_json::from_value(value).map_err(|e| format!("parse auth.json: {e}"))?;
    normalize_auth_config(&mut config)?;
    validate_auth_config(&config)?;
    Ok(config)
}

/// pydantic validates `created_at` into a datetime with `datetime.now` default and
/// serializes it canonically. Keep loaded timestamps canonical so every save round-trips
/// the exact text v1 writes.
fn normalize_auth_config(config: &mut AuthConfig) -> Result<(), String> {
    let now = crate::auth_write::now_local_string();
    if let Some(owner) = config.owner.as_mut() {
        normalize_auth_user(owner, &now)?;
    }
    for user in &mut config.users {
        normalize_auth_user(user, &now)?;
    }
    for session in config.sessions.values_mut() {
        session.created_at = Some(match session.created_at.as_deref() {
            Some(raw) => canonical_timestamp(raw)?,
            None => now.clone(),
        });
    }
    Ok(())
}

fn normalize_auth_user(user: &mut AuthUser, now: &str) -> Result<(), String> {
    user.created_at = Some(match user.created_at.as_deref() {
        Some(raw) => canonical_timestamp(raw)?,
        None => now.to_string(),
    });
    Ok(())
}

/// Canonical pydantic datetime JSON string: `T` separator, 6 fractional digits only when
/// non-zero, `Z` for UTC and `+HH:MM` for other offsets, naive with no suffix.
pub fn canonical_timestamp(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("timestamp is empty".to_string());
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        let dt: DateTime<FixedOffset> = parsed;
        let frac = fraction6(dt.timestamp_subsec_micros());
        let offset = dt.offset().local_minus_utc();
        let suffix = if offset == 0 {
            "Z".to_string()
        } else {
            let sign = if offset < 0 { '-' } else { '+' };
            let abs = offset.unsigned_abs();
            format!("{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
        };
        let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
        return Ok(format!("{base}{frac}{suffix}"));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, format) {
            let frac = fraction6(naive.and_utc().timestamp_subsec_micros());
            let base = naive.format("%Y-%m-%dT%H:%M:%S").to_string();
            return Ok(format!("{base}{frac}"));
        }
    }
    // Python/pydantic accepts offsets such as +0900 without a colon.
    if let Ok(parsed) = DateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f%z") {
        let dt: DateTime<FixedOffset> = parsed;
        let frac = fraction6(dt.timestamp_subsec_micros());
        let offset = dt.offset().local_minus_utc();
        let suffix = if offset == 0 {
            "Z".to_string()
        } else {
            let sign = if offset < 0 { '-' } else { '+' };
            let abs = offset.unsigned_abs();
            format!("{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
        };
        let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
        return Ok(format!("{base}{frac}{suffix}"));
    }
    Err(format!("invalid timestamp: {raw}"))
}

fn fraction6(micros: u32) -> String {
    if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    }
}

/// v1 pydantic `AuthConfig`/`AuthUser` validation (`core/auth/models.py`). Invalid
/// literals or timestamps make `load_auth` fail rather than silently changing auth mode.
fn validate_auth_config(config: &AuthConfig) -> Result<(), String> {
    if !matches!(
        config.auth_mode.as_str(),
        "local_trust" | "password" | "multi_user"
    ) {
        return Err(format!("invalid auth_mode: {}", config.auth_mode));
    }
    if let Some(owner) = config.owner.as_ref() {
        validate_auth_user(owner)?;
    }
    for user in &config.users {
        validate_auth_user(user)?;
    }
    for session in config.sessions.values() {
        if let Some(created_at) = session.created_at.as_deref() {
            parse_created_at(Some(created_at))?;
        }
    }
    Ok(())
}

fn validate_auth_user(user: &AuthUser) -> Result<(), String> {
    if !matches!(user.role.as_str(), "owner" | "admin" | "user") {
        return Err(format!("invalid role for {}: {}", user.username, user.role));
    }
    if let Some(created_at) = user.created_at.as_deref() {
        parse_created_at(Some(created_at))?;
    }
    Ok(())
}

/// v1 `find_user` (`core/auth/manager.py:288-297`): owner first, then users.
pub fn find_user<'a>(config: &'a AuthConfig, username: &str) -> Option<&'a AuthUser> {
    if let Some(owner) = config.owner.as_ref()
        && owner.username == username
    {
        return Some(owner);
    }
    config.users.iter().find(|u| u.username == username)
}

/// v1 reads `setup_complete` once at startup (`server/app.py:1169`) and only the setup route
/// changes it afterwards, so the guard must not re-read config.json per request: a moment
/// where it is unreadable would skip authentication for everyone. A missing file is a fresh
/// install (setup not complete, as v1's default config); any other read or parse failure fails
/// closed (treated as complete, so authentication stays on).
pub fn setup_complete_at_startup(root: &Path) -> bool {
    let path = root.join("config.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(e) => {
            eprintln!(
                "auth: cannot read {}: {e}; keeping authentication on",
                path.display()
            );
            return true;
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => value
            .get("setup_complete")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        Err(e) => {
            eprintln!(
                "auth: cannot parse {}: {e}; keeping authentication on",
                path.display()
            );
            true
        }
    }
}

/// Python `str.strip()` with no arguments: Unicode whitespace plus the separators
/// U+001C..U+001F, which `str::trim` keeps.
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// uvicorn's `ProxyHeadersMiddleware` as production runs it (uvicorn 0.54 defaults:
/// `proxy_headers=True`, `forwarded_allow_ips="127.0.0.1,::1"`): when the TCP peer is one of
/// those hosts, the client v1 sees is taken from `X-Forwarded-For` (all header values joined
/// with ", "): the rightmost entry that is not a trusted host, else the leftmost one. An empty
/// result leaves the peer. Returns the client host as v1's `request.client.host`.
pub fn uvicorn_client_host(peer: Option<IpAddr>, forwarded_for: &[String]) -> Option<String> {
    fn trusted(host: &str) -> bool {
        matches!(
            host.parse::<IpAddr>(),
            Ok(ip) if ip == IpAddr::from([127, 0, 0, 1]) || ip == IpAddr::from(Ipv6Addr::LOCALHOST)
        )
    }
    fn host_of(value: &str) -> String {
        if let Some(rest) = value.strip_prefix('[') {
            return match rest.find(']') {
                None => value.to_string(),
                Some(end) => {
                    let remainder = &rest[end + 1..];
                    if remainder.is_empty() || remainder.starts_with(':') {
                        rest[..end].to_string()
                    } else {
                        value.to_string()
                    }
                }
            };
        }
        if value.matches(':').count() == 1 {
            let (host, port) = value.rsplit_once(':').unwrap_or((value, ""));
            // uvicorn returns the whole value when Python's int() rejects the port.
            return if python_int_ok(port) {
                host.to_string()
            } else {
                value.to_string()
            };
        }
        value.to_string()
    }
    /// Python `int(text)` succeeds: surrounding whitespace, an optional sign, ASCII digits
    /// with single underscores between them.
    fn python_int_ok(text: &str) -> bool {
        let t = py_strip(text);
        let t = t.strip_prefix(['+', '-']).unwrap_or(t);
        !t.is_empty()
            && !t.starts_with('_')
            && !t.ends_with('_')
            && !t.contains("__")
            && t.chars().all(|c| c.is_ascii_digit() || c == '_')
    }
    let peer_ip = peer?;
    let peer_host = Some(peer_ip.to_string());
    if !(peer_ip == IpAddr::from([127, 0, 0, 1]) || peer_ip == IpAddr::from(Ipv6Addr::LOCALHOST))
        || forwarded_for.is_empty()
    {
        return peer_host;
    }
    let joined = forwarded_for.join(", ");
    let hosts: Vec<&str> = joined.split(',').map(py_strip).collect();
    let mut chosen = None;
    for value in hosts.iter().rev() {
        let host = host_of(value);
        if !trusted(&host) {
            chosen = Some(host);
            break;
        }
    }
    let chosen = chosen.unwrap_or_else(|| host_of(hosts[0]));
    if chosen.is_empty() {
        peer_host
    } else {
        Some(chosen)
    }
}

/// v1 `server.session_ttl_days`: default 90, `null` means unlimited.
pub fn session_ttl_days(root: &Path) -> Result<Option<i64>, String> {
    let path = root.join("config.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(SESSION_TTL_DAYS_DEFAULT));
        }
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("parse config.json: {e}"))?;
    let Some(server) = value.get("server").and_then(Value::as_object) else {
        return Ok(Some(SESSION_TTL_DAYS_DEFAULT));
    };
    let Some(ttl) = server.get("session_ttl_days") else {
        return Ok(Some(SESSION_TTL_DAYS_DEFAULT));
    };
    if ttl.is_null() {
        return Ok(None);
    }
    ttl.as_i64()
        .map(Some)
        .ok_or_else(|| "server.session_ttl_days is not an integer".to_string())
}

/// v1 `validate_session` (`core/auth/manager.py:222-247`). Expired sessions are rejected;
/// W4a is read-only and does not persist revocation.
pub fn validate_session<'a>(
    config: &'a AuthConfig,
    token: &str,
    ttl_days: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Option<&'a Session>, String> {
    if token.is_empty() {
        return Ok(None);
    }
    let Some(session) = config.sessions.get(token) else {
        return Ok(None);
    };
    if let Some(ttl_days) = ttl_days {
        let created = parse_created_at(session.created_at.as_deref())?;
        let seconds = ttl_days
            .checked_mul(86_400)
            .ok_or_else(|| "session TTL overflow".to_string())?;
        let expiry = created
            .checked_add_signed(chrono::Duration::seconds(seconds))
            .ok_or_else(|| "session expiry overflow".to_string())?;
        if now > expiry {
            return Ok(None);
        }
    }
    Ok(Some(session))
}

fn parse_created_at(value: Option<&str>) -> Result<DateTime<Utc>, String> {
    let Some(raw) = value else {
        return Ok(Utc::now());
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("session created_at is empty".to_string());
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return Ok(parsed.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, format) {
            return Ok(naive.and_utc());
        }
    }
    Err(format!("invalid session created_at: {raw}"))
}

const LOCALHOST_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// v1 `_extract_host` (`server/localhost.py`): URLs use `urlparse(...).hostname`; bracketed
/// IPv6 strips brackets; `host:port` strips the last colon segment; otherwise unchanged.
pub fn extract_host(raw: &str) -> String {
    if let Some((_, rest)) = raw.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let hostport = authority
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(authority);
        let host = if let Some(inner) = hostport.strip_prefix('[') {
            inner.split_once(']').map(|(host, _)| host).unwrap_or(inner)
        } else {
            hostport.split(':').next().unwrap_or(hostport)
        };
        return host.to_ascii_lowercase();
    }
    if raw.starts_with('[') {
        return raw
            .split_once(']')
            .map(|(host, _)| host[1..].to_string())
            .unwrap_or_else(|| raw.trim_matches(['[', ']']).to_string());
    }
    if raw.contains(':') {
        return raw
            .rsplit_once(':')
            .map(|(host, _)| host.to_string())
            .unwrap_or_else(|| raw.to_string());
    }
    raw.to_string()
}

/// v1 `_is_private_network` (`server/localhost.py`): localhost names, loopback, or a private
/// network IP address.
pub fn is_trusted_host(host: &str) -> bool {
    if LOCALHOST_HOSTS.contains(&host) {
        return true;
    }
    let Ok(ip) = host.parse::<IpAddr>() else {
        return false;
    };
    match ip {
        IpAddr::V4(v4) => is_trusted_v4(v4),
        IpAddr::V6(v6) => is_trusted_v6(v6),
    }
}

fn is_trusted_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
}

fn is_trusted_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_trusted_v4(v4);
    }
    let first = ip.segments()[0];
    // fc00::/7 unique-local and fe80::/10 link-local cover Python's private ranges used here.
    (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

/// v1 `_is_localhost`: the client's IP address is loopback.
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// v1 `_is_safe_localhost_request` (`server/localhost.py`): loopback client, optional Origin host
/// trusted, and Host header host trusted.
pub fn is_safe_localhost_request(
    client: Option<IpAddr>,
    origin: Option<&str>,
    host: Option<&str>,
) -> bool {
    if !client.is_some_and(is_loopback_ip) {
        return false;
    }
    if let Some(origin) = origin.filter(|v| !v.is_empty())
        && !is_trusted_host(&extract_host(origin))
    {
        return false;
    }
    host.is_some_and(|host| is_trusted_host(&extract_host(host)))
}

/// v1 `_AUTH_WHITELIST_PREFIXES` (`server/app.py:61-95`).
pub fn is_auth_whitelisted(path: &str) -> bool {
    const PREFIXES: [&str; 7] = [
        "/api/auth/login",
        "/api/system/health",
        "/api/setup",
        "/api/approve",
        "/api/webhooks/",
        "/hub/",
        "/health",
    ];
    PREFIXES.iter().any(|prefix| path.starts_with(prefix))
}

pub fn is_health_path(path: &str) -> bool {
    matches!(path, "/api/system/health" | "/health")
}

/// v1 `_PUBLIC_ICON_ASSET_PATH`: `/api/animas/<one path segment>/assets/icon.png` or
/// `icon_realistic.png`, only GET/HEAD.
pub fn is_public_icon_asset(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/animas/") else {
        return false;
    };
    let Some((name, tail)) = rest.split_once('/') else {
        return false;
    };
    if name.is_empty() || name.contains('/') {
        return false;
    }
    matches!(tail, "assets/icon.png" | "assets/icon_realistic.png")
}

/// The `/api/auth/me` response shape from `server/routes/auth.py:124-146`.
pub fn auth_me_json(
    auth: &AuthConfig,
    user: Option<&AuthUser>,
    request_user: Option<&RequestUser>,
) -> Result<Map<String, Value>, String> {
    let mut fields = Vec::new();
    match (request_user, user) {
        (Some(ru), _) => fields.extend([
            ("username", Value::String(ru.username.clone())),
            ("display_name", Value::String(ru.display_name.clone())),
            ("bio", Value::String(ru.bio.clone())),
            ("role", Value::String(ru.role.clone())),
        ]),
        (None, Some(u)) => fields.extend([
            ("username", Value::String(u.username.clone())),
            ("display_name", Value::String(u.display_name.clone())),
            ("bio", Value::String(u.bio.clone())),
            ("role", Value::String(u.role.clone())),
        ]),
        (None, None) => return Err("Not authenticated".to_string()),
    }
    let mut out = Map::new();
    for (key, value) in fields {
        out.insert(key.to_string(), value);
    }
    out.insert(
        "auth_mode".to_string(),
        Value::String(auth.auth_mode.clone()),
    );
    let has_password = request_user.map_or_else(
        || user.is_some_and(AuthUser::has_password),
        |u| u.has_password,
    );
    out.insert("has_password".to_string(), Value::Bool(has_password));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uvicorn_client_host_matches_proxy_headers_middleware() {
        // Expected values from uvicorn 0.54 `_TrustedHosts("127.0.0.1,::1")
        // .get_trusted_client_address` in v1's venv.
        let local = Some(IpAddr::from([127, 0, 0, 1]));
        let v6 = Some(IpAddr::from(Ipv6Addr::LOCALHOST));
        let lan = Some(IpAddr::from([192, 168, 1, 20]));
        let xff = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for (peer, header, want) in [
            (local, xff(&[]), Some("127.0.0.1")),
            (local, xff(&["203.0.113.9"]), Some("203.0.113.9")),
            (
                local,
                xff(&["127.0.0.1, 198.51.100.7"]),
                Some("198.51.100.7"),
            ),
            (
                local,
                xff(&["198.51.100.7, 127.0.0.1"]),
                Some("198.51.100.7"),
            ),
            (local, xff(&["127.0.0.1, ::1"]), Some("127.0.0.1")),
            (local, xff(&["[::1]:4321"]), Some("::1")),
            (local, xff(&["203.0.113.9:5555"]), Some("203.0.113.9")),
            (local, xff(&["203.0.113.9:x"]), Some("203.0.113.9:x")),
            (local, xff(&["unknown"]), Some("unknown")),
            (
                local,
                xff(&["10.0.0.1", "203.0.113.9"]),
                Some("203.0.113.9"),
            ),
            (local, xff(&[" , "]), Some("127.0.0.1")),
            (v6, xff(&["203.0.113.9"]), Some("203.0.113.9")),
            (lan, xff(&["127.0.0.1"]), Some("192.168.1.20")),
            (None, xff(&["127.0.0.1"]), None),
        ] {
            assert_eq!(
                uvicorn_client_host(peer, &header).as_deref(),
                want,
                "{peer:?} {header:?}"
            );
        }
    }

    #[test]
    fn extract_host_matches_v1_cases() {
        for (raw, want) in [
            ("localhost", "localhost"),
            ("localhost:8000", "localhost"),
            ("127.0.0.1:18500", "127.0.0.1"),
            ("[::1]:18500", "::1"),
            ("[::1]", "::1"),
            ("http://localhost:18500/path", "localhost"),
            ("http://LOCALHOST:18500/path", "localhost"),
            ("https://[::1]:8443/x", "::1"),
            ("http://user:pass@192.168.1.5:80/x", "192.168.1.5"),
            ("http://evil.example", "evil.example"),
            ("::1", ":"),
        ] {
            assert_eq!(extract_host(raw), want, "{raw}");
        }
    }

    #[test]
    fn trusted_hosts_match_localhost_private_and_reject_public() {
        for host in [
            "localhost",
            "127.0.0.1",
            "::1",
            "192.168.1.5",
            "10.0.0.1",
            "172.16.0.1",
            "0.0.0.0",
        ] {
            assert!(is_trusted_host(host), "{host}");
        }
        assert!(!is_trusted_host("evil.example"));
        assert!(!is_trusted_host("8.8.8.8"));
    }

    #[test]
    fn public_icon_asset_matches_only_exact_asset_route() {
        assert!(is_public_icon_asset("/api/animas/alice/assets/icon.png"));
        assert!(is_public_icon_asset(
            "/api/animas/alice/assets/icon_realistic.png"
        ));
        assert!(!is_public_icon_asset("/api/animas/alice/assets/icon.jpg"));
        assert!(!is_public_icon_asset("/api/animas/a/b/assets/icon.png"));
        assert!(!is_public_icon_asset("/api/animas//assets/icon.png"));
    }

    #[test]
    fn session_ttl_and_validation() {
        let config: AuthConfig = serde_json::from_value(serde_json::json!({
            "auth_mode": "password",
            "sessions": {
                "valid": {"username": "member", "created_at": "2026-12-01T00:00:00+00:00"},
                "expired": {"username": "member", "created_at": "2026-01-01T00:00:00Z"}
            }
        }))
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-20T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            validate_session(&config, "valid", Some(90), now)
                .unwrap()
                .unwrap()
                .username,
            "member"
        );
        assert!(
            validate_session(&config, "expired", Some(90), now)
                .unwrap()
                .is_none()
        );
        assert!(
            validate_session(&config, "valid", None, now)
                .unwrap()
                .is_some()
        );
        assert!(
            validate_session(&config, "missing", Some(90), now)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn safe_localhost_requires_loopback_client_and_trusted_origin_and_host() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(is_safe_localhost_request(
            Some(loopback),
            None,
            Some("127.0.0.1:18500")
        ));
        assert!(is_safe_localhost_request(
            Some(loopback),
            Some("http://192.168.1.5:18500"),
            Some("localhost:18500")
        ));
        assert!(is_safe_localhost_request(
            Some(loopback),
            Some("http://[::1]:18500"),
            Some("[::1]:18500")
        ));
        assert!(!is_safe_localhost_request(
            Some("192.168.1.20".parse().unwrap()),
            None,
            Some("127.0.0.1:18500")
        ));
        assert!(!is_safe_localhost_request(
            Some(loopback),
            Some("http://evil.example"),
            Some("127.0.0.1:18500")
        ));
        assert!(!is_safe_localhost_request(
            Some(loopback),
            None,
            Some("evil.example")
        ));
        assert!(!is_safe_localhost_request(None, None, Some("localhost")));
    }

    #[test]
    fn load_auth_rejects_invalid_models_but_defaults_missing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(load_auth(root).unwrap().auth_mode, "local_trust");
        std::fs::write(root.join("auth.json"), r#"{"auth_mode":"bogus"}"#).unwrap();
        assert!(load_auth(root).is_err());
        std::fs::write(
            root.join("auth.json"),
            r#"{"auth_mode":"password","owner":{"username":"o","role":"root"}}"#,
        )
        .unwrap();
        assert!(load_auth(root).is_err());
    }
}
