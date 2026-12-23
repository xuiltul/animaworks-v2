//! Token usage logger and aggregator, ported from v1
//! `core/usage/token_usage.py` (logging, pricing, aggregation, rollup) and
//! `core/platform/state_writer.py` (`log_token_usage` / `save_token_usage_rollup`).

use std::collections::BTreeMap;
use std::fs::{OpenOptions, read_dir};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate};
use serde_json::{Map, Value, json};

use crate::rt::locks::{locked_path, sibling_lock_path};
use crate::rt::state::{
    JsonWriteOptions, atomic_write_json_opts, format_iso, serialize_json_compact, today_local,
};

/// Input for one v1 `TokenUsageLogger._build_entry` / `log` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenUsageInput {
    pub model: String,
    pub trigger: String,
    pub mode: String,
    pub auth: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub turns: i64,
    pub chains: i64,
    pub duration_ms: i64,
}

type PricingTable = std::collections::HashMap<String, std::collections::HashMap<String, f64>>;

fn default_pricing() -> &'static PricingTable {
    static PRICING: OnceLock<PricingTable> = OnceLock::new();
    PRICING.get_or_init(|| {
        let entries: Vec<(&str, [f64; 4])> = vec![
            ("claude-fable-5", [10.0, 50.0, 0.25, 12.5]),
            ("claude-opus-5-5", [4.0, 20.0, 0.20, 5.0]),
            ("claude-opus-5", [5.0, 25.0, 0.50, 6.25]),
            ("claude-sonnet-5-5", [2.0, 10.0, 0.20, 2.5]),
            ("claude-sonnet-5", [2.0, 10.0, 0.20, 2.5]),
            ("claude-opus-4-8", [5.0, 25.0, 0.50, 6.25]),
            ("claude-opus-4-7", [5.0, 25.0, 0.50, 6.25]),
            ("claude-opus-4-6", [5.0, 25.0, 0.50, 6.25]),
            ("claude-sonnet-4-6", [3.0, 15.0, 0.30, 3.75]),
            ("claude-sonnet-4", [3.0, 15.0, 0.30, 3.75]),
            ("claude-opus-4", [15.0, 75.0, 1.50, 18.75]),
            ("claude-opus-4-5", [5.0, 25.0, 0.50, 6.25]),
            ("claude-sonnet-4-5", [3.0, 15.0, 0.30, 3.75]),
            ("claude-haiku-4-5", [1.0, 5.0, 0.10, 1.25]),
            ("claude-haiku-3-5", [0.80, 4.0, 0.08, 1.0]),
            ("gpt-6-luna", [0.20, 1.20, 0.02, 0.20]),
            ("gpt-4.1", [2.0, 8.0, 0.50, 2.0]),
            ("gpt-4.1-mini", [0.40, 1.60, 0.10, 0.40]),
            ("gpt-4o", [2.50, 10.0, 1.25, 2.50]),
            ("gpt-4o-mini", [0.15, 0.60, 0.075, 0.15]),
            ("gemini-2.5-pro", [1.25, 10.0, 0.315, 1.25]),
            ("gemini-2.5-flash", [0.15, 0.60, 0.0375, 0.15]),
        ];
        entries
            .into_iter()
            .map(|(name, [input, output, cache_read, cache_write])| {
                let mut row = std::collections::HashMap::new();
                row.insert("input".to_string(), input);
                row.insert("output".to_string(), output);
                row.insert("cache_read".to_string(), cache_read);
                row.insert("cache_write".to_string(), cache_write);
                (name.to_string(), row)
            })
            .collect()
    })
}

fn parse_pricing_table(value: &Value) -> Option<PricingTable> {
    let root = value.as_object()?;
    let mut table = PricingTable::new();
    for (model, row) in root {
        let row_obj = row.as_object()?;
        let mut fields = std::collections::HashMap::new();
        for (field, raw) in row_obj {
            fields.insert(field.clone(), raw.as_f64()?);
        }
        table.insert(model.clone(), fields);
    }
    Some(table)
}

fn round_python(value: f64, digits: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    // CPython `round(float, digits)` rounds the exact decimal value
    // (ties-to-even). Rust's fixed-precision float formatter does the same;
    // parsing it back gives the same IEEE-754 value as Python.
    format!("{value:.digits$}").parse::<f64>().unwrap_or(value)
}

fn round_python_6(value: f64) -> f64 {
    round_python(value, 6)
}

fn io_other(err: impl std::fmt::Display) -> io::Error {
    io::Error::other(err.to_string())
}

