//! In-memory per-session confirmation keys for `POST /api/internal/call-human/confirm`
//! (v1 `core/notification/__init__.py` `CallHumanKeys`).

use std::sync::Arc;

const MAX_SESSIONS: usize = 256;

/// Generates one key (production: 4 random bytes as 8 lowercase hex chars).
pub type CallHumanKeyGenerator = Arc<dyn Fn() -> String + Send + Sync>;

/// Ordered session-key store. Python `dict` insertion order is preserved on
/// updates, so a repeated `check` for an existing slot does not move it.
pub struct CallHumanKeys {
    entries: Vec<((String, String), String)>,
    generator: CallHumanKeyGenerator,
}

impl Default for CallHumanKeys {
    fn default() -> Self {
        Self::new()
    }
}

impl CallHumanKeys {
    pub fn new() -> Self {
        Self::with_generator(Arc::new(random_key))
    }

    pub fn with_generator(generator: CallHumanKeyGenerator) -> Self {
        Self {
            entries: Vec::new(),
            generator,
        }
    }

    /// Return `None` when `sha` matches the slot key, else the key to hand out.
    pub fn check(&mut self, anima_name: &str, session_id: &str, sha: &str) -> Option<String> {
        let slot = (anima_name.to_string(), session_id.to_string());
        let key = match self
            .entries
            .iter()
            .find(|(existing, _)| *existing == slot)
            .map(|(_, key)| key.clone())
        {
            Some(key) => key,
            None => {
                if self.entries.len() >= MAX_SESSIONS {
                    self.entries.remove(0);
                }
                let key = (self.generator)();
                self.entries.push((slot, key.clone()));
                key
            }
        };
        if sha.trim().to_lowercase() == key {
            None
        } else {
            Some(key)
        }
    }
}

fn random_key() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 4];
    rng.fill(&mut bytes).expect("secure random bytes");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::CallHumanKeys;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn check_keeps_existing_slot_and_evicts_oldest_at_cap() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let mut keys = CallHumanKeys::with_generator(Arc::new(move || {
            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
            format!("{n:08x}")
        }));

        assert_eq!(keys.check("alice", "s0", "").as_deref(), Some("00000001"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(keys.check("alice", "s0", "  00000001 "), None);
        assert_eq!(
            keys.check("alice", "s0", "ffffffff").as_deref(),
            Some("00000001")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        for index in 1..=255 {
            let session = format!("s{index}");
            let issued = keys.check("alice", &session, "").unwrap();
            assert_eq!(issued, format!("{:08x}", index + 1));
        }
        assert_eq!(keys.entries.len(), 256);
        assert_eq!(keys.entries[0].0, ("alice".to_string(), "s0".to_string()));

        assert_eq!(keys.check("bob", "other", "").as_deref(), Some("00000101"));
        assert_eq!(keys.entries.len(), 256);
        assert_eq!(keys.entries[0].0, ("alice".to_string(), "s1".to_string()));
        assert_eq!(
            keys.entries[255].0,
            ("bob".to_string(), "other".to_string())
        );
    }
}
