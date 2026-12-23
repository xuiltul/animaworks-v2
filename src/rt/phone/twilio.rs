//! Port of v1 `core/phone/twilio_client.py`: minimal Twilio REST client and
//! Twilio request-signature verification.
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reqwest::Client;
use ring::hmac;
use serde_json::Value;
use std::fmt;

use crate::rt::config::PhoneConfig;
use crate::rt::paths;
use crate::rt::vault::VaultManager;

pub const TWILIO_API_BASE: &str = "https://api.twilio.com/2010-04-01/Accounts";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwilioAPIError(pub String);

impl fmt::Display for TwilioAPIError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for TwilioAPIError {}

#[derive(Clone)]
pub struct TwilioClient {
    account_sid: String,
    auth_token: String,
    api_base_url: String,
    timeout_secs: f64,
    client: Client,
}

impl TwilioClient {
    pub fn new(
        account_sid: impl Into<String>,
        auth_token: impl Into<String>,
    ) -> Result<Self, TwilioAPIError> {
        let account_sid = account_sid.into();
        let auth_token = auth_token.into();
        if account_sid.is_empty() || auth_token.is_empty() {
            return Err(TwilioAPIError(
                "Twilio credentials are not configured".to_string(),
            ));
        }
        Ok(Self {
            account_sid,
            auth_token,
            api_base_url: TWILIO_API_BASE.to_string(),
            timeout_secs: 15.0,
            client: Client::new(),
        })
    }

