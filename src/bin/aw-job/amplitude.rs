use super::*;
use chrono::{Duration, Timelike};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Cursor, Read};
fn fp(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))[..12].to_string()
}
fn string(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
fn matches(cfg: &Value, k: &str, x: &str) -> bool {
    cfg[k].as_array().is_some_and(|a| a.iter().any(|v| v == x))
}
fn clock(v: &Value) -> Result<String> {
    let raw = string(v).replace(' ', "T");
    let t = DateTime::parse_from_rfc3339(&raw)
        .or_else(|_| DateTime::parse_from_rfc3339(&format!("{raw}Z")))?;
    Ok(t.with_timezone(&Utc)
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, false))
}
fn reason(cfg: &Value, p: &Value) -> String {
    static RE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.:-]{1,48}$").unwrap());
    let parts = cfg["reason_keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .filter_map(|k| {
            let value = match &p[k] {
                Value::String(v) => v.clone(),
                v if v.is_i64() || v.is_boolean() => v.to_string(),
                _ => return None,
            };
            RE.is_match(&value).then(|| format!("{k}={value}"))
        })
        .collect::<Vec<_>>();
    if parts.is_empty() {
        "event_only".into()
    } else {
        parts.join(",")
    }
}
#[derive(Default)]
struct Record {
    last: String,
    start: bool,
    ok: String,
    legacy: Option<String>,
    cleanup: String,
    fail: String,
    device: String,
    reason: String,
    dev: bool,
}
#[derive(Default)]
struct Scan {
    events: usize,
    failed: usize,
    no_key: usize,
    records: BTreeMap<String, Record>,
    corrupt: Vec<(String, bool)>,
    users: BTreeMap<String, BTreeSet<u64>>,
    dev: BTreeSet<String>,
}
fn number(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        string(v)
            .trim()
            .trim_start_matches("id:")
            .trim()
            .parse()
            .ok()
    })
}
impl Scan {
    fn event(&mut self, cfg: &Value, v: &Value) -> Result<()> {
        let kind = field(v, "event_type")?;
        if kind.contains("E2E") {
            return Ok(());
        }
        self.events += 1;
        let p = &v["event_properties"];
        let dev = string(&v["device_id"]);
        let version = v["version_name"]
            .as_str()
            .unwrap_or_else(|| string(&p["appVersion"]));
        let development = string(&p["environment"]).eq_ignore_ascii_case("development")
            || version
                .strip_prefix("9.9.")
                .is_some_and(|x| x.parse::<u64>().is_ok())
            || number(&p["buildNumber"])
                .or_else(|| number(&p["versionCode"]))
                .is_some_and(|n| (20000..30000).contains(&n));
        if !dev.is_empty() {
            if let Some(id) = number(&v["user_id"]) {
                self.users.entry(dev.into()).or_default().insert(id);
            }
            if development {
                self.dev.insert(dev.into());
            }
        }
        if matches(cfg, "corrupt", kind) && kind != cfg["recovery"] {
            self.corrupt.push((dev.into(), development))
        }
        let fail = matches(cfg, "send_fail", kind);
        if fail {
            self.failed += 1
        }
        let key = string(&p["recordingKey"]);
        if !(8..=80).contains(&key.len()) || key.chars().any(char::is_whitespace) {
            if fail {
                self.no_key += 1
            }
            return Ok(());
        }
        let at = clock(&v["event_time"])?;
        let r = self.records.entry(fp(key)).or_default();
        let start = matches(cfg, "upload_start_events", kind);
        if at > r.last {
            r.last = at.clone();
            r.start = start
        } else if at == r.last && !start {
            r.start = false
        }
        let create = cfg["create_response"] == kind;
        let has_id = number(&p["medicalRecordId"]).is_some()
            || !string(&p["medicalRecordId"]).trim().is_empty();
        if cfg["recovered_event"] == kind
            || create && p["success"] == true
            || matches(cfg, "reconcile_success_events", kind) && has_id
        {
            if at > r.ok {
                r.ok = at.clone()
            }
        } else if create && p.get("success").is_none() && r.legacy.as_ref().is_none_or(|d| d > &at)
        {
            r.legacy = Some(at.clone())
        }
        if matches(cfg, "legacy_success_cleanup_events", kind) && at > r.cleanup {
            r.cleanup = at.clone()
        }
        if fail && at >= r.fail {
            r.fail = at;
            r.reason = reason(cfg, p);
            r.device = dev.into();
            r.dev = development
        }
        Ok(())
    }
    fn parse(&mut self, cfg: &Value, data: Vec<u8>) -> Result<()> {
        let mut zip = zip::ZipArchive::new(Cursor::new(data))?;
        let mut files = 0;
        let mut total = 0;
        for i in 0..zip.len() {
            let entry = zip.by_index(i)?;
            if !entry.name().ends_with(".json.gz") {
                continue;
            }
            ensure!(
                entry
                    .name()
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .split(|c: char| !c.is_ascii_digit())
                    .any(|n| n == cfg["project"]),
                "project mismatch"
            );
            files += 1;
            let mut input = BufReader::new(flate2::read::MultiGzDecoder::new(entry));
            loop {
                let mut line = vec![];
                let n = input.by_ref().take(4 << 20).read_until(b'\n', &mut line)?;
                if n == 0 {
                    break;
                }
                total += n;
                ensure!(n < 4 << 20 && total <= 2usize << 30, "event limits");
                if !line.iter().all(u8::is_ascii_whitespace) {
                    self.event(cfg, &serde_json::from_slice(&line)?)?
                }
            }
        }
        ensure!(files > 0, "no export files");
        Ok(())
    }
    async fn production(&self, cfg: &Value) -> Result<BTreeSet<u64>> {
        let ids = self
            .users
            .values()
            .flatten()
            .copied()
            .collect::<BTreeSet<_>>();
        let mut result = BTreeSet::new();
        if ids.is_empty() {
            return Ok(result);
        }
        let url = reqwest::Url::parse(field(cfg, "users")?)?;
        ensure!(
            url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
            "invalid endpoint"
        );
        let token = std::env::var("AW_V2_USAGE_TOKEN")?;
        let headers: BTreeMap<String, String> =
            serde_json::from_str(&std::env::var("AW_V2_USAGE_HEADERS")?)?;
        let http = remote::client()?;
        for batch in ids.into_iter().collect::<Vec<_>>().chunks(1000) {
            for strings in [false, true] {
                let values = batch
                    .iter()
                    .map(|n| {
                        if strings {
                            json!(n.to_string())
                        } else {
                            json!(n)
                        }
                    })
                    .collect::<Vec<_>>();
                let mut req=http.post(url.clone()).bearer_auth(&token).json(&json!({"table":"users","columns":["id"],"where_in":{"id":values},"limit":1000}));
                for (key, value) in &headers {
                    req = req.header(key, value)
                }
                let data = remote::fetch(req).await?;
                for row in data["data"].as_array().context("missing users")? {
                    ensure!(
                        row.as_object().is_some_and(|r| r.len() == 1),
                        "unexpected column"
                    );
                    result.insert(number(&row["id"]).context("id")?);
                }
            }
        }
        Ok(result)
    }
    fn report(mut self, prior: &Value, prod: Option<&BTreeSet<u64>>) -> Result<(Value, String)> {
        let dev = |id: &str, flag: bool| match prod {
            Some(users) => self.users.get(id).is_some_and(|ids| ids.is_disjoint(users)),
            None => flag || self.dev.contains(id),
        };
        let mut reasons = BTreeMap::<String, usize>::new();
        let mut open = vec![];
        let mut recovered = 0;
        let mut interrupted = 0;
        let mut excluded = 0;
        let corrupt = self.corrupt.iter().filter(|(id, f)| !dev(id, *f)).count();
        for (key, r) in &mut self.records {
            if r.legacy.as_ref().is_some_and(|v| v < &r.cleanup) && r.cleanup > r.ok {
                r.ok = r.cleanup.clone()
            }
            if r.fail.is_empty() {
                continue;
            }
            if r.ok > r.fail {
                recovered += 1;
                continue;
            }
            if r.start && r.last > r.fail {
                interrupted += 1;
                continue;
            }
            let ignored = dev(&r.device, r.dev);
            if ignored {
                excluded += 1
            } else {
                *reasons.entry(r.reason.clone()).or_default() += 1
            }
            let suffix = if r.device.chars().count() >= 4 {
                r.device
                    .chars()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<String>()
            } else {
                String::new()
            };
            open.push(
                json!({"fp":key,"dev":suffix,"dev_build":ignored,"t":r.fail,"reason":r.reason}),
            )
        }
        let mut prior_counts = [0usize; 4];
        let mut next = vec![];
        for row in prior["open_rows"].as_array().into_iter().flatten() {
            let key = field(row, "fp")?;
            let at = clock(&row["t"])?;
            let i = match self.records.get(key) {
                Some(r) if r.ok > at && r.ok > r.fail => 0,
                Some(r) if r.start && r.last > at => 1,
                Some(r) if r.fail >= at => 2,
                _ => 3,
            };
            prior_counts[i] += 1;
            if i >= 2 && !open.iter().any(|v| v["fp"] == key) {
                next.push(row.clone())
            }
        }
        let n: usize = reasons.values().sum();
        let mut top = reasons.into_iter().collect::<Vec<_>>();
        top.sort_by_key(|x| std::cmp::Reverse(x.1));
        top.truncate(8);
        let harm = n + corrupt > 0;
        let substance = json!({"harm":harm,"unrecovered":top,"corrupt_other":corrupt,"reason":format!("unrecovered={n} corrupt_other={corrupt}")});
        let quiet = !harm || prior["substance"] == substance && prior["reported"] == true;
        let judgment = if quiet { "quiet" } else { "report" };
        let [a, b, c, d] = prior_counts;
        let output = format!(
            "WATCH app-amplitude-8h\nEVENTS {}\nSEND_FAIL {}\nRECOVERED_KEYS {recovered}\nINTERRUPTED {interrupted}\nUNRECOVERED {n}\nSEND_FAIL_NO_KEY {}\nPRIOR_OPEN n={} recovered={a} interrupted={b} still={c} unseen={d}\nJUDGMENT {judgment}\n",
            self.events,
            self.failed,
            self.no_key,
            a + b + c + d
        );
        Ok((
            json!({"events":self.events,"send_fail":self.failed,"recovered_keys":recovered,"interrupted":interrupted,"unrecovered_keys":n,"corrupt":self.corrupt.len(),"substance":substance,"judgment":judgment,"reported":harm,"open_rows":open,"next_prior_rows":next,"dev_excluded":{"unrecovered":excluded},"device_lookup":prod.is_some()}),
            output,
        ))
    }
}
fn merge(prior: &mut Value, obs: &Value) -> Result<()> {
    let mut seen = BTreeSet::new();
    let mut rows = vec![];
    for r in prior["open_rows"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(obs["next_prior_rows"].as_array().into_iter().flatten())
    {
        let key = field(r, "fp")?;
        ensure!(
            key.len() == 12
                && key.bytes().all(|b| b.is_ascii_hexdigit())
                && r.get("recording_key").is_none()
                && string(&r["dev"]).chars().count() <= 4,
            "invalid prior"
        );
        if seen.insert(key) {
            rows.push(json!({"fp":key,"dev":string(&r["dev"]),"t":clock(&r["t"])?,"reason":string(&r["reason"]),"dev_build":r["dev_build"]==true}))
        }
    }
    prior["open_rows"] = json!(rows);
    Ok(())
}
async fn export(cfg: &Value, t: DateTime<FixedOffset>) -> Result<(Vec<u8>, [String; 2])> {
    let url = reqwest::Url::parse(field(cfg, "url")?)?;
    ensure!(
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("amplitude.com" | "analytics.amplitude.com" | "analytics.eu.amplitude.com")
            )
            && url.path() == "/api/2/export",
        "unexpected export endpoint"
    );
    let key = std::env::var("AMP_KEY")?;
    let secret = std::env::var("AMP_SECRET")?;
    let http = remote::client()?;
    for back in 0..4 {
        let end = t.with_timezone(&Utc) - Duration::hours(back);
        let window = [end - Duration::hours(8), end].map(|d| d.format("%Y%m%dT%H").to_string());
        for attempt in 0..2 {
            let res = http
                .get(url.clone())
                .basic_auth(&key, Some(&secret))
                .query(&[("start", &window[0]), ("end", &window[1])])
                .timeout(std::time::Duration::from_secs(100))
                .send()
                .await;
            let mut r = match res {
                Err(_) if attempt == 0 => continue,
                Err(_) => anyhow::bail!("export timeout"),
                Ok(r) => r,
            };
            if r.status().as_u16() == 404 {
                break;
            }
            ensure!(r.status().is_success(), "export failed");
            let mut data = vec![];
            while let Some(bytes) = r.chunk().await? {
                ensure!(data.len() + bytes.len() <= 512 << 20, "export limit");
                data.extend_from_slice(&bytes)
            }
            if data.len() > 22 {
                return Ok((data, window));
            }
            break;
        }
    }
    anyhow::bail!("export unavailable")
}
fn pauses(cfg: &Value) -> Result<BTreeSet<String>> {
    if cfg.get("pause_file").is_none() && cfg.get("pause_count").is_none() {
        return Ok(BTreeSet::new());
    }
    let file = path(cfg, "pause_file")?;
    ensure!(
        file.is_file() && !file.is_symlink(),
        "pause decision unavailable"
    );
    let v = audit::load(&file)?;
    let rows = v["decision"]["fps"].as_array().context("pause list")?;
    let mut keys = BTreeSet::new();
    for id in rows {
        let k = id.as_str().context("pause id")?;
        ensure!(
            k.len() == 12 && k.bytes().all(|b| b.is_ascii_hexdigit()) && keys.insert(k.to_owned()),
            "invalid pause"
        );
    }
    ensure!(cfg["pause_count"] == keys.len(), "pause count");
    Ok(keys)
}
fn carry(payload: &mut Value, paused: &BTreeSet<String>) -> Result<Value> {
    let raw = payload["open_rows"].as_array().context("rows")?.clone();
    let mut active = vec![];
    let mut next = payload["next_prior_rows"]
        .as_array()
        .context("prior")?
        .clone();
    let mut seen = BTreeSet::new();
    for row in &next {
        let id = field(row, "fp")?;
        ensure!(
            !paused.contains(id) && seen.insert(id.to_string()),
            "unexpected prior"
        );
    }
    for row in &raw {
        let id = field(row, "fp")?;
        if !paused.contains(id) {
            ensure!(seen.insert(id.to_string()), "duplicate open item");
            active.push(row.clone());
            next.push(row.clone());
        }
    }
    payload["open_rows"] = json!(active);
    payload["next_prior_rows"] = json!(next);
    let mut obs = payload.clone();
    obs["open_rows"] = json!(raw);
    Ok(obs)
}
fn run_inner(cfg: &Value, dry: bool) -> Result<()> {
    let t = now(cfg)?;
    let offset = (t.hour() as i64 * 60 + t.minute() as i64 - 380).rem_euclid(480);
    let slot = t - Duration::minutes(offset);
    let dir = path(cfg, "directory")?;
    let state = path(cfg, "state")?;
    let lock = fs::File::open(&dir)?;
    lock.try_lock()?;
    let key = slot.format("%Y%m%d-%H%M").to_string();
    let observation = |d: DateTime<FixedOffset>| -> Result<PathBuf> {
        Ok(dir.join(format!(
            "{}{}.json",
            github::valid(field(cfg, "observation")?)?,
            d.format("%Y%m%d-%H%M")
        )))
    };
    let mut prior = audit::load(&state)?;
    let previous = observation(slot - Duration::hours(8))?;
    ensure!(
        prior["open_rows"].is_array() && previous.is_file(),
        "missing carryover input"
    );
    let paused = pauses(cfg)?;
    let prev = audit::load(&previous)?;
    ensure!(
        prev["next_prior_rows"].is_array() && prev["monitoring_complete"] != false,
        "incomplete observation"
    );
    merge(&mut prior, &prev)?;
    for row in prior["open_rows"].as_array().context("prior")? {
        ensure!(!paused.contains(field(row, "fp")?), "paused prior");
    }

    if dry {
        println!(
            "AMP_PREFLIGHT_OK rows={}",
            prior["open_rows"].as_array().unwrap().len()
        );
        return Ok(());
    }
    ensure!(
        cfg.get("as_of").is_none() && cfg.get("fixture").is_none(),
        "live clock required"
    );
    ensure!(!observation(slot)?.try_exists()?, "slot already captured");
    let claim = dir.join(format!("amp-slot-{key}.json"));
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&claim)?;
    f.write_all(br#"{"phase":"uncertain"}"#)?;
    f.sync_all()?;
    let (data, window) = remote::block(export(cfg, t))?;
    let mut scan = Scan::default();
    scan.parse(cfg, data)?;
    let prod = remote::block(scan.production(cfg)).ok();
    let (mut payload, output) = scan.report(&prior, prod.as_ref())?;
    payload["ran_at"] = json!(t.to_rfc3339());
    payload["window_utc"] = json!(window);
    let mut obs = carry(&mut payload, &paused)?;
    obs["scheduled_jst"] = json!(
        slot.with_second(0)
            .context("slot")?
            .with_nanosecond(0)
            .context("slot")?
            .to_rfc3339()
    );
    obs["run_id"] = json!(key);
    obs["process_exit_code"] = json!(0);
    obs["monitoring_complete"] = json!(prod.is_some());
    let stdout = dir.join(format!("amp-stdout-{key}.txt"));
    let manifest = json!({"phase":"completed","run_id":key,"stdout":stdout,"judgment":payload["judgment"],"returncode":0});
    atomic(&stdout, output.as_bytes())?;
    atomic(&observation(slot)?, &serde_json::to_vec(&obs)?)?;
    atomic(&state, &serde_json::to_vec(&payload)?)?;
    atomic(
        &dir.join(format!("amp-capture-{key}.json")),
        &serde_json::to_vec(&manifest)?,
    )?;
    atomic(
        &dir.join("amp-capture-last.json"),
        &serde_json::to_vec(&manifest)?,
    )?;
    atomic(&claim, &serde_json::to_vec(&manifest)?)?;
    print!("{output}");
    Ok(())
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(
        args.is_empty() || args == ["--dry-run"],
        "unexpected arguments"
    );
    if run_inner(cfg, !args.is_empty()).is_err() {
        println!("JUDGMENT report");
        anyhow::bail!("capture incomplete, check slot and prior state")
    }
    Ok(())
}
#[test]
fn no_raw_key_and_order_independent_recovery() -> Result<()> {
    let cfg = json!({"send_fail":["failure"],"recovered_event":"recovered"});
    let mut scan = Scan::default();
    for (kind, sec) in [("recovered", 2), ("failure", 1)] {
        scan.event(&cfg,&json!({"event_type":kind,"event_time":format!("2026-02-01 00:00:0{sec}"),"event_properties":{"recordingKey":"synthetic-recording"}}))?
    }
    let (r, output) = scan.report(&Value::Null, None)?;
    assert_eq!(r["recovered_keys"], 1);
    assert_eq!(r["judgment"], "quiet");
    assert!(!output.contains("synthetic"));
    let mut prev = json!({"open_rows":[]});
    let row = json!({"fp":fp("key"),"dev":"abcd","t":"2026-02-01T00:00:00Z"});
    merge(&mut prev, &json!({"next_prior_rows":[row.clone(),row]}))?;
    assert_eq!(prev["open_rows"].as_array().unwrap().len(), 1);
    Ok(())
}
#[test]
fn paused_current_is_kept_in_evidence_only() -> Result<()> {
    let mut p = json!({"open_rows":[{"fp":"a"},{"fp":"b"}],"next_prior_rows":[{"fp":"c"}]});
    let paused = BTreeSet::from(["a".to_string()]);
    let obs = carry(&mut p, &paused)?;
    assert_eq!(obs["open_rows"].as_array().unwrap().len(), 2);
    assert_eq!(p["open_rows"], json!([{"fp":"b"}]));
    assert_eq!(obs["next_prior_rows"], json!([{"fp":"c"},{"fp":"b"}]));
    assert!(carry(&mut p, &paused).is_err());
    Ok(())
}