#[derive(Default)]
struct SummaryBucket {
    sessions: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    cost_usd: f64,
    unknown_pricing_sessions: i64,
}

impl SummaryBucket {
    fn update(
        &mut self,
        input: i64,
        output: i64,
        cache_read: i64,
        cache_write: i64,
        cost: f64,
        unknown_pricing: bool,
    ) {
        self.sessions += 1;
        self.input_tokens += input;
        self.output_tokens += output;
        self.cache_read_tokens += cache_read;
        self.cache_write_tokens += cache_write;
        self.cost_usd = round_python_6(self.cost_usd + cost);
        self.unknown_pricing_sessions += i64::from(unknown_pricing);
    }

    fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("sessions".into(), json!(self.sessions));
        out.insert("input_tokens".into(), json!(self.input_tokens));
        out.insert("output_tokens".into(), json!(self.output_tokens));
        out.insert("cache_read_tokens".into(), json!(self.cache_read_tokens));
        out.insert("cache_write_tokens".into(), json!(self.cache_write_tokens));
        out.insert("cost_usd".into(), json!(self.cost_usd));
        out.insert(
            "unknown_pricing_sessions".into(),
            json!(self.unknown_pricing_sessions),
        );
        out.insert(
            "cost_is_partial".into(),
            json!(self.unknown_pricing_sessions > 0),
        );
        Value::Object(out)
    }
}

/// Append-only token-usage logger for one anima.
pub struct TokenUsageLogger {
    anima_dir: PathBuf,
    data_dir: PathBuf,
    pricing: OnceLock<PricingTable>,
}

impl TokenUsageLogger {
    pub fn new(anima_dir: &Path, data_dir: &Path) -> Self {
        Self {
            anima_dir: anima_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            pricing: OnceLock::new(),
        }
    }

    pub fn anima_dir(&self) -> &Path {
        &self.anima_dir
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn usage_dir(&self) -> PathBuf {
        self.anima_dir.join("token_usage")
    }

    fn pricing_table(&self) -> &PricingTable {
        self.pricing.get_or_init(|| {
            let custom = self.data_dir.join("pricing.json");
            if custom.is_file()
                && let Ok(text) = std::fs::read_to_string(&custom)
                && let Ok(value) = serde_json::from_str::<Value>(&text)
                && let Some(table) = parse_pricing_table(&value)
            {
                return table;
            }
            default_pricing().clone()
        })
    }

    /// v1 `_input_includes_cache`: Codex/OpenAI-style usage reports cached input
    /// as a subset of `input_tokens`; Anthropic reports it separately.
    pub fn input_includes_cache(model: &str, mode: &str) -> bool {
        if mode.to_lowercase() == "c"
            || model.starts_with("codex/")
            || model.starts_with("openai-codex/")
        {
            return true;
        }
        let bare = model.rsplit('/').next().unwrap_or(model);
        bare.starts_with("gpt-")
    }

    fn resolve_pricing(&self, model: &str) -> Option<&std::collections::HashMap<String, f64>> {
        let table = self.pricing_table();
        let mut bare = model.rsplit('/').next().unwrap_or(model);
        let bytes = bare.as_bytes();
        if bytes.len() > 12
            && bytes[0].is_ascii_lowercase()
            && bytes[1].is_ascii_lowercase()
            && bare[2..].starts_with(".anthropic.")
        {
            bare = &bare["XX.anthropic.".len()..];
        }
        table
            .iter()
            .filter(|(prefix, _)| bare.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, row)| row)
    }

    /// v1 `estimate_cost` (USD).
    pub fn estimate_cost(
        &self,
        model: &str,
        mode: &str,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_write_tokens: i64,
    ) -> f64 {
        let Some(pricing) = self.resolve_pricing(model) else {
            return 0.0;
        };
        let mut billable_input = input_tokens;
        if Self::input_includes_cache(model, mode) {
            billable_input = (input_tokens - cache_read_tokens - cache_write_tokens).max(0);
        }
        let get = |key: &str| pricing.get(key).copied().unwrap_or(0.0);
        (billable_input as f64 * get("input")
            + output_tokens as f64 * get("output")
            + cache_read_tokens as f64 * get("cache_read")
            + cache_write_tokens as f64 * get("cache_write"))
            / 1_000_000.0
    }

