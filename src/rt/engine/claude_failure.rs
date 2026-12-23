//! SDK failure envelope recognition and v1 error classification parity.
use std::time::Duration;

use serde_json::Value;

use super::Failure;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    Auth,
    Billing,
    QuotaExhausted,
    RateLimit,
    Overloaded,
    ContextOverflow,
    PayloadTooLarge,
    ContentPolicy,
    Timeout,
    Network,
    ServerError,
    InvalidRequest,
    ModelUnavailable,
    Unknown,
}

const QUOTA: &[&str] = &[
    "usagelimitexceeded",
    "usage limit exceeded",
    "hit your usage limit",
    "usage limit reached",
    "usage balance exhausted",
    "weekly limit",
    "usage_limit_reached",
    "limit. switch to another model",
    "limit_message, to continue",
    "quota exceeded",
    "insufficient_quota",
    "exceeded your current quota",
];
const CONTENT_POLICY: &[&str] = &[
    "flagged for possible cybersecurity risk",
    "trusted access for cyber",
    "violates our usage policies",
    "violates openai's usage policies",
    "your request was flagged by",
    "prompt was flagged by our safety",
    "responses cannot be generated due to safety",
    "content_filter",
    "responsibleaipolicyviolation",
];
const OVERLOADED: &[&str] = &[
    "overloaded",
    "temporarily overloaded",
    "server is overloaded",
    "service is overloaded",
    "currently overloaded",
    "at capacity",
    "over capacity",
];
const RATE_LIMIT: &[&str] = &[
    "rate limit",
    "rate_limit",
    "too many requests",
    "throttled",
    "throttlingexception",
    "requests per minute",
    "tokens per minute",
    "requests per day",
    "resource_exhausted",
    "please retry after",
    "try again in",
];
const BILLING: &[&str] = &[
    "insufficient credits",
    "insufficient balance",
    "credit balance",
    "credits exhausted",
    "payment required",
    "billing hard limit",
    "account is deactivated",
    "out of funds",
    "balance_depleted",
];
const CONTEXT: &[&str] = &[
    "context length",
    "context size",
    "maximum context",
    "context window",
    "token limit",
    "too many tokens",
    "reduce the length",
    "prompt is too long",
    "prompt exceeds max length",
    "context_length_exceeded",
    "maximum number of tokens",
    "input is too long",
    "max_model_len",
];
const VALIDATION: &[&str] = &[
    "unknown parameter",
    "unsupported parameter",
    "unrecognized request argument",
    "invalid_request_error",
    "unknown_parameter",
    "unsupported_parameter",
];
const MODEL_UNAVAILABLE: &[&str] = &[
    "invalid model selection",
    "is not recognized as a known model",
];
const AUTH: &[&str] = &[
    "missing credentials",
    "invalid api key",
    "invalid_api_key",
    "authentication",
    "unauthorized",
    "forbidden",
    "invalid token",
    "token expired",
    "token revoked",
    "access denied",
    "permission denied",
];
const TIMEOUT: &[&str] = &["timed out", "timeout", "deadline exceeded"];
const NETWORK: &[&str] = &[
    "connectionrefused",
    "econnrefused",
    "connection reset",
    "connection refused",
    "connection aborted",
    "connection error",
    "server disconnected",
    "broken pipe",
    "peer closed connection",
    "network is unreachable",
    "name resolution",
    "temporary failure in name resolution",
];

fn any_in(msg: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| msg.contains(pattern))
}

fn is_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn at_boundary(text: &str, byte_index: usize) -> bool {
    text[byte_index..]
        .chars()
        .next()
        .is_none_or(|ch| !is_word(ch))
}

fn detect_cli_error_envelope(text: &str) -> Option<String> {
    let body = text.trim();
    let lower = body.to_lowercase();
    if let Some(after) = lower.strip_prefix("api error:") {
        let rest = after.trim_start();
        let matched = [
            "connectionrefused",
            "econnrefused",
            "connection error",
            "unable to connect",
        ]
        .iter()
        .find(|prefix| rest.starts_with(**prefix) && at_boundary(rest, prefix.len()))
        .is_some()
            || {
                let bytes = rest.as_bytes();
                bytes.len() >= 3
                    && matches!(bytes[0], b'4' | b'5')
                    && bytes[1].is_ascii_digit()
                    && bytes[2].is_ascii_digit()
                    && at_boundary(rest, 3)
            };
        if matched {
            return Some(body.to_string());
        }
    }
    if body.starts_with("Failed to authenticate.") && body.contains("API Error:") {
        return Some(body.to_string());
    }
    if let Some(middle) = body
        .strip_prefix("You've reached your ")
        .and_then(|s| s.strip_suffix(" limit. Switch to another model."))
    {
        let len = middle.chars().count();
        if (1..=64).contains(&len) && !middle.contains('\n') {
            return Some(body.to_string());
        }
    }
    None
}

