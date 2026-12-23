//! Host-side delivery of completed enclave jobs, port of v1
//! `server/enclave_delivery.py`.
//!
//! The loop polls each configured enclave gateway over its Unix socket
//! (`GET /v1/jobs?undelivered=1`), formats finished jobs into inbox messages
//! delivered to the requesting anima, and acknowledges them
//! (`POST /v1/ask/<job_id>/ack`) only after the inbox delivery succeeds.

use crate::rt::activity::Clock;
use crate::rt::assets::t;
use crate::rt::config::{Config, EnclaveClientConfig};
use crate::rt::messenger::{Messenger, SendOptions};
use indexmap::IndexMap;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::watch;

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const GATEWAY_HOST: &str = "enclave";
/// Default poll interval (v1 `host_delivery_loop(interval_s=60.0)`).
pub const HOST_DELIVERY_INTERVAL: Duration = Duration::from_secs(60);

/// Return whether the host-side result collector should run (v1
/// `should_start_host_delivery`): enclave mode is off and clients are configured.
pub fn should_start_host_delivery(config: &Config) -> bool {
    !config.enclave.enabled && !config.enclaves.is_empty()
}

/// Deliver one batch of undelivered jobs; return the number delivered.
pub async fn deliver_undelivered_once(
    enclaves: &IndexMap<String, EnclaveClientConfig>,
    anima_names: &[String],
    shared_dir: &Path,
    warning_state: &mut IndexMap<String, String>,
    stop: Option<&watch::Receiver<bool>>,
) -> usize {
    deliver_undelivered_once_with_clock(
        enclaves,
        anima_names,
        shared_dir,
        warning_state,
        stop,
        None,
    )
    .await
}

async fn deliver_undelivered_once_with_clock(
    enclaves: &IndexMap<String, EnclaveClientConfig>,
    anima_names: &[String],
    shared_dir: &Path,
    warnings: &mut IndexMap<String, String>,
    stop: Option<&watch::Receiver<bool>>,
    clock: Option<Clock>,
) -> usize {
    let known_animas: HashSet<&str> = anima_names.iter().map(String::as_str).collect();
    let mut delivered_count = 0;

    for (enclave_name, client_config) in enclaves {
        if is_stopped(stop) {
            break;
        }
        let gateway_warning_key = format!("gateway:{enclave_name}");
        let jobs = load_jobs(
            &client_config.socket_path,
            enclave_name,
            warnings,
            &gateway_warning_key,
        )
        .await;
        let Some(jobs) = jobs else {
            continue;
        };
        let allowed_animas: HashSet<&str> = client_config
            .allowed_animas
            .iter()
            .map(String::as_str)
            .collect();

        for job in &jobs {
            if is_stopped(stop) {
                break;
            }
            let Some(job_id) = job
                .get("job_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                warn_once(
                    warnings,
                    &format!("invalid-job:{enclave_name}"),
                    "missing-job-id",
                    format!(
                        "Ignoring an undelivered enclave job without a job_id from {enclave_name}"
                    ),
                );
                continue;
            };

            let origin_value = job.get("from_anima");
            let origin_ok = origin_value.and_then(Value::as_str).is_some_and(|origin| {
                allowed_animas.contains(origin) && known_animas.contains(origin)
            });
            if !origin_ok {
                let origin_state = match origin_value {
                    Some(value) => py_str(value),
                    None => "None".to_string(),
                };
                let invalid_origin_key = format!("invalid-origin:{enclave_name}:{job_id}");
                let message = t(
                    "enclave.delivery.invalid_sender",
                    &[("enclave", enclave_name), ("job_id", job_id)],
                );
                warn_once(warnings, &invalid_origin_key, &origin_state, message);
                if ack_job(&client_config.socket_path, enclave_name, job_id, warnings).await {
                    clear_warning(warnings, &invalid_origin_key);
                }
                continue;
            }
            let origin = origin_value.and_then(Value::as_str).unwrap_or_default();

            let delivery_warning_key = format!("delivery:{enclave_name}:{job_id}");
            let sender = safe_sender_name(enclave_name);
            let content = format_delivery(job);
            let opts = SendOptions {
                intent: "report".to_string(),
                source: "human".to_string(),
                delivery_id: delivery_id(enclave_name, job_id),
                ..SendOptions::default()
            };
            let messenger = match &clock {
                Some(clock) => Messenger::with_clock_arc(shared_dir, sender, clock.clone()),
                None => Messenger::new(shared_dir, sender),
            };
            let sent = match messenger {
                Ok(messenger) => messenger.send_with(origin, &content, opts),
                Err(err) => Err(err),
            };
            if let Err(_err) = sent {
                let state = "OSError".to_string();
                let message = t(
                    "enclave.delivery.job_warning",
                    &[
                        ("enclave", enclave_name),
                        ("job_id", job_id),
                        ("reason", &state),
                    ],
                );
                warn_once(warnings, &delivery_warning_key, &state, message);
                continue;
            }

            if ack_job(&client_config.socket_path, enclave_name, job_id, warnings).await {
                delivered_count += 1;
                clear_warning(warnings, &delivery_warning_key);
            }
        }
    }

    delivered_count
}