    /// v1 `_build_entry` (196-244), with `now` supplied by the caller.
    pub fn build_entry(&self, now: DateTime<FixedOffset>, entry: &TokenUsageInput) -> Value {
        let pricing_known = self.resolve_pricing(&entry.model).is_some();
        let cost = self.estimate_cost(
            &entry.model,
            &entry.mode,
            entry.input_tokens,
            entry.output_tokens,
            entry.cache_read_tokens,
            entry.cache_write_tokens,
        );
        let mut out = Map::new();
        out.insert("ts".into(), json!(format_iso(&now)));
        out.insert("model".into(), json!(entry.model));
        out.insert("trigger".into(), json!(entry.trigger));
        out.insert("mode".into(), json!(entry.mode));
        out.insert("input_tokens".into(), json!(entry.input_tokens));
        out.insert("output_tokens".into(), json!(entry.output_tokens));
        out.insert(
            "total_tokens".into(),
            json!(entry.input_tokens + entry.output_tokens),
        );
        out.insert("turns".into(), json!(entry.turns));
        out.insert("duration_ms".into(), json!(entry.duration_ms));
        out.insert("estimated_cost_usd".into(), json!(round_python_6(cost)));
        out.insert(
            "pricing_status".into(),
            json!(if pricing_known {
                "estimated"
            } else {
                "unknown"
            }),
        );
        out.insert(
            "input_includes_cache".into(),
            json!(Self::input_includes_cache(&entry.model, &entry.mode)),
        );
        if !entry.auth.is_empty() {
            out.insert("auth".into(), json!(entry.auth));
        }
        if entry.cache_read_tokens != 0 {
            out.insert("cache_read_tokens".into(), json!(entry.cache_read_tokens));
        }
        if entry.cache_write_tokens != 0 {
            out.insert("cache_write_tokens".into(), json!(entry.cache_write_tokens));
        }
        if entry.chains != 0 {
            out.insert("chains".into(), json!(entry.chains));
        }
        Value::Object(out)
    }

    /// v1 `alog` / StateWriter `log_token_usage`: append one Python-spaced JSON
    /// line to `{anima_dir}/token_usage/{date}.jsonl` under the per-path lock.
    pub fn log(&self, now: DateTime<FixedOffset>, entry: &TokenUsageInput) -> io::Result<()> {
        let value = self.build_entry(now, entry);
        let ts = value.get("ts").and_then(Value::as_str).unwrap_or("");
        let bytes = ts.as_bytes();
        let has_date_prefix = bytes.len() >= 10
            && bytes[..4].iter().all(u8::is_ascii_digit)
            && bytes[4] == b'-'
            && bytes[5..7].iter().all(u8::is_ascii_digit)
            && bytes[7] == b'-'
            && bytes[8..10].iter().all(u8::is_ascii_digit);
        let date = if has_date_prefix {
            ts[..10].to_string()
        } else {
            today_local().format("%Y-%m-%d").to_string()
        };
        let path = self.usage_dir().join(format!("{date}.jsonl"));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock_path = sibling_lock_path(&path);
        let _guard = locked_path(&lock_path, true, true, true, false).map_err(io_other)?;
        let line = format!("{}\n", serialize_json_compact(&value));
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(line.as_bytes())?;
        Ok(())
    }

    /// v1 `read_entries` (371-396): newest `days` daily files ending at
    /// `target_date` (or today), skipping malformed lines.
    pub fn read_entries(&self, days: i64, target_date: Option<NaiveDate>) -> Vec<Value> {
        let mut entries = Vec::new();
        let end = target_date.unwrap_or_else(today_local);
        let dir = self.usage_dir();
        for i in 0..days.max(0) {
            let Some(day) = end.checked_sub_days(chrono::Days::new(i as u64)) else {
                break;
            };
            let path = dir.join(format!("{}.jsonl", day.format("%Y-%m-%d")));
            if !path.is_file() {
                continue;
            }
            let raw = match std::fs::read(&path) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(_) => continue,
            };
            for line in raw.lines() {
                let line = line.trim().trim_matches('\0');
                if line.is_empty() {
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<Value>(line) {
                    entries.push(value);
                }
            }
        }
        entries
    }