fn parse_retry_after_lower(msg: &str) -> Option<f64> {
    let phrases = ["please retry after", "try again in", "retry after"];
    let mut found: Option<(usize, usize)> = None;
    for phrase in phrases {
        if let Some(pos) = msg.find(phrase) {
            let end = pos + phrase.len();
            if found.is_none_or(|(start, _)| pos < start) {
                found = Some((pos, end));
            }
        }
    }
    let (_, mut index) = found?;
    let bytes = msg.as_bytes();
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let number_start = index;
    let mut saw_digit = false;
    while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
        if bytes[index].is_ascii_digit() {
            saw_digit = true;
        }
        index += 1;
    }
    if !saw_digit {
        return None;
    }
    let value: f64 = msg[number_start..index].parse().ok()?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let rest = &msg[index..];
    let unit_len = if rest.starts_with("ms") || rest.starts_with("msec") {
        2
    } else if rest.starts_with("minutes") {
        7
    } else if rest.starts_with("minute") {
        6
    } else if rest.starts_with("seconds") {
        7
    } else if rest.starts_with("second") {
        6
    } else if rest.starts_with('s') || rest.starts_with('m') {
        1
    } else {
        0
    };
    let unit = &rest[..unit_len];
    if unit.starts_with("ms") {
        Some(value / 1000.0)
    } else if unit.starts_with('m') {
        Some(value * 60.0)
    } else {
        Some(value)
    }
}

fn classify_by_status(status: u16, msg: &str, _retry_after: Option<f64>) -> Reason {
    if any_in(msg, QUOTA) {
        return Reason::QuotaExhausted;
    }
    match status {
        401 | 403 => {
            if status == 403 && any_in(msg, BILLING) {
                Reason::Billing
            } else {
                Reason::Auth
            }
        }
        402 => {
            if any_in(msg, RATE_LIMIT) {
                Reason::RateLimit
            } else {
                Reason::Billing
            }
        }
        413 => Reason::PayloadTooLarge,
        429 => {
            if any_in(msg, OVERLOADED) {
                Reason::Overloaded
            } else if any_in(msg, RATE_LIMIT) {
                Reason::RateLimit
            } else if any_in(msg, BILLING) {
                Reason::Billing
            } else {
                Reason::RateLimit
            }
        }
        400 => {
            if any_in(msg, QUOTA) {
                Reason::QuotaExhausted
            } else if any_in(msg, VALIDATION) {
                Reason::InvalidRequest
            } else if any_in(msg, CONTEXT) {
                Reason::ContextOverflow
            } else if any_in(msg, OVERLOADED) {
                Reason::Overloaded
            } else if any_in(msg, RATE_LIMIT) {
                Reason::RateLimit
            } else if any_in(msg, BILLING) {
                Reason::Billing
            } else {
                Reason::InvalidRequest
            }
        }
        500 | 502 => {
            if any_in(msg, VALIDATION) {
                Reason::InvalidRequest
            } else if any_in(msg, CONTEXT) {
                Reason::ContextOverflow
            } else {
                Reason::ServerError
            }
        }
        503 | 529 => {
            if any_in(msg, CONTEXT) {
                Reason::ContextOverflow
            } else {
                Reason::Overloaded
            }
        }
        status if (400..=499).contains(&status) => Reason::InvalidRequest,
        status if (500..=599).contains(&status) => Reason::ServerError,
        _ => Reason::Unknown,
    }
}

fn classify_by_message(msg: &str) -> Option<Reason> {
    if any_in(msg, QUOTA) {
        Some(Reason::QuotaExhausted)
    } else if any_in(msg, OVERLOADED) {
        Some(Reason::Overloaded)
    } else if any_in(msg, RATE_LIMIT) {
        Some(Reason::RateLimit)
    } else if any_in(msg, BILLING) {
        Some(Reason::Billing)
    } else if any_in(msg, CONTEXT) {
        Some(Reason::ContextOverflow)
    } else if any_in(msg, MODEL_UNAVAILABLE) {
        Some(Reason::ModelUnavailable)
    } else if any_in(msg, AUTH) {
        Some(Reason::Auth)
    } else if any_in(msg, TIMEOUT) {
        Some(Reason::Timeout)
    } else if any_in(msg, NETWORK) {
        Some(Reason::Network)
    } else {
        None
    }
}