/// Poll enclave gateways immediately and then at `interval` until shutdown
/// (v1 `host_delivery_loop`).
pub async fn host_delivery_loop(
    enclaves: &IndexMap<String, EnclaveClientConfig>,
    anima_names: &[String],
    shared_dir: &Path,
    mut stop: watch::Receiver<bool>,
    warning_state: &mut IndexMap<String, String>,
    interval: Duration,
) {
    while !is_stopped(Some(&stop)) {
        deliver_undelivered_once(
            enclaves,
            anima_names,
            shared_dir,
            warning_state,
            Some(&stop),
        )
        .await;
        clear_warning(warning_state, "host-delivery-loop");
        if is_stopped(Some(&stop)) {
            return;
        }
        if wait_or_stop(&mut stop, interval).await {
            return;
        }
    }
}

async fn wait_or_stop(stop: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    if is_stopped(Some(stop)) {
        return true;
    }
    let sleep = tokio::time::sleep(duration);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return is_stopped(Some(stop)),
            changed = stop.changed() => {
                if changed.is_err() || is_stopped(Some(stop)) {
                    return true;
                }
            }
        }
    }
}

fn is_stopped(stop: Option<&watch::Receiver<bool>>) -> bool {
    stop.is_some_and(|receiver| *receiver.borrow())
}

// ── Gateway HTTP over a Unix socket ─────────────────────────────────────────

struct GatewayResponse {
    status: u16,
    body: Vec<u8>,
}

struct HttpError {
    /// Python httpx exception class name used in warning states.
    kind: &'static str,
}

impl HttpError {
    fn new(kind: &'static str) -> Self {
        Self { kind }
    }
}

/// v1 `core/enclave/ops.py` `check_gateway_health`: whether the Unix-socket gateway
/// answers `GET /v1/health` with HTTP 200 and a JSON object whose `ok` is `true`.
pub(crate) async fn check_gateway_health(socket_path: &str) -> bool {
    if socket_path.is_empty() {
        return false;
    }
    use std::os::unix::fs::FileTypeExt;
    let is_socket = std::fs::metadata(socket_path)
        .map(|meta| meta.file_type().is_socket())
        .unwrap_or(false);
    if !is_socket {
        return false;
    }
    let request = tokio::time::timeout(
        Duration::from_secs(2),
        unix_request(socket_path, "GET", "/v1/health"),
    )
    .await;
    let Ok(Ok(response)) = request else {
        return false;
    };
    if response.status != 200 {
        return false;
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&response.body) else {
        return false;
    };
    payload
        .as_object()
        .is_some_and(|object| object.get("ok") == Some(&Value::Bool(true)))
}

async fn unix_request(
    socket_path: &str,
    method: &str,
    target: &str,
) -> std::result::Result<GatewayResponse, HttpError> {
    let connect = tokio::time::timeout(HTTP_TIMEOUT, UnixStream::connect(socket_path)).await;
    let mut stream = match connect {
        Ok(Ok(stream)) => stream,
        Ok(Err(_)) => return Err(HttpError::new("ConnectError")),
        Err(_) => return Err(HttpError::new("ConnectTimeout")),
    };

    let mut request =
        format!("{method} {target} HTTP/1.1\r\nHost: {GATEWAY_HOST}\r\nConnection: close\r\n");
    if method == "POST" {
        request.push_str("Content-Length: 0\r\n");
    }
    request.push_str("\r\n");
    match tokio::time::timeout(HTTP_TIMEOUT, stream.write_all(request.as_bytes())).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => return Err(HttpError::new("WriteError")),
        Err(_) => return Err(HttpError::new("WriteTimeout")),
    }

    let mut bytes = Vec::new();
    match tokio::time::timeout(HTTP_TIMEOUT, stream.read_to_end(&mut bytes)).await {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => return Err(HttpError::new("ReadError")),
        Err(_) => return Err(HttpError::new("ReadTimeout")),
    }
    parse_http_response(&bytes)
}