    fn read_daily_total(path: &Path) -> Result<i64> {
        if !path.is_file() {
            return Ok(0);
        }
        let raw = std::fs::read(path)
            .with_context(|| format!("read token usage log {}", path.display()))?;
        let raw = String::from_utf8_lossy(&raw);
        let mut total = 0i64;
        for line in raw.lines() {
            let line = line.trim().trim_matches('\0');
            if line.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let value = entry
                .as_object()
                .and_then(|obj| obj.get("total_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            total += value;
        }
        Ok(total)
    }

    fn read_rollup(path: &Path) -> Option<BTreeMap<String, i64>> {
        if !path.is_file() {
            return None;
        }
        let text = std::fs::read_to_string(path).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        let obj = value.as_object()?;
        let mut rollup = BTreeMap::new();
        for (day, raw) in obj {
            let total = raw.as_i64()?;
            rollup.insert(day.clone(), total);
        }
        Some(rollup)
    }

    fn monthly_total_snapshot(
        &self,
        now: DateTime<FixedOffset>,
    ) -> Result<(i64, Option<BTreeMap<String, i64>>)> {
        let current_day = now.date_naive();
        let month_prefix = current_day.format("%Y-%m-").to_string();
        let dir = self.usage_dir();
        let rollup_path = dir.join("rollup.json");

        let mut past_logs: BTreeMap<String, PathBuf> = BTreeMap::new();
        if let Ok(items) = read_dir(&dir) {
            for item in items.flatten() {
                let path = item.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !name.starts_with(&month_prefix) || !name.ends_with(".jsonl") {
                    continue;
                }
                let stem = &name[..name.len() - ".jsonl".len()];
                let Ok(log_day) = NaiveDate::parse_from_str(stem, "%Y-%m-%d") else {
                    continue;
                };
                if log_day < current_day
                    && log_day.year() == current_day.year()
                    && log_day.month() == current_day.month()
                {
                    past_logs.insert(stem.to_string(), path);
                }
            }
        }

        let cached = Self::read_rollup(&rollup_path);
        let mut rollup: BTreeMap<String, i64> = BTreeMap::new();
        if let Some(cached) = &cached {
            for day in past_logs.keys() {
                if let Some(total) = cached.get(day) {
                    rollup.insert(day.clone(), *total);
                }
            }
        }
        for (day, path) in &past_logs {
            if !rollup.contains_key(day) {
                rollup.insert(day.clone(), Self::read_daily_total(path)?);
            }
        }

        let rollup_to_write = if cached.is_none() || cached.as_ref() != Some(&rollup) {
            Some(rollup.clone())
        } else {
            None
        };
        let today_path = dir.join(format!("{}.jsonl", current_day.format("%Y-%m-%d")));
        let today_total = Self::read_daily_total(&today_path)?;
        let past_total = rollup.values().sum::<i64>();
        Ok((past_total + today_total, rollup_to_write))
    }

    /// v1 `monthly_total`: current-month consumed tokens, rebuilding and
    /// persisting `rollup.json` for past days as needed.
    pub fn monthly_total(&self, now: DateTime<FixedOffset>) -> Result<i64> {
        let (total, rollup) = self.monthly_total_snapshot(now)?;
        if let Some(rollup) = rollup {
            let map: Map<String, Value> = rollup
                .into_iter()
                .map(|(day, total)| (day, Value::from(total)))
                .collect();
            let path = self.usage_dir().join("rollup.json");
            let opts = JsonWriteOptions {
                indent: Some(2),
                trailing_newline: true,
                sort_keys: true,
                ..Default::default()
            };
            if let Err(err) = atomic_write_json_opts(&path, &Value::Object(map), &opts) {
                eprintln!("Failed to write token usage rollup: {err:#}");
            }
        }
        Ok(total)
    }

    /// v1 `summarize` (522-567): aggregate a date range of log entries.
    pub fn summarize(&self, days: i64, target_date: Option<NaiveDate>) -> Value {
        let entries = self.read_entries(days, target_date);
        let mut out = Map::new();
        out.insert("period_days".into(), json!(days));
        if entries.is_empty() {
            out.insert("total_sessions".into(), json!(0));
            out.insert("total_input_tokens".into(), json!(0));
            out.insert("total_output_tokens".into(), json!(0));
            out.insert("total_cache_read_tokens".into(), json!(0));
            out.insert("total_cache_write_tokens".into(), json!(0));
            out.insert("total_tokens".into(), json!(0));
            out.insert("total_estimated_cost_usd".into(), json!(0.0));
            out.insert("unknown_pricing_sessions".into(), json!(0));
            out.insert("cost_is_partial".into(), json!(false));
            out.insert("by_model".into(), Value::Object(Map::new()));
            out.insert("by_trigger".into(), Value::Object(Map::new()));
            out.insert("by_date".into(), Value::Object(Map::new()));
            return Value::Object(out);
        }

        let entry_i64 =
            |entry: &Value, key: &str| entry.get(key).and_then(Value::as_i64).unwrap_or(0);
        let entry_f64 =
            |entry: &Value, key: &str| entry.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        let total_input: i64 = entries.iter().map(|e| entry_i64(e, "input_tokens")).sum();
        let total_output: i64 = entries.iter().map(|e| entry_i64(e, "output_tokens")).sum();
        let total_cache_read: i64 = entries
            .iter()
            .map(|e| entry_i64(e, "cache_read_tokens"))
            .sum();
        let total_cache_write: i64 = entries
            .iter()
            .map(|e| entry_i64(e, "cache_write_tokens"))
            .sum();
        let total_cost: f64 = entries
            .iter()
            .map(|e| entry_f64(e, "estimated_cost_usd"))
            .sum();
        let mut unknown_pricing_sessions = 0i64;
        let mut by_model: indexmap::IndexMap<String, SummaryBucket> = indexmap::IndexMap::new();
        let mut by_trigger: indexmap::IndexMap<String, SummaryBucket> = indexmap::IndexMap::new();
        let mut by_date: BTreeMap<String, SummaryBucket> = BTreeMap::new();

        for entry in &entries {
            let model = entry
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let trigger = entry
                .get("trigger")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let day = match entry.get("ts").and_then(Value::as_str) {
                Some(ts) if !ts.is_empty() => ts.chars().take(10).collect::<String>(),
                _ => "unknown".to_string(),
            };
            let cost = entry_f64(entry, "estimated_cost_usd");
            let input = entry_i64(entry, "input_tokens");
            let output = entry_i64(entry, "output_tokens");
            let cache_read = entry_i64(entry, "cache_read_tokens");
            let cache_write = entry_i64(entry, "cache_write_tokens");
            let unknown_pricing = match entry.get("pricing_status") {
                Some(Value::String(status)) if status == "unknown" => true,
                None | Some(Value::Null) => self.resolve_pricing(&model).is_none(),
                _ => false,
            };
            unknown_pricing_sessions += i64::from(unknown_pricing);

            by_model.entry(model).or_default().update(
                input,
                output,
                cache_read,
                cache_write,
                cost,
                unknown_pricing,
            );
            by_trigger.entry(trigger).or_default().update(
                input,
                output,
                cache_read,
                cache_write,
                cost,
                unknown_pricing,
            );
            by_date.entry(day).or_default().update(
                input,
                output,
                cache_read,
                cache_write,
                cost,
                unknown_pricing,
            );
        }

        out.insert("total_sessions".into(), json!(entries.len()));
        out.insert("total_input_tokens".into(), json!(total_input));
        out.insert("total_output_tokens".into(), json!(total_output));
        out.insert("total_cache_read_tokens".into(), json!(total_cache_read));
        out.insert("total_cache_write_tokens".into(), json!(total_cache_write));
        out.insert("total_tokens".into(), json!(total_input + total_output));
        out.insert(
            "total_estimated_cost_usd".into(),
            json!(round_python(total_cost, 4)),
        );
        out.insert(
            "unknown_pricing_sessions".into(),
            json!(unknown_pricing_sessions),
        );
        out.insert(
            "cost_is_partial".into(),
            json!(unknown_pricing_sessions > 0),
        );
        out.insert(
            "by_model".into(),
            Value::Object(
                by_model
                    .into_iter()
                    .map(|(k, v)| (k, v.to_value()))
                    .collect(),
            ),
        );
        out.insert(
            "by_trigger".into(),
            Value::Object(
                by_trigger
                    .into_iter()
                    .map(|(k, v)| (k, v.to_value()))
                    .collect(),
            ),
        );
        out.insert(
            "by_date".into(),
            Value::Object(
                by_date
                    .into_iter()
                    .map(|(k, v)| (k, v.to_value()))
                    .collect(),
            ),
        );
        Value::Object(out)
    }

    /// v1 `save_token_usage_rollup` (state_writer.py 355-358): atomic sorted
    /// indent-2 JSON with a trailing newline.
    pub fn save_token_usage_rollup(&self, rollup: &BTreeMap<String, i64>) -> Result<()> {
        let map: Map<String, Value> = rollup
            .iter()
            .map(|(day, total)| (day.clone(), Value::from(*total)))
            .collect();
        let path = self.usage_dir().join("rollup.json");
        let opts = JsonWriteOptions {
            indent: Some(2),
            trailing_newline: true,
            sort_keys: true,
            ..Default::default()
        };
        atomic_write_json_opts(&path, &Value::Object(map), &opts)
    }
}
