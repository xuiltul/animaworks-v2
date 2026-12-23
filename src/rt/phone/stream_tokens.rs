//! Port of v1 `core/phone/stream_tokens.py`: one-shot Media Stream tokens
//! keyed by Twilio CallSid. PH1 only issues/revokes them for `/pin` and
//! `/status`; PH2 consumes them on `/stream`.
use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;

fn default_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

struct Entry {
    call_sid: String,
    expires_at: f64,
}

struct Inner {
    items: HashMap<String, Entry>,
    order: VecDeque<String>,
}

pub struct PhoneStreamTokenStore {
    ttl_seconds: f64,
    max_items: usize,
    clock: std::sync::Arc<dyn Fn() -> f64 + Send + Sync>,
    inner: Mutex<Inner>,
}

impl PhoneStreamTokenStore {
    pub fn new(ttl_seconds: f64, max_items: usize) -> Self {
        assert!(ttl_seconds > 0.0, "ttl_seconds must be positive");
        assert!(max_items >= 1, "max_items must be positive");
        Self {
            ttl_seconds,
            max_items,
            clock: std::sync::Arc::new(default_clock),
            inner: Mutex::new(Inner {
                items: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    pub fn issue(&self, call_sid: &str) -> Result<String, String> {
        if call_sid.is_empty() {
            return Err("CallSid is required".to_string());
        }
        let mut token = token_urlsafe(32);
        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            while inner.items.contains_key(&token) {
                token = token_urlsafe(32);
            }
        }
        self.issue_with_token(call_sid, &token)
    }

    /// Insert a caller-supplied token (used by deterministic fixture tests).
    pub fn issue_with_token(&self, call_sid: &str, token: &str) -> Result<String, String> {
        if call_sid.is_empty() {
            return Err("CallSid is required".to_string());
        }
        if token.is_empty() {
            return Err("token is required".to_string());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        while inner.items.len() >= self.max_items {
            let oldest = inner
                .items
                .iter()
                .min_by(|a, b| a.1.expires_at.total_cmp(&b.1.expires_at))
                .map(|(t, _)| t.clone());
            let Some(oldest) = oldest else { break };
            inner.items.remove(&oldest);
            if let Some(pos) = inner.order.iter().position(|t| t == &oldest) {
                inner.order.remove(pos);
            }
        }
        let expires_at = (self.clock)() + self.ttl_seconds;
        inner.items.insert(
            token.to_string(),
            Entry {
                call_sid: call_sid.to_string(),
                expires_at,
            },
        );
        inner.order.push_back(token.to_string());
        Ok(token.to_string())
    }

    /// Consume a token once; a mismatched CallSid does not consume it.
    pub fn consume(&self, token: &str, call_sid: &str) -> bool {
        if token.is_empty() || call_sid.is_empty() {
            return false;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = inner.items.get(token) else {
            return false;
        };
        if entry.expires_at <= (self.clock)() {
            inner.items.remove(token);
            if let Some(pos) = inner.order.iter().position(|t| t == token) {
                inner.order.remove(pos);
            }
            return false;
        }
        if entry.call_sid != call_sid {
            return false;
        }
        inner.items.remove(token);
        if let Some(pos) = inner.order.iter().position(|t| t == token) {
            inner.order.remove(pos);
        }
        true
    }

    pub fn revoke_for_call(&self, call_sid: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let tokens: Vec<String> = inner
            .items
            .iter()
            .filter(|(_, e)| e.call_sid == call_sid)
            .map(|(t, _)| t.clone())
            .collect();
        for token in tokens {
            inner.items.remove(&token);
            if let Some(pos) = inner.order.iter().position(|t| t == &token) {
                inner.order.remove(pos);
            }
        }
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.items.clear();
        inner.order.clear();
    }

    pub fn len(&self) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        inner.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn prune_locked(&self, inner: &mut Inner) {
        let now = (self.clock)();
        let expired: Vec<String> = inner
            .items
            .iter()
            .filter(|(_, e)| e.expires_at <= now)
            .map(|(t, _)| t.clone())
            .collect();
        for token in expired {
            inner.items.remove(&token);
            if let Some(pos) = inner.order.iter().position(|t| t == &token) {
                inner.order.remove(pos);
            }
        }
    }
}

impl Default for PhoneStreamTokenStore {
    fn default() -> Self {
        Self::new(300.0, 10_000)
    }
}

fn token_urlsafe(n: usize) -> String {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        out.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&out[..n])
}

pub static PHONE_STREAM_TOKENS: LazyLock<PhoneStreamTokenStore> =
    LazyLock::new(PhoneStreamTokenStore::default);