fn leading_status(body: &str) -> Option<u16> {
    let trimmed = body.trim_start();
    let lower: String = trimmed.chars().take(16).collect::<String>().to_lowercase();
    if !lower.starts_with("api error:") {
        return None;
    }
    let after = trimmed.get("api error:".len()..)?;
    let rest = after.trim_start();
    let bytes = rest.as_bytes();
    if bytes.len() >= 3
        && matches!(bytes[0], b'4' | b'5')
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && at_boundary(rest, 3)
    {
        return rest[..3].parse().ok();
    }
    None
}

pub(crate) fn classify_message(message: &str) -> (Reason, Option<Duration>) {
    let body = message.trim();
    if body.is_empty() {
        return (Reason::Unknown, None);
    }
    let lower = body.to_lowercase();
    if any_in(&lower, CONTENT_POLICY) {
        return (Reason::ContentPolicy, None);
    }
    let status = leading_status(body);
    let retry_seconds = parse_retry_after_lower(&lower);
    if status.is_some() && any_in(&lower, QUOTA) {
        return (
            Reason::QuotaExhausted,
            retry_seconds.map(Duration::from_secs_f64),
        );
    }
    let reason = if let Some(status) = status {
        classify_by_status(status, &lower, retry_seconds)
    } else {
        classify_by_message(&lower).unwrap_or(Reason::Unknown)
    };
    let status_400_without_retry = status == Some(400);
    let retry_after =
        if matches!(reason, Reason::RateLimit | Reason::Overloaded) && !status_400_without_retry {
            retry_seconds.map(Duration::from_secs_f64)
        } else {
            None
        };
    (reason, retry_after)
}

pub(crate) fn failure_from_message(message: &str) -> Failure {
    let (reason, retry_after) = classify_message(message);
    match reason {
        Reason::QuotaExhausted | Reason::RateLimit => Failure::RateLimited { retry_after },
        Reason::Overloaded => Failure::Busy,
        Reason::Auth
        | Reason::Billing
        | Reason::ModelUnavailable
        | Reason::ServerError
        | Reason::Network => Failure::Unavailable,
        Reason::Timeout => Failure::Timeout,
        Reason::ContentPolicy
        | Reason::PayloadTooLarge
        | Reason::ContextOverflow
        | Reason::InvalidRequest
        | Reason::Unknown => Failure::Other(message.trim().to_string()),
    }
}

pub(crate) fn sdk_failure_text(
    result: Option<&Value>,
    text: &str,
    assistant_error: Option<&str>,
) -> Option<String> {
    let mut details: Vec<String> = Vec::new();
    if let Some(result) = result {
        if let Some(errors) = result.get("errors").and_then(Value::as_array) {
            details.extend(errors.iter().filter_map(Value::as_str).map(str::to_string));
        }
        if let Some(result_text) = result.get("result").and_then(Value::as_str) {
            let stripped = result_text.trim();
            if !stripped.is_empty() {
                details.push(stripped.to_string());
            }
        }
    }
    let subtype = result
        .and_then(|r| r.get("subtype"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_error = result
        .and_then(|r| r.get("is_error"))
        .and_then(Value::as_bool)
        == Some(true);
    let explicit_error =
        is_error || subtype.starts_with("error_") || assistant_error.is_some_and(|s| !s.is_empty());
    if explicit_error {
        let detail = if !details.is_empty() {
            details.join("\n")
        } else if !text.trim().is_empty() {
            text.trim().to_string()
        } else if let Some(error) = assistant_error.filter(|s| !s.is_empty()) {
            error.to_string()
        } else if !subtype.is_empty() {
            subtype.to_string()
        } else {
            "SDKError".to_string()
        };
        let status = match assistant_error {
            Some("authentication_failed") => Some(401),
            Some("billing_error") => Some(402),
            Some("rate_limit") => Some(429),
            Some("invalid_request") => Some(400),
            Some("server_error") => Some(500),
            _ => None,
        };
        if let Some(status) = status {
            return Some(format!(
                "API Error: {status} ({})\n{detail}",
                assistant_error.unwrap_or("")
            ));
        }
        return Some(detail);
    }
    detect_cli_error_envelope(text)
}

pub(crate) fn detect_sdk_auth_failure(text: &str) -> Option<String> {
    let body = text.trim();
    if body.is_empty() {
        return None;
    }
    let folded = body.to_lowercase();
    let markers = [
        "failed to authenticate",
        "invalid authentication credentials",
        "authentication_error",
        "not authenticated",
    ];
    if !markers.iter().any(|m| folded.contains(m)) {
        return None;
    }
    if !["401", "api error", "unauthorized", "auth"]
        .iter()
        .any(|m| folded.contains(m))
    {
        return None;
    }
    Some(body.to_string())
}