fn parse_http_response(bytes: &[u8]) -> std::result::Result<GatewayResponse, HttpError> {
    let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
        return Err(HttpError::new("RemoteProtocolError"));
    };
    let head = std::str::from_utf8(&bytes[..header_end])
        .map_err(|_| HttpError::new("RemoteProtocolError"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| HttpError::new("RemoteProtocolError"))?;
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| HttpError::new("RemoteProtocolError"))?;
    if !version.starts_with("HTTP/") {
        return Err(HttpError::new("RemoteProtocolError"));
    }
    let status = parts
        .next()
        .ok_or_else(|| HttpError::new("RemoteProtocolError"))?
        .parse::<u16>()
        .map_err(|_| HttpError::new("RemoteProtocolError"))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            if name == "content-length" {
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .map_err(|_| HttpError::new("RemoteProtocolError"))?,
                );
            } else if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let raw_body = &bytes[header_end + 4..];
    let body = if chunked {
        decode_chunked(raw_body)?
    } else if let Some(length) = content_length {
        raw_body
            .get(..length)
            .ok_or_else(|| HttpError::new("RemoteProtocolError"))?
            .to_vec()
    } else {
        raw_body.to_vec()
    };
    Ok(GatewayResponse { status, body })
}

fn decode_chunked(mut raw: &[u8]) -> std::result::Result<Vec<u8>, HttpError> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = raw.windows(2).position(|window| window == b"\r\n") else {
            return Err(HttpError::new("RemoteProtocolError"));
        };
        let size_line = std::str::from_utf8(&raw[..line_end])
            .map_err(|_| HttpError::new("RemoteProtocolError"))?;
        let size_text = size_line.split(';').next().unwrap_or(size_line).trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| HttpError::new("RemoteProtocolError"))?;
        raw = &raw[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if raw.len() < size + 2 {
            return Err(HttpError::new("RemoteProtocolError"));
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

async fn load_jobs(
    socket_path: &str,
    enclave_name: &str,
    warnings: &mut IndexMap<String, String>,
    warning_key: &str,
) -> Option<Vec<Map<String, Value>>> {
    let response = match unix_request(socket_path, "GET", "/v1/jobs?undelivered=1").await {
        Ok(response) => response,
        Err(err) => {
            let state = format!("connection:{}", err.kind);
            let message = t(
                "enclave.delivery.gateway_warning",
                &[("enclave", enclave_name), ("reason", &state)],
            );
            warn_once(warnings, warning_key, &state, message);
            return None;
        }
    };

    if response.status != 200 {
        let state = format!("http:{}", response.status);
        let message = t(
            "enclave.delivery.gateway_warning",
            &[("enclave", enclave_name), ("reason", &state)],
        );
        warn_once(warnings, warning_key, &state, message);
        return None;
    }

    let payload: Value = match serde_json::from_slice(&response.body) {
        Ok(value) => value,
        Err(_) => {
            let state = "invalid-json";
            let message = t(
                "enclave.delivery.gateway_warning",
                &[("enclave", enclave_name), ("reason", state)],
            );
            warn_once(warnings, warning_key, state, message);
            return None;
        }
    };
    let Some(object) = payload.as_object() else {
        let state = "invalid-json";
        let message = t(
            "enclave.delivery.gateway_warning",
            &[("enclave", enclave_name), ("reason", state)],
        );
        warn_once(warnings, warning_key, state, message);
        return None;
    };
    let Some(jobs_value) = object.get("jobs") else {
        let state = "invalid-json";
        let message = t(
            "enclave.delivery.gateway_warning",
            &[("enclave", enclave_name), ("reason", state)],
        );
        warn_once(warnings, warning_key, state, message);
        return None;
    };
    let Some(jobs_array) = jobs_value.as_array() else {
        let state = "invalid-json";
        let message = t(
            "enclave.delivery.gateway_warning",
            &[("enclave", enclave_name), ("reason", state)],
        );
        warn_once(warnings, warning_key, state, message);
        return None;
    };
    if jobs_array.iter().any(|job| !job.is_object()) {
        let state = "invalid-job-list";
        let message = t(
            "enclave.delivery.gateway_warning",
            &[("enclave", enclave_name), ("reason", state)],
        );
        warn_once(warnings, warning_key, state, message);
        return None;
    }

    clear_warning(warnings, warning_key);
    Some(
        jobs_array
            .iter()
            .filter_map(Value::as_object)
            .cloned()
            .collect(),
    )
}

async fn ack_job(
    socket_path: &str,
    enclave_name: &str,
    job_id: &str,
    warnings: &mut IndexMap<String, String>,
) -> bool {
    let warning_key = format!("ack:{enclave_name}:{job_id}");
    let target = format!("/v1/ask/{}/ack", quote_path_segment(job_id));
    match unix_request(socket_path, "POST", &target).await {
        Ok(response) => {
            if !(200..300).contains(&response.status) {
                let state = format!("http:{}", response.status);
                let code = response.status.to_string();
                let message = t(
                    "enclave.delivery.ack_warning",
                    &[
                        ("enclave", enclave_name),
                        ("job_id", job_id),
                        ("code", &code),
                    ],
                );
                warn_once(warnings, &warning_key, &state, message);
                return false;
            }
            clear_warning(warnings, &warning_key);
            true
        }
        Err(err) => {
            let state = format!("connection:{}", err.kind);
            let message = t(
                "enclave.delivery.job_warning",
                &[
                    ("enclave", enclave_name),
                    ("job_id", job_id),
                    ("reason", &state),
                ],
            );
            warn_once(warnings, &warning_key, &state, message);
            false
        }
    }
}

fn warn_once(warnings: &mut IndexMap<String, String>, key: &str, state: &str, message: String) {
    if warnings.get(key).map(String::as_str) == Some(state) {
        return;
    }
    eprintln!("{message}");
    warnings.insert(key.to_string(), state.to_string());
}

fn clear_warning(warnings: &mut IndexMap<String, String>, key: &str) {
    warnings.shift_remove(key);
}

// ── Formatting and IDs ──────────────────────────────────────────────────────

fn safe_sender_name(enclave_name: &str) -> String {
    let lower = enclave_name.to_lowercase();
    let mut slug = String::new();
    let mut previous_invalid = false;
    for character in lower.chars() {
        if character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || character == '-'
            || character == '_'
        {
            slug.push(character);
            previous_invalid = false;
        } else if !previous_invalid {
            slug.push('-');
            previous_invalid = true;
        }
    }
    let trimmed = slug.trim_matches(['-', '_']);
    let mut slug = if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    };
    if slug.len() > 23 {
        let digest = Sha256::digest(enclave_name.as_bytes());
        let suffix: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
        let prefix = slug[..14].trim_end_matches(['-', '_']);
        slug = format!("{prefix}-{suffix}");
    }
    format!("enclave-{slug}")
}

fn delivery_id(enclave_name: &str, job_id: &str) -> String {
    let digest = Sha256::digest(format!("{enclave_name}:{job_id}").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("enclave-{hex}")
}

fn quote_path_segment(text: &str) -> String {
    let mut out = String::new();
    for byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn format_delivery(job: &Map<String, Value>) -> String {
    let mut lines = Vec::new();
    let case_id = py_str_or_empty(job.get("case_id"));
    lines.push(t("enclave.delivery.case_id", &[("case_id", &case_id)]));
    let job_id = py_str_or_empty(job.get("job_id"));
    lines.push(t("enclave.delivery.job_id", &[("job_id", &job_id)]));
    let status = py_str_or(job.get("status"), "unknown");
    lines.push(t("enclave.delivery.status", &[("status", &status)]));
    let facts_lines = format_facts(job.get("facts"));
    if facts_lines.is_empty() {
        lines.push(t("enclave.delivery.no_facts", &[]));
    } else {
        lines.extend(facts_lines);
    }
    if let Some(value) = job.get("audit_id").filter(|value| py_truthy(value)) {
        let audit_id = py_str(value);
        lines.push(t("enclave.delivery.audit_id", &[("audit_id", &audit_id)]));
    }
    if let Some(value) = job.get("error").filter(|value| py_truthy(value)) {
        let error = py_str(value);
        lines.push(t("enclave.delivery.error", &[("error", &error)]));
    }
    lines.join("\n")
}

fn format_facts(facts: Option<&Value>) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(Value::Array(facts)) = facts else {
        return lines;
    };
    for fact in facts {
        let Some(fact) = fact.as_object() else {
            continue;
        };
        let text = py_str_or_empty(fact.get("fact"));
        let evidence = match fact.get("evidence") {
            Some(Value::Array(items)) => items.iter().map(py_str).collect::<Vec<_>>().join(", "),
            _ => String::new(),
        };
        if evidence.is_empty() {
            lines.push(format!("- {text}"));
        } else {
            lines.push(t(
                "enclave.tool.fact_line",
                &[("text", &text), ("evidence", &evidence)],
            ));
        }
    }
    lines
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(value) => {
            if *value {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(value) if py_truthy(value) => py_str(value),
        _ => String::new(),
    }
}

fn py_str_or(value: Option<&Value>, fallback: &str) -> String {
    match value {
        Some(value) if py_truthy(value) => py_str(value),
        _ => fallback.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::net::UnixListener;
    use tokio::sync::Mutex;

    fn fixed_clock() -> Clock {
        let fixed = DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456+09:00").unwrap();
        Arc::new(move || fixed)
    }

    fn client_config(socket_path: &str, allowed: &[&str]) -> EnclaveClientConfig {
        EnclaveClientConfig {
            socket_path: socket_path.to_string(),
            allowed_animas: allowed.iter().map(|name| name.to_string()).collect(),
            timeout_s: 900,
        }
    }

    fn config(enabled: bool, enclaves: IndexMap<String, EnclaveClientConfig>) -> Config {
        let mut config = Config::default();
        config.enclave.enabled = enabled;
        config.enclaves = enclaves;
        config
    }

    #[test]
    fn should_start_requires_host_mode_and_configured_clients() {
        let mut enclaves = IndexMap::new();
        enclaves.insert(
            "data".to_string(),
            client_config("/tmp/x.sock", &["worker"]),
        );
        assert!(should_start_host_delivery(&config(false, enclaves.clone())));
        assert!(!should_start_host_delivery(&config(true, enclaves)));
        assert!(!should_start_host_delivery(&config(false, IndexMap::new())));
    }

    #[test]
    fn sender_names_delivery_ids_and_facts_match_v1_formats() {
        assert_eq!(safe_sender_name("data"), "enclave-data");
        assert_eq!(safe_sender_name(" Ops Team! "), "enclave-ops-team");
        assert_eq!(safe_sender_name("___"), "enclave-unknown");
        let long = "very-long-enclave-name-exceeding-limit";
        let sender = safe_sender_name(long);
        let slug = sender.strip_prefix("enclave-").unwrap_or(sender.as_str());
        assert!(slug.len() <= 23);
        assert!(sender.starts_with("enclave-"));
        assert_eq!(safe_sender_name(long), sender);

        let id = delivery_id("data", "job-1");
        assert_eq!(id.len(), 8 + 64);
        assert_eq!(
            id,
            "enclave-9b6eba2bf832218e086745410a40afca13b581d9e57d7921f632fac2580869f6"
        );
        assert_eq!(quote_path_segment("a b/c?d"), "a%20b%2Fc%3Fd");

        let job = json!({
            "case_id": "case-1",
            "job_id": "job-1",
            "status": "done",
            "facts": [
                {"fact": "fact A", "evidence": ["r1", "r2"]},
                {"fact": "fact B"},
                {},
                "ignored"
            ],
            "audit_id": "audit-1",
            "error": "broken"
        });
        let text = format_delivery(job.as_object().unwrap());
        assert_eq!(
            text,
            "case_id: case-1\njob_id: job-1\n状態: done\n- fact A（根拠: r1, r2）\n- fact B\n- \naudit_id: audit-1\nエラー: broken"
        );
        let no_facts = json!({"job_id": "j", "facts": []});
        assert_eq!(
            format_delivery(no_facts.as_object().unwrap()),
            "case_id: \njob_id: j\n状態: unknown\n事実は返されませんでした。"
        );
    }

    struct FakeGateway {
        requests: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl FakeGateway {
        async fn start(
            path: &Path,
            status: u16,
            jobs: Option<Vec<Value>>,
            ack_status: u16,
        ) -> Self {
            Self::start_with_ack_failure(path, status, jobs, ack_status, None).await
        }

        async fn start_with_ack_failure(
            path: &Path,
            status: u16,
            jobs: Option<Vec<Value>>,
            ack_status: u16,
            ack_fail_target: Option<&str>,
        ) -> Self {
            let listener = UnixListener::bind(path).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&requests);
            let ack_fail_target = ack_fail_target.map(str::to_string);
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let recorded = Arc::clone(&recorded);
                    let jobs = jobs.clone();
                    let ack_fail_target = ack_fail_target.clone();
                    tokio::spawn(async move {
                        let mut buffer = Vec::new();
                        let mut chunk = [0u8; 1024];
                        loop {
                            let Ok(n) = stream.read(&mut chunk).await else {
                                return;
                            };
                            if n == 0 {
                                break;
                            }
                            buffer.extend_from_slice(&chunk[..n]);
                            if buffer.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        let request = String::from_utf8_lossy(&buffer);
                        let first_line = request.lines().next().unwrap_or_default();
                        let mut parts = first_line.split_whitespace();
                        let method = parts.next().unwrap_or_default();
                        let target = parts.next().unwrap_or_default();
                        recorded.lock().await.push(format!("{method} {target}"));

                        let (response_status, body) = if method == "GET" {
                            if status == 500 {
                                (500u16, "{}".to_string())
                            } else {
                                (
                                    status,
                                    json!({"jobs": jobs.unwrap_or_default()}).to_string(),
                                )
                            }
                        } else if ack_status == 500
                            || status == 500
                            || ack_fail_target.as_deref() == Some(target)
                        {
                            (500u16, "{}".to_string())
                        } else {
                            (ack_status, "{\"ok\":true}".to_string())
                        };
                        let reason = if response_status == 200 { "OK" } else { "ERR" };
                        let response = format!(
                            "HTTP/1.1 {response_status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self { requests, task }
        }
    }

    impl Drop for FakeGateway {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[tokio::test]
    async fn delivers_jobs_and_warns_once_like_v1() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        let gateway_path = temp.path().join("data.sock");
        let jobs = vec![
            json!({
                "job_id": "job-1",
                "from_anima": "worker",
                "case_id": "case-1",
                "status": "done",
                "facts": [{"fact": "masked", "evidence": ["record:1"]}],
                "audit_id": "audit-1"
            }),
            json!({"job_id": "job-ghost", "from_anima": "ghost", "status": "done"}),
            json!({"from_anima": "worker", "status": "done"}),
        ];
        let gateway = FakeGateway::start(&gateway_path, 200, Some(jobs), 200).await;
        let mut enclaves = IndexMap::new();
        enclaves.insert(
            "data".to_string(),
            client_config(gateway_path.to_str().unwrap(), &["worker", "ghost"]),
        );
        let mut warnings = IndexMap::new();
        let count = deliver_undelivered_once_with_clock(
            &enclaves,
            &["worker".to_string()],
            &shared,
            &mut warnings,
            None,
            Some(fixed_clock()),
        )
        .await;
        assert_eq!(count, 1);
        let id = delivery_id("data", "job-1");
        let text = std::fs::read_to_string(
            shared
                .join("inbox")
                .join("worker")
                .join(format!("{id}.json")),
        )
        .unwrap();
        let message: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(message["from_person"], "enclave-data");
        assert_eq!(message["to_person"], "worker");
        assert_eq!(message["source"], "human");
        assert_eq!(message["intent"], "report");
        assert_eq!(message["id"], id);
        assert!(message["content"].as_str().unwrap().contains("masked"));
        assert!(
            message["content"]
                .as_str()
                .unwrap()
                .contains("根拠: record:1")
        );
        assert!(message["content"].as_str().unwrap().contains("audit-1"));
        assert_eq!(
            *gateway.requests.lock().await,
            vec![
                "GET /v1/jobs?undelivered=1".to_string(),
                "POST /v1/ask/job-1/ack".to_string(),
                "POST /v1/ask/job-ghost/ack".to_string(),
            ]
        );
        assert_eq!(
            warnings
                .get("invalid-origin:data:job-ghost")
                .map(String::as_str),
            None
        );
        assert_eq!(
            warnings.get("invalid-job:data").map(String::as_str),
            Some("missing-job-id")
        );
        assert_eq!(warnings.len(), 1);

        // Second batch: job-1 is idempotent (existing inbox file), and the
        // same warnings are not duplicated.
        let count = deliver_undelivered_once_with_clock(
            &enclaves,
            &["worker".to_string()],
            &shared,
            &mut warnings,
            None,
            Some(fixed_clock()),
        )
        .await;
        assert_eq!(count, 1);
        assert_eq!(warnings.len(), 1);
    }

    #[tokio::test]
    async fn gateway_failures_and_missing_socket_are_reported() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        let failing_path = temp.path().join("failing.sock");
        let _gateway = FakeGateway::start(&failing_path, 500, None, 200).await;
        let missing_path = temp.path().join("missing.sock");
        let mut enclaves = IndexMap::new();
        enclaves.insert(
            "failing".to_string(),
            client_config(failing_path.to_str().unwrap(), &["worker"]),
        );
        enclaves.insert(
            "missing".to_string(),
            client_config(missing_path.to_str().unwrap(), &["worker"]),
        );
        let mut warnings = IndexMap::new();
        let count = deliver_undelivered_once(
            &enclaves,
            &["worker".to_string()],
            &shared,
            &mut warnings,
            None,
        )
        .await;
        assert_eq!(count, 0);
        assert_eq!(
            warnings.get("gateway:failing").map(String::as_str),
            Some("http:500")
        );
        assert_eq!(
            warnings.get("gateway:missing").map(String::as_str),
            Some("connection:ConnectError")
        );
    }

    #[tokio::test]
    async fn loop_runs_immediately_then_waits_for_stop() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        let gateway_path = temp.path().join("loop.sock");
        let gateway = FakeGateway::start(
            &gateway_path,
            200,
            Some(vec![json!({"job_id": "job-1", "from_anima": "worker"})]),
            200,
        )
        .await;
        let mut enclaves = IndexMap::new();
        enclaves.insert(
            "data".to_string(),
            client_config(gateway_path.to_str().unwrap(), &["worker"]),
        );
        let (tx, rx) = watch::channel(false);
        let mut warnings = IndexMap::new();
        let task = {
            let enclaves = enclaves.clone();
            let shared = shared.clone();
            tokio::spawn(async move {
                host_delivery_loop(
                    &enclaves,
                    &["worker".to_string()],
                    &shared,
                    rx,
                    &mut warnings,
                    Duration::from_millis(50),
                )
                .await;
                warnings
            })
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if shared
                    .join("inbox")
                    .join("worker")
                    .join(format!("{}.json", delivery_id("data", "job-1")))
                    .exists()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tx.send(true).unwrap();
        let warnings = tokio::time::timeout(Duration::from_secs(20), task)
            .await
            .unwrap()
            .unwrap();
        assert!(warnings.is_empty());
        assert!(gateway.requests.lock().await.len() >= 2);
    }

    fn collect_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_files(&path, out);
            } else if path.is_file() {
                out.push(path);
            }
        }
    }

    #[tokio::test]
    async fn golden_snapshot_matches_v1() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/system/enclave_delivery/snapshot.json");
        let expected = std::fs::read_to_string(&fixture).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let sockets = temp.path().join("sockets");
        std::fs::create_dir_all(data.join("animas").join("worker")).unwrap();
        std::fs::create_dir_all(&sockets).unwrap();

        let data_jobs = vec![
            json!({
                "job_id": "job-1",
                "from_anima": "worker",
                "case_id": "case-1",
                "status": "done",
                "facts": [
                    {"fact": "Masked fact A", "evidence": ["record:1", "record:2"]},
                    {"fact": "Second fact without evidence"}
                ],
                "audit_id": "audit-1"
            }),
            json!({
                "job_id": "job 2/特殊",
                "from_anima": "ghost",
                "case_id": "case-2",
                "status": "done",
                "facts": []
            }),
            json!({
                "job_id": "job-0",
                "from_anima": "worker",
                "case_id": "case-0",
                "status": "done",
                "facts": [{"fact": "Would overwrite existing delivery"}]
            }),
            json!({
                "job_id": "job-1",
                "from_anima": "worker",
                "case_id": "case-1",
                "status": "done",
                "facts": [{"fact": "Duplicate delivery is idempotent"}]
            }),
            json!({"from_anima": "worker", "status": "done"}),
        ];
        let ops_jobs = vec![
            json!({
                "job_id": "job-ops",
                "from_anima": "worker",
                "status": "",
                "facts": [{"fact": "Ops fact", "evidence": ["evidence:ops"]}],
                "error": "gateway failed"
            }),
            json!({
                "job_id": "job-ops-unknown",
                "from_anima": "ghost",
                "case_id": "case-ops",
                "status": "done"
            }),
        ];

        let data_sock = sockets.join("data.sock");
        let ops_sock = sockets.join("ops.sock");
        let flaky_sock = sockets.join("flaky.sock");
        let missing_sock = sockets.join("missing.sock");
        let data_gateway = FakeGateway::start(&data_sock, 200, Some(data_jobs), 200).await;
        let ops_gateway = FakeGateway::start_with_ack_failure(
            &ops_sock,
            200,
            Some(ops_jobs),
            200,
            Some("/v1/ask/job-ops-unknown/ack"),
        )
        .await;
        let flaky_gateway = FakeGateway::start(&flaky_sock, 500, None, 200).await;

        let config_value = json!({
            "locale": "ja",
            "enclave": {"enabled": false},
            "enclaves": {
                "data": {
                    "socket_path": data_sock.to_str().unwrap(),
                    "allowed_animas": ["worker", "ghost"],
                    "timeout_s": 900
                },
                "Ops Team!": {
                    "socket_path": ops_sock.to_str().unwrap(),
                    "allowed_animas": ["worker"],
                    "timeout_s": 900
                },
                "flaky": {
                    "socket_path": flaky_sock.to_str().unwrap(),
                    "allowed_animas": ["worker"],
                    "timeout_s": 900
                },
                "missing": {
                    "socket_path": missing_sock.to_str().unwrap(),
                    "allowed_animas": ["worker"],
                    "timeout_s": 900
                }
            }
        });
        std::fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&config_value).unwrap() + "\n",
        )
        .unwrap();
        let config = crate::rt::config::load_config(Some(data.as_path())).unwrap();
        assert!(!config.enclave.enabled);

        let shared = data.join("shared");
        let seed = Messenger::with_clock_arc(&shared, "enclave-data", fixed_clock()).unwrap();
        seed.send_with(
            "worker",
            "already acked content",
            SendOptions {
                intent: "report".to_string(),
                source: "human".to_string(),
                delivery_id: delivery_id("data", "job-0"),
                ..SendOptions::default()
            },
        )
        .unwrap();

        let anima_names: Vec<String> = std::fs::read_dir(data.join("animas"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .collect();
        let mut anima_names = anima_names;
        anima_names.sort();

        let mut warnings = IndexMap::new();
        let delivered_count = deliver_undelivered_once_with_clock(
            &config.enclaves,
            &anima_names,
            &shared,
            &mut warnings,
            None,
            Some(fixed_clock()),
        )
        .await;

        let warnings_value: Vec<Value> = warnings
            .iter()
            .map(|(key, state)| json!([key, state]))
            .collect();
        let mut inbox_paths = Vec::new();
        collect_files(&shared.join("inbox"), &mut inbox_paths);
        inbox_paths.sort();
        let mut inbox_files = Vec::new();
        for path in inbox_paths {
            let relative = path.strip_prefix(&data).unwrap();
            let relative = relative.to_string_lossy().replace('\\', "/");
            let content = std::fs::read_to_string(&path).unwrap();
            inbox_files.push(json!({
                "path": format!("<DATA>/{relative}"),
                "content": content
            }));
        }
        let requests = vec![
            json!({
                "enclave": "data",
                "requests": data_gateway.requests.lock().await.clone()
            }),
            json!({
                "enclave": "Ops Team!",
                "requests": ops_gateway.requests.lock().await.clone()
            }),
            json!({
                "enclave": "flaky",
                "requests": flaky_gateway.requests.lock().await.clone()
            }),
            json!({"enclave": "missing", "requests": Vec::<String>::new()}),
        ];
        let mut snapshot = Map::new();
        snapshot.insert("delivered_count".to_string(), json!(delivered_count));
        snapshot.insert("warnings".to_string(), json!(warnings_value));
        snapshot.insert("inbox_files".to_string(), json!(inbox_files));
        snapshot.insert("requests".to_string(), json!(requests));
        let actual = serde_json::to_string_pretty(&Value::Object(snapshot)).unwrap() + "\n";
        assert_eq!(
            actual, expected,
            "enclave delivery snapshot differs from v1"
        );
    }
}
