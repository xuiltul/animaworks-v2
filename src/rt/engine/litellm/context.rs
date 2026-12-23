//! Port of the parts of v1 `core/prompt/context.py` `ContextTracker` used by
//! the Mode A LiteLLM loop (`executor.py:280-315`) for context threshold
//! handoff.
use serde_json::Value;
use std::path::PathBuf;

/// v1 `resolve_context_threshold`: configured threshold is relaxed for
/// smaller context windows so the percentage is roughly equivalent.
pub fn resolve_context_threshold(configured: f64, context_window: i64) -> f64 {
    if context_window >= 200_000 {
        return configured;
    }
    let scaled = 0.98 - (0.98 - configured) * (context_window as f64 / 200_000.0);
    ((scaled.min(0.98)) * 10_000.0).round() / 10_000.0
}

#[derive(Debug, Clone)]
struct PendingMeasurement {
    tokens: i64,
    ratio: f64,
    model: String,
    session_id: Option<String>,
    baseline_tokens: i64,
}

#[derive(Debug, Clone)]
pub struct ContextTracker {
    pub model: String,
    pub threshold: f64,
    pub absolute_ceiling: f64,
    pub baseline_tokens: i64,
    pub context_window: i64,
    pub context_window_overrides: std::collections::HashMap<String, i64>,
    pub anima_dir: Option<PathBuf>,
    pub session_type: String,
    pub thread_id: String,
    pub session_id: String,
    pub session_created_at: String,
    pub session_last_ratio: f64,
    last_tokens: i64,
    last_ratio: f64,
    threshold_hit: bool,
    input_tokens: i64,
    output_tokens: i64,
    last_tokens_source: String,
    high_water_warned: bool,
    pending_session_measurement: Option<PendingMeasurement>,
}

impl ContextTracker {
    pub fn new(
        model: &str,
        threshold: f64,
        absolute_ceiling: f64,
        baseline_tokens: i64,
        context_window: i64,
    ) -> Self {
        let threshold = resolve_context_threshold(threshold, context_window);
        Self {
            model: model.to_string(),
            threshold,
            absolute_ceiling,
            baseline_tokens,
            context_window,
            context_window_overrides: std::collections::HashMap::new(),
            anima_dir: None,
            session_type: String::new(),
            thread_id: "default".to_string(),
            session_id: String::new(),
            session_created_at: String::new(),
            session_last_ratio: 0.0,
            last_tokens: 0,
            last_ratio: 0.0,
            threshold_hit: false,
            input_tokens: 0,
            output_tokens: 0,
            last_tokens_source: String::new(),
            high_water_warned: false,
            pending_session_measurement: None,
        }
    }

    pub fn usage_ratio(&self) -> f64 {
        self.last_ratio
    }

    pub fn threshold_exceeded(&self) -> bool {
        self.threshold_hit
    }

    pub fn last_tokens(&self) -> i64 {
        self.last_tokens
    }

    pub fn last_tokens_source(&self) -> &str {
        &self.last_tokens_source
    }

    pub fn input_tokens(&self) -> i64 {
        self.input_tokens
    }

    pub fn output_tokens(&self) -> i64 {
        self.output_tokens
    }

    /// v1 `ContextTracker._record(..., set_baseline=True, persist=True)`.
    /// Returns true when the threshold was crossed on this measurement.
    pub fn record(&mut self, tokens: i64, source: &str, set_baseline: bool) -> bool {
        self.last_tokens = tokens;
        self.last_tokens_source = source.to_string();
        let window = self.context_window.max(0);
        self.last_ratio = if window > 0 {
            tokens as f64 / window as f64
        } else {
            0.0
        };
        if set_baseline && self.baseline_tokens <= 0 && tokens > 0 {
            self.baseline_tokens = tokens;
        }
        if self.anima_dir.is_some() && !self.session_type.is_empty() {
            self.pending_session_measurement = Some(PendingMeasurement {
                tokens,
                ratio: self.last_ratio,
                model: self.model.clone(),
                session_id: if self.session_id.is_empty() {
                    None
                } else {
                    Some(self.session_id.clone())
                },
                baseline_tokens: self.baseline_tokens,
            });
        }
        let headroom = window - self.baseline_tokens;
        let fill_ratio = if self.baseline_tokens <= 0 || headroom < 8_000 {
            self.last_ratio
        } else {
            ((tokens - self.baseline_tokens).max(0) as f64) / headroom as f64
        };
        let fill_hit = fill_ratio >= self.threshold;
        let ceiling_hit = self.last_ratio >= self.absolute_ceiling;
        if self.threshold_hit || (!fill_hit && !ceiling_hit) {
            return false;
        }
        self.threshold_hit = true;
        true
    }