    pub fn with_api_base_url(mut self, base: impl Into<String>) -> Self {
        self.api_base_url = base.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_timeout(mut self, timeout_secs: f64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    fn calls_url(&self) -> String {
        format!(
            "{}/{}/Calls.json",
            self.api_base_url,
            percent_encode(&self.account_sid)
        )
    }

    pub async fn create_call(
        &self,
        to: &str,
        from_: &str,
        url: &str,
        status_callback: &str,
    ) -> Result<Value, TwilioAPIError> {
        let form = [
            ("To", to),
            ("From", from_),
            ("Url", url),
            ("Method", "POST"),
            ("StatusCallback", status_callback),
            ("StatusCallbackMethod", "POST"),
        ];
        let response = self
            .client
            .post(self.calls_url())
            .timeout(std::time::Duration::from_secs_f64(
                self.timeout_secs.max(0.0),
            ))
            .basic_auth(&self.account_sid, Some(&self.auth_token))
            .form(&form)
            .send()
            .await
            .map_err(|_| TwilioAPIError("Twilio call request failed".to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(TwilioAPIError(format!(
                "Twilio call request returned HTTP {}",
                status.as_u16()
            )));
        }
        let data: Value = response
            .json()
            .await
            .map_err(|_| TwilioAPIError("Twilio returned an invalid call response".to_string()))?;
        let Some(obj) = data.as_object() else {
            return Err(TwilioAPIError(
                "Twilio returned an invalid call response".to_string(),
            ));
        };
        let sid = obj.get("sid").and_then(Value::as_str).unwrap_or("");
        if sid.is_empty() {
            return Err(TwilioAPIError(
                "Twilio response did not contain a call SID".to_string(),
            ));
        }
        Ok(data)
    }

    pub async fn get_call(&self, sid: &str) -> Result<Value, TwilioAPIError> {
        let call_url = format!(
            "{}/{}/Calls/{}.json",
            self.api_base_url,
            percent_encode(&self.account_sid),
            percent_encode(sid)
        );
        let response = self
            .client
            .get(call_url)
            .timeout(std::time::Duration::from_secs_f64(
                self.timeout_secs.max(0.0),
            ))
            .basic_auth(&self.account_sid, Some(&self.auth_token))
            .send()
            .await
            .map_err(|_| TwilioAPIError("Twilio call lookup failed".to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(TwilioAPIError(format!(
                "Twilio call lookup returned HTTP {}",
                status.as_u16()
            )));
        }
        let data: Value = response
            .json()
            .await
            .map_err(|_| TwilioAPIError("Twilio returned an invalid call response".to_string()))?;
        if !data.is_object() {
            return Err(TwilioAPIError(
                "Twilio returned an invalid call response".to_string(),
            ));
        }
        Ok(data)
    }
}

/// Read Twilio credentials from the configured shared vault keys, at an
/// explicit data directory. Any vault failure yields `(None, None)`.
pub fn get_twilio_credentials_at(
    config: &PhoneConfig,
    data_dir: &std::path::Path,
) -> (Option<String>, Option<String>) {
    let vault = VaultManager::new(data_dir);
    let account_sid = vault.get("shared", &config.account_sid_vault_key);
    let auth_token = vault.get("shared", &config.auth_token_vault_key);
    (account_sid, auth_token)
}

pub fn get_twilio_credentials(config: &PhoneConfig) -> (Option<String>, Option<String>) {
    get_twilio_credentials_at(config, &paths::data_dir())
}

pub fn create_twilio_client_at(
    config: &PhoneConfig,
    data_dir: &std::path::Path,
    api_base_url: Option<&str>,
) -> Result<TwilioClient, TwilioAPIError> {
    let (account_sid, auth_token) = get_twilio_credentials_at(config, data_dir);
    let (Some(account_sid), Some(auth_token)) = (account_sid, auth_token) else {
        return Err(TwilioAPIError(
            "Twilio credentials are not configured".to_string(),
        ));
    };
    if account_sid.is_empty() || auth_token.is_empty() {
        return Err(TwilioAPIError(
            "Twilio credentials are not configured".to_string(),
        ));
    }
    let mut client = TwilioClient::new(account_sid, auth_token)?;
    if let Some(base) = api_base_url {
        client = client.with_api_base_url(base);
    }
    Ok(client)
}

pub fn create_twilio_client(config: &PhoneConfig) -> Result<TwilioClient, TwilioAPIError> {
    create_twilio_client_at(config, &paths::data_dir(), None)
}

/// v1 `build_webhook_url`: build a public webhook URL without trusting the
/// proxy-facing request URL. `params` is ordered; values are URL-encoded.
pub fn build_webhook_url(
    public_base_url: &str,
    path: &str,
    params: &[(&str, &str)],
    raw_query: Option<&str>,
) -> Result<String, String> {
    let base = public_base_url.trim().trim_end_matches('/');
    let (scheme, rest) = base
        .split_once("://")
        .ok_or_else(|| "phone.public_base_url must be an absolute HTTP(S) URL".to_string())?;
    if !(scheme == "http" || scheme == "https") || rest.is_empty() || rest.starts_with('/') {
        return Err("phone.public_base_url must be an absolute HTTP(S) URL".to_string());
    }
    let normalized_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let url = format!("{base}{normalized_path}");
    if let Some(raw) = raw_query.filter(|q| !q.is_empty()) {
        return Ok(format!("{url}?{raw}"));
    }
    if !params.is_empty() {
        let query = params
            .iter()
            .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
            .collect::<Vec<_>>()
            .join("&");
        return Ok(format!("{url}?{query}"));
    }
    Ok(url)
}

pub fn webhook_url(
    public_base_url: &str,
    path: &str,
    params: &[(&str, &str)],
) -> Result<String, String> {
    build_webhook_url(public_base_url, path, params, None)
}

/// Python `urllib.parse.quote_plus` for UTF-8 strings (default safe chars are
/// ASCII letters/digits and `_.-~`).
pub fn quote_plus(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(*b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Python `urllib.parse.quote(value, safe='')` for path segments.
pub fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn split_url(url: &str) -> Option<(&str, &str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() {
        return None;
    }
    Some((scheme, authority, &rest[end..]))
}

fn rebuild_url(scheme: &str, authority: &str, rest: &str) -> String {
    format!("{scheme}://{authority}{rest}")
}

/// v1 `_url_port_variants`: URL as given, and with its port removed/added.
pub fn url_port_variants(url: &str) -> Vec<String> {
    let Some((scheme, authority, rest)) = split_url(url) else {
        return vec![url.to_string()];
    };
    let (host, explicit_port): (&str, Option<u16>) = if authority.starts_with('[') {
        match authority.find(']') {
            Some(end) => {
                let host = &authority[..=end];
                let tail = &authority[end + 1..];
                if tail.is_empty() {
                    (host, None)
                } else if let Some(port) = tail.strip_prefix(':') {
                    match port.parse::<u16>() {
                        Ok(port) => (host, Some(port)),
                        Err(_) => return vec![url.to_string()],
                    }
                } else {
                    return vec![url.to_string()];
                }
            }
            None => return vec![url.to_string()],
        }
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        match port.parse::<u16>() {
            Ok(port) => (host, Some(port)),
            Err(_) => return vec![url.to_string()],
        }
    } else {
        (authority, None)
    };
    let port = explicit_port.unwrap_or(if scheme == "https" { 443 } else { 80 });
    let candidates = [
        url.to_string(),
        rebuild_url(scheme, host, rest),
        rebuild_url(scheme, &format!("{host}:{port}"), rest),
    ];
    let mut out = Vec::new();
    for c in candidates {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// Twilio request signature: HMAC-SHA1 + Base64 over exact external URL plus
/// sorted parameter names and values (multi-values sorted too).
pub fn validate_signature(
    auth_token: &str,
    url: &str,
    params: &[(String, Vec<String>)],
    signature: &str,
) -> bool {
    if auth_token.is_empty() || signature.is_empty() {
        return false;
    }
    let mut sorted_params: Vec<&(String, Vec<String>)> = params.iter().collect();
    sorted_params.sort_by(|a, b| a.0.cmp(&b.0));
    let mut signed_params = String::new();
    for (key, raw_values) in sorted_params {
        let mut values = raw_values.clone();
        values.sort();
        for value in values {
            signed_params.push_str(key);
            signed_params.push_str(&value);
        }
    }
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, auth_token.as_bytes());
    let expected = url_port_variants(url);
    expected.iter().any(|candidate| {
        let tag = hmac::sign(&key, format!("{candidate}{signed_params}").as_bytes());
        let encoded = STANDARD.encode(tag.as_ref());
        constant_time_eq(encoded.as_bytes(), signature.as_bytes())
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}
