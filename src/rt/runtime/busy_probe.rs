//! Congestion probe for self-hosted fallback models (v1
//! `core/execution/busy_probe.py`).
//!
//! A `models.json` entry may declare `busy_probe.metrics_url` (vLLM `/metrics`)
//! or `busy_probe.gate_status_url` (llm-gate `/gate/status`). The probe is
//! fail-open: any fetch/parse error reports "not busy".
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::rt::runtime::rate_guard::{Clock, SystemClock};

pub const CACHE_TTL_S: f64 = 15.0;
pub const TIMEOUT_S: f64 = 2.0;

pub type Load = (f64, f64);
pub type Fetcher = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

struct CacheEntry {
    at: f64,
    load: Option<Load>,
}

pub struct BusyProbe {
    fetch: Fetcher,
    clock: Arc<dyn Clock>,
    cache: Mutex<HashMap<String, CacheEntry>>,
}

fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn py_float(value: Option<&Value>) -> Result<f64, String> {
    match value {
        Some(Value::Number(n)) => n.as_f64().ok_or_else(|| "bad number".to_string()),
        Some(Value::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .map_err(|e| format!("bad float: {e}")),
        _ => Err("missing number".to_string()),
    }
}

fn py_float_or(value: Option<&Value>, default: f64) -> Result<f64, String> {
    match value {
        None => Ok(default),
        Some(v) => py_float(Some(v)),
    }
}

/// Sum `vllm:num_requests_running` / `waiting` across engines.
pub fn parse_vllm_load(text: &str) -> Result<Load, String> {
    let mut running = 0.0;
    let mut waiting = 0.0;
    for line in text.lines() {
        if line.starts_with("vllm:num_requests_running") {
            let tail = line
                .rsplit_once(' ')
                .ok_or_else(|| "missing value".to_string())?
                .1;
            running += tail
                .trim()
                .parse::<f64>()
                .map_err(|e| format!("bad float: {e}"))?;
        } else if line.starts_with("vllm:num_requests_waiting")
            && !line.starts_with("vllm:num_requests_waiting_by_reason")
        {
            let tail = line
                .rsplit_once(' ')
                .ok_or_else(|| "missing value".to_string())?
                .1;
            waiting += tail
                .trim()
                .parse::<f64>()
                .map_err(|e| format!("bad float: {e}"))?;
        }
    }
    Ok((running, waiting))
}

/// Return `(free_seats, waiting)` from an llm-gate `/gate/status` body.
pub fn parse_gate_load(text: &str) -> Result<Load, String> {
    let data: Value = serde_json::from_str(text).map_err(|e| format!("bad json: {e}"))?;
    let obj = data
        .as_object()
        .ok_or_else(|| "gate status is not an object".to_string())?;
    let mut free = 0.0;
    let backends = match obj.get("backends") {
        Some(Value::Array(items)) => items.as_slice(),
        Some(Value::Null) | None => &[],
        _ => return Err("backends is not a list".to_string()),
    };
    for backend in backends {
        let backend = backend
            .as_object()
            .ok_or_else(|| "backend is not an object".to_string())?;
        if py_truthy(backend.get("up")) {
            let slots = py_float_or(backend.get("slots"), 0.0)?;
            let busy = py_float_or(backend.get("busy"), 0.0)?;
            free += (slots - busy).max(0.0);
        }
    }
    let waiting = py_float_or(obj.get("waiting"), 0.0)?;
    Ok((free, waiting))
}

fn http_fetch(url: &str) -> Result<String, String> {
    // reqwest::blocking panics on a tokio worker thread, and the cycle resolves fallbacks from
    // async code, so the request runs on a short-lived thread of its own (2 s timeout).
    let url = url.to_string();
    std::thread::spawn(move || {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs_f64(TIMEOUT_S))
            .build()
            .map_err(|e| e.to_string())?;
        let response = client.get(&url).send().map_err(|e| e.to_string())?;
        response.text().map_err(|e| e.to_string())
    })
    .join()
    .map_err(|_| "busy probe request thread panicked".to_string())?
}

