//! Port of v1 `core/phone/audio_store.py`: short-lived in-memory storage for
//! generated phone audio.
use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;

type Clock = std::sync::Arc<dyn Fn() -> f64 + Send + Sync>;

fn default_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

struct Entry {
    data: Vec<u8>,
    expires_at: f64,
}

struct Inner {
    items: HashMap<String, Entry>,
    order: VecDeque<String>,
}

pub struct AudioStore {
    ttl_seconds: f64,
    max_items: usize,
    clock: Clock,
    inner: Mutex<Inner>,
}

impl AudioStore {
    pub fn new(ttl_seconds: f64, max_items: usize, clock: Option<Clock>) -> Self {
        assert!(ttl_seconds > 0.0, "ttl_seconds must be positive");
        assert!(max_items >= 1, "max_items must be at least one");
        Self {
            ttl_seconds,
            max_items,
            clock: clock.unwrap_or_else(|| std::sync::Arc::new(default_clock)),
            inner: Mutex::new(Inner {
                items: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    pub fn put(&self, data: &[u8]) -> Result<String, String> {
        if data.is_empty() {
            return Err("audio data must not be empty".to_string());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let mut token = token_urlsafe(24);
        while inner.items.contains_key(&token) {
            token = token_urlsafe(24);
        }
        let expires_at = (self.clock)() + self.ttl_seconds;
        inner.items.insert(
            token.clone(),
            Entry {
                data: data.to_vec(),
                expires_at,
            },
        );
        inner.order.push_back(token.clone());
        while inner.items.len() > self.max_items {
            if let Some(oldest) = inner.order.pop_front() {
                inner.items.remove(&oldest);
            }
        }
        Ok(token)
    }

    pub fn get(&self, token: &str) -> Option<Vec<u8>> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.prune_locked(&mut inner);
        let data = inner.items.get(token).map(|e| e.data.clone())?;
        if let Some(pos) = inner.order.iter().position(|t| t == token) {
            inner.order.remove(pos);
            inner.order.push_back(token.to_string());
        }
        Some(data)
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

impl Default for AudioStore {
    fn default() -> Self {
        Self::new(3600.0, 512, None)
    }
}

/// `secrets.token_urlsafe(n)` equivalent: base64url (no padding) of n bytes.
fn token_urlsafe(n: usize) -> String {
    let mut bytes = Vec::with_capacity(n);
    while bytes.len() < n {
        bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes[..n])
}

pub static PHONE_AUDIO_STORE: LazyLock<AudioStore> = LazyLock::new(AudioStore::default);
