//! Port of v1 `core/phone/session.py`: in-memory call session state used by
//! the PH1 webhook routes (`/voice` alert flow, `/pin`, `/status`).
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    Inbound,
    Alert,
}

impl SessionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Inbound => "inbound",
            SessionKind::Alert => "alert",
        }
    }
}

#[derive(Clone, Debug)]
pub struct PhoneSession {
    pub call_sid: String,
    pub anima: String,
    pub authenticated: bool,
    pub pin_failures: i64,
    pub kind: SessionKind,
    pub alert_id: Option<String>,
    pub acknowledged: bool,
    pub alert_repeat_done: bool,
}

pub struct PhoneSessionStore {
    sessions: Mutex<HashMap<String, PhoneSession>>,
}

impl PhoneSessionStore {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn create(
        &self,
        call_sid: &str,
        anima: &str,
        kind: SessionKind,
        alert_id: Option<&str>,
    ) -> Result<PhoneSession, String> {
        if call_sid.is_empty() {
            return Err("CallSid is required".to_string());
        }
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(call_sid) {
            return Ok(existing.clone());
        }
        let session = PhoneSession {
            call_sid: call_sid.to_string(),
            anima: anima.to_string(),
            authenticated: false,
            pin_failures: 0,
            kind,
            alert_id: alert_id.map(str::to_string),
            acknowledged: false,
            alert_repeat_done: false,
        };
        map.insert(call_sid.to_string(), session.clone());
        Ok(session)
    }

    pub fn get(&self, call_sid: &str) -> Option<PhoneSession> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(call_sid)
            .cloned()
    }

    /// Mutate an existing session in place and return whether it existed.
    pub fn update<F: FnOnce(&mut PhoneSession)>(&self, call_sid: &str, f: F) -> bool {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(call_sid) {
            Some(session) => {
                f(session);
                true
            }
            None => false,
        }
    }

    pub fn discard(&self, call_sid: &str) -> Option<PhoneSession> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call_sid)
    }

    pub fn clear(&self) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn len(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for PhoneSessionStore {
    fn default() -> Self {
        Self::new()
    }
}

pub static PHONE_SESSIONS: LazyLock<PhoneSessionStore> = LazyLock::new(PhoneSessionStore::new);