impl BusyProbe {
    pub fn new(fetch: Fetcher, clock: Arc<dyn Clock>) -> Self {
        Self {
            fetch,
            clock,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn http() -> Self {
        Self::new(Arc::new(http_fetch), Arc::new(SystemClock))
    }

    fn fetch_load(&self, url: &str, parse: fn(&str) -> Result<Load, String>) -> Option<Load> {
        let now = self.clock.now();
        {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = cache.get(url)
                && now - hit.at < CACHE_TTL_S
            {
                return hit.load;
            }
        }
        let load = match (self.fetch)(url) {
            Ok(text) => parse(&text).ok(),
            Err(_) => None,
        };
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(url.to_string(), CacheEntry { at: now, load });
        }
        load
    }

    /// Return true when the models.json entry's `busy_probe` reports congestion.
    pub fn is_model_busy(&self, entry: Option<&Map<String, Value>>) -> bool {
        let Some(entry) = entry else {
            return false;
        };
        let Some(Value::Object(probe)) = entry.get("busy_probe") else {
            return false;
        };
        if py_truthy(probe.get("gate_status_url")) {
            let url = match probe.get("gate_status_url") {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => return false,
            };
            let Some((free, waiting)) = self.fetch_load(&url, parse_gate_load) else {
                return false;
            };
            let max_waiting = match py_float_or(probe.get("max_waiting"), 0.0) {
                Ok(v) => v,
                Err(_) => return false,
            };
            return free <= 0.0 || waiting > max_waiting;
        }
        if !py_truthy(probe.get("metrics_url")) {
            return false;
        }
        let url = match probe.get("metrics_url") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
            None => return false,
        };
        let Some((running, waiting)) = self.fetch_load(&url, parse_vllm_load) else {
            return false;
        };
        let max_running = match py_float_or(probe.get("max_running"), 2.0) {
            Ok(v) => v,
            Err(_) => return false,
        };
        let max_waiting = match py_float_or(probe.get("max_waiting"), 0.0) {
            Ok(v) => v,
            Err(_) => return false,
        };
        running >= max_running || waiting > max_waiting
    }
}

fn default_probe() -> &'static BusyProbe {
    static PROBE: OnceLock<BusyProbe> = OnceLock::new();
    PROBE.get_or_init(BusyProbe::http)
}

/// Default process-wide probe (fail-open, 15s cache, 2s HTTP timeout).
pub fn is_model_busy(entry: Option<&Map<String, Value>>) -> bool {
    default_probe().is_model_busy(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::runtime::rate_guard::FixedClock;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(flavor = "multi_thread")]
    async fn http_fetch_is_safe_inside_the_async_runtime() {
        // Port 9 (discard) refuses the connection; the call must fail, not panic.
        assert!(http_fetch("http://127.0.0.1:9/metrics").is_err());
        let probe = BusyProbe::http();
        let entry = json!({"busy_probe": {"metrics_url": "http://127.0.0.1:9/metrics"}});
        assert!(!probe.is_model_busy(entry.as_object()));
    }

    #[test]
    fn parses_vllm_and_gate_loads() {
        let vllm = "other 1\nvllm:num_requests_running{a=\"b\"} 3\nvllm:num_requests_waiting 4\nvllm:num_requests_waiting_by_reason{x=\"y\"} 9\n";
        assert_eq!(parse_vllm_load(vllm).unwrap(), (3.0, 4.0));
        let gate = r#"{"waiting": 2, "backends": [
            {"up": true, "slots": 4, "busy": 1},
            {"up": true, "slots": 2, "busy": 10},
            {"up": false, "slots": 8, "busy": 0}
        ]}"#;
        assert_eq!(parse_gate_load(gate).unwrap(), (3.0, 2.0));
        assert!(parse_gate_load("not json").is_err());
        assert!(parse_vllm_load("vllm:num_requests_running nope").is_err());
    }

    #[test]
    fn busy_probe_metrics_gate_and_fail_open() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_fetch = calls.clone();
        let fetch: Fetcher = Arc::new(move |url: &str| {
            calls_for_fetch.fetch_add(1, Ordering::SeqCst);
            match url {
                "http://vllm/metrics" => {
                    Ok("vllm:num_requests_running 2\nvllm:num_requests_waiting 0\n".to_string())
                }
                "http://gate/status" => {
                    Ok(r#"{"waiting":0,"backends":[{"up":true,"slots":1,"busy":0}]}"#.to_string())
                }
                _ => Err("down".to_string()),
            }
        });
        let probe = BusyProbe::new(fetch, Arc::new(FixedClock(100.0)));

        let metrics =
            json!({"busy_probe": {"metrics_url": "http://vllm/metrics", "max_running": 2}})
                .as_object()
                .unwrap()
                .clone();
        assert!(probe.is_model_busy(Some(&metrics)));
        // Cached: second call does not re-fetch.
        assert!(probe.is_model_busy(Some(&metrics)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let gate =
            json!({"busy_probe": {"gate_status_url": "http://gate/status", "max_waiting": 0}})
                .as_object()
                .unwrap()
                .clone();
        // free seats = 1 > 0 and waiting 0 -> not busy.
        assert!(!probe.is_model_busy(Some(&gate)));

        let down = json!({"busy_probe": {"metrics_url": "http://down/metrics"}})
            .as_object()
            .unwrap()
            .clone();
        assert!(!probe.is_model_busy(Some(&down)));
        assert!(!probe.is_model_busy(None));
        assert!(!probe.is_model_busy(json!({"busy_probe": {}}).as_object()));
    }
}
