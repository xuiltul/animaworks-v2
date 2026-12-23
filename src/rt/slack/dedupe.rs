//! Slack handler duplicate-ts suppression (v1 `_is_duplicate_ts`).
use indexmap::IndexMap;

const DEDUP_TTL_SEC: f64 = 10.0;

#[derive(Debug, Default)]
pub struct DedupState {
    recent: IndexMap<String, f64>,
}

impl DedupState {
    pub fn is_duplicate_ts(&mut self, handler_name: &str, ts: &str, now: f64) -> bool {
        while let Some((_, seen_at)) = self.recent.first() {
            if *seen_at < now - DEDUP_TTL_SEC {
                self.recent.shift_remove_index(0);
            } else {
                break;
            }
        }
        let key = if handler_name.is_empty() {
            ts.to_string()
        } else {
            format!("{handler_name}:{ts}")
        };
        if self.recent.contains_key(&key) {
            return true;
        }
        self.recent.insert(key, now);
        false
    }

    pub fn snapshot_keys(&self, now: f64) -> Vec<String> {
        self.recent
            .iter()
            .filter(|(_, seen_at)| **seen_at >= now - DEDUP_TTL_SEC)
            .map(|(key, _)| key.clone())
            .collect()
    }
}

/// v1 `_is_duplicate_ts(ts, handler_name)` using shared state storage.
pub fn is_duplicate_ts(
    state: &std::sync::Arc<std::sync::Mutex<DedupState>>,
    handler_name: &str,
    ts: &str,
    now: f64,
) -> bool {
    state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_duplicate_ts(handler_name, ts, now)
}