    /// v1 `ContextTracker.update_from_usage`: uses input tokens only.
    /// v1 `ContextTracker.reset()` before a stream retry/fallback.
    pub fn reset(&mut self) {
        self.last_ratio = 0.0;
        self.threshold_hit = false;
        self.input_tokens = 0;
        self.output_tokens = 0;
        self.baseline_tokens = 0;
        self.last_tokens = 0;
        self.high_water_warned = false;
        self.last_tokens_source.clear();
        self.pending_session_measurement = None;
    }

    pub fn update_from_usage(&mut self, input_tokens: u64, output_tokens: u64) -> bool {
        self.input_tokens = input_tokens as i64;
        self.output_tokens = output_tokens as i64;
        self.high_water_warned = false;
        self.record(input_tokens as i64, "usage", true)
    }

    /// v1 `ContextTracker.update_from_message_start`: counts input plus prompt-cache
    /// creation and read tokens as the current request's context size.
    pub fn update_from_message_start(&mut self, usage: Option<&Value>) -> bool {
        let Some(object) = usage.and_then(Value::as_object).filter(|o| !o.is_empty()) else {
            return false;
        };
        fn token(object: &serde_json::Map<String, Value>, key: &str) -> u64 {
            match object.get(key) {
                Some(Value::Number(n)) => n
                    .as_u64()
                    .or_else(|| n.as_i64().filter(|v| *v >= 0).map(|v| v as u64))
                    .or_else(|| n.as_f64().filter(|v| *v >= 0.0).map(|v| v as u64))
                    .unwrap_or(0),
                Some(Value::String(s)) => s.parse::<u64>().unwrap_or(0),
                Some(Value::Bool(b)) => u64::from(*b),
                _ => 0,
            }
        }
        let actual = token(object, "input_tokens")
            + token(object, "cache_creation_input_tokens")
            + token(object, "cache_read_input_tokens");
        self.input_tokens = actual as i64;
        self.output_tokens = 0;
        self.high_water_warned = false;
        self.record(actual as i64, "usage", true)
    }

    /// v1 `ContextTracker.persist_session_measurement`: write the latest measurement
    /// through the Mode S Claude session state document.
    pub fn persist_session_measurement(&mut self) {
        let Some(measurement) = self.pending_session_measurement.take() else {
            return;
        };
        let Some(anima_dir) = self.anima_dir.clone() else {
            return;
        };
        if self.session_type.is_empty() {
            return;
        }
        let _ = crate::rt::engine::claude_session::record_session_measurement(
            &anima_dir,
            &self.session_type,
            &self.thread_id,
            measurement.tokens,
            measurement.ratio,
            &measurement.model,
            measurement.session_id.as_deref(),
            measurement.baseline_tokens,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_matches_v1_auto_scaling() {
        assert_eq!(resolve_context_threshold(0.5, 200_000), 0.5);
        assert_eq!(resolve_context_threshold(0.5, 100_000), 0.74);
        assert_eq!(resolve_context_threshold(0.5, 16_000), 0.9416);
        assert_eq!(resolve_context_threshold(0.7, 300_000), 0.7);
    }

    #[test]
    fn fill_ratio_uses_baseline_and_crosses_threshold_once() {
        let mut tracker = ContextTracker::new("fixture", 0.5, 0.75, 0, 200_000);
        assert!(!tracker.update_from_usage(10_000, 1));
        assert_eq!(tracker.baseline_tokens, 10_000);
        assert!(!tracker.threshold_exceeded());
        // Second update crosses the threshold and it stays exceeded afterwards.
        assert!(tracker.update_from_usage(110_000, 1));
        assert!(tracker.threshold_exceeded());
        assert!((tracker.usage_ratio() - 0.55).abs() < 1e-9);
        assert!(!tracker.update_from_usage(120_000, 1));
        assert!(tracker.threshold_exceeded());
        assert!((tracker.usage_ratio() - 0.6).abs() < 1e-9);
    }

    #[test]
    fn absolute_ceiling_triggers_even_without_baseline_breach() {
        let mut tracker = ContextTracker::new("fixture", 0.9, 0.75, 0, 100_000);
        assert!(tracker.update_from_usage(80_000, 1));
        assert!(tracker.threshold_exceeded());
    }
}
