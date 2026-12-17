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
    start: Option<String>,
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
    files: usize,
    send: BTreeMap<String, usize>,
    damage: BTreeMap<String, usize>,
    other: BTreeMap<String, usize>,
    missing: Vec<(String, bool)>,
    cmr: Vec<String>,
    failure_users: BTreeMap<String, BTreeSet<u64>>,
    failed: usize,
    no_key: usize,
    records: BTreeMap<String, Record>,
    corrupt: Vec<(String, bool)>,
    users: BTreeMap<String, BTreeSet<u64>>,
    dev: BTreeSet<String>,
}
fn number(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        let raw = string(v).trim();
        if let Some(rest) = raw.strip_prefix("id:") {
            let digits = rest
                .trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next()?;
            digits.parse().ok()
        } else {
            raw.parse().ok()
        }
    })
}
impl Scan {
    fn event(&mut self, cfg: &Value, v: &Value) -> Result<()> {
        self.events += 1;
        let kind = string(&v["event_type"]);
        if kind.contains("E2E") {
            return Ok(());
        }
        if kind.eq_ignore_ascii_case("[API Error] Create Medical Record Failed") {
            self.cmr.push(clock(&v["event_time"])?);
        }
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
        let fail = matches(cfg, "send_fail", kind);
        static ERROR: std::sync::LazyLock<Regex> =
            std::sync::LazyLock::new(|| Regex::new("(?i)fail|error|corrupt|invalid").unwrap());
        if matches(cfg, "corrupt", kind) {
            *self.damage.entry(kind.into()).or_default() += 1;
            if kind != cfg["recovery"] {
                self.corrupt.push((dev.into(), development))
            }
        } else if !fail && ERROR.is_match(kind) {
            let label = if kind.len() <= 128
                && kind
                    .bytes()
                    .all(|c| c.is_ascii_alphabetic() || b" []_-.".contains(&c))
            {
                kind
            } else {
                "other_error"
            };
            *self.other.entry(label.into()).or_default() += 1;
        }
        if fail {
            if !dev.is_empty()
                && let Some(id) = number(&v["user_id"])
            {
                self.failure_users.entry(dev.into()).or_default().insert(id);
            }
            *self.send.entry(kind.into()).or_default() += 1;
            self.failed += 1
        }
        let key = string(&p["recordingKey"]);
        if !(8..=80).contains(&key.len()) || key.chars().any(char::is_whitespace) {
            if fail {
                self.missing.push((dev.into(), development));
                self.no_key += 1
            }
            return Ok(());
        }
        let at = clock(&v["event_time"])?;
        let r = self.records.entry(fp(key)).or_default();
        let start = matches(cfg, "upload_start_events", kind);
        if at > r.last {
            r.last = at.clone();
            r.start = start.then(|| kind.to_string())
        } else if at == r.last && r.start.as_deref() != Some(kind) {
            r.start = None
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
                    .find(|n| n.len() >= 4)
                    .is_some_and(|n| n == cfg["project"]),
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
        ensure!(files > 0 && self.events > 0, "empty export");
        self.files = files;
        self.users.append(&mut self.failure_users);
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
        let headers: BTreeMap<String, String> = remote::edge_headers("AW_V2_USAGE_HEADERS").await?;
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
            if r.start.is_some() && r.last > r.fail {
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
        let mut by_device = BTreeMap::<String, [usize; 4]>::new();
        let mut prior_counts = [0usize; 4];
        let mut next = vec![];
        for row in prior["open_rows"].as_array().into_iter().flatten() {
            let key = field(row, "fp")?;
            let at = clock(&row["t"])?;
            let i = match self.records.get(key) {
                Some(r) if r.ok > at && r.ok > r.fail => 0,
                Some(r) if r.start.is_some() && r.last > at && r.last > r.fail => 1,
                Some(r) if !r.fail.is_empty() && r.fail > r.ok => 2,
                _ => 3,
            };
            prior_counts[i] += 1;
            let suffix = string(&row["dev"]);
            let label = if suffix.len() == 4 && suffix.bytes().all(|c| c.is_ascii_alphanumeric()) {
                suffix
            } else {
                "unknown"
            };
            by_device.entry(label.to_string()).or_default()[i] += 1;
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
        let why = if !harm {
            "no_unrecovered_loss"
        } else if quiet {
            "same_substance_already_reported"
        } else {
            field(&substance, "reason")?
        };
        let prior_devices=by_device.iter().map(|(suffix,[a,b,c,d])|json!({"dev_suffix":suffix,"recovered":a,"interrupted":b,"still":c,"unseen":d})).collect::<Vec<_>>();
        let summary = json!({"n":a+b+c+d,"recovered":a,"interrupted":b,"still":c,"unseen":d});
        let mut output = format!(
            "WATCH app-amplitude-8h\nFILES {} EVENTS {}\nSEND_FAIL {}\nRECOVERED_KEYS {recovered}\nINTERRUPTED {interrupted}\nUNRECOVERED {n}\n",
            self.files, self.events, self.failed
        );
        let bad = self.missing.iter().filter(|(id, f)| dev(id, *f)).count();
        let bad_damage = self.corrupt.len() - corrupt;
        let excluded_total = excluded + bad + bad_damage;
        let no_key = self.no_key - bad;
        let damage = self.damage.values().sum::<usize>();
        let unread = self.other.values().sum::<usize>();
        let top = |map: BTreeMap<String, usize>, limit| {
            let mut rows = map.into_iter().collect::<Vec<_>>();
            rows.sort_by_key(|v| std::cmp::Reverse(v.1));
            rows.truncate(limit);
            rows
        };
        let other = top(self.other, 8);
        output += &format!("SEND_FAIL_NO_KEY {no_key}\nCORRUPT {damage}\nunread {unread}\n");
        for (k, v) in &other {
            output += &format!("  unread_event {v} {k}\n");
        }
        let mut suffixes = self
            .users
            .keys()
            .filter(|id| dev(id, false))
            .map(|id| {
                id.chars()
                    .rev()
                    .take(4)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        suffixes.sort();
        let count = suffixes.len();
        output += &format!(
            "DEV_BUILD_EXCLUDED {excluded_total} unrecovered={excluded} corrupt_other={bad_damage} nokey={bad}\nDEV_DEVICE_EXCLUDED {count}\nJUDGMENT {judgment}\nREASON {why}\nPRIOR_OPEN n={} recovered={a} interrupted={b} still={c} unseen={d}\n",
            a + b + c + d
        );
        for (suffix, [a, b, c, d]) in &by_device {
            output += &format!(
                "PRIOR_OPEN_DEVICE dev_suffix={suffix} recovered={a} interrupted={b} still={c} unseen={d}\n"
            );
        }
        let cmr = self.cmr.len();
        self.cmr.sort();
        let first = self.cmr.first().map(String::as_str).unwrap_or("");
        let last = self.cmr.last().map(String::as_str).unwrap_or("");
        output += &format!("CMR_FAIL {cmr} first={first} last={last}\n");
        let counts = json!({"SEND_FAIL":self.failed,"RECOVERED_KEYS":recovered,"INTERRUPTED":interrupted,"UNRECOVERED":n,"SEND_FAIL_NO_KEY":no_key,"CORRUPT":damage,"unread":unread,"DEV_BUILD_EXCLUDED":excluded_total,"DEV_DEVICE_EXCLUDED":count,"CMR_FAIL":cmr});
        let mut payload = json!({"files":self.files,"events":self.events,"send_fail":self.failed,"recovered_keys":recovered,"interrupted":interrupted,"unrecovered_keys":n,"corrupt":damage,"substance":substance,"judgment":judgment,"reported":harm,"open_rows":open,"next_prior_rows":next,"dev_excluded":{"total":excluded_total,"unrecovered":excluded,"corrupt_other":bad_damage,"nokey":bad},"device_lookup":prod.is_some()});
        payload.as_object_mut().unwrap().extend(json!({"counts":counts,"reason":why,"prior_open":summary,"prior_devices":prior_devices,"top_send":top(self.send,5),"top_corrupt":top(self.damage,5),"error_like":unread,"unread":unread,"unread_top":other,"cmr_n":cmr,"cmr_first":first,"cmr_last":last,"dev_device":{"suffixes":suffixes,"basis":"prod_users_user_id_absent"},"split_parts":[]}).as_object().unwrap().clone());
        Ok((payload, output))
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
            clock(&r["t"])?;
            let mut row =
                json!({"fp":key,"dev":string(&r["dev"]),"t":r["t"],"reason":string(&r["reason"])});
            if r["dev_build"] == true {
                row["dev_build"] = json!(true);
            }
            rows.push(row);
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
    let end = t.with_timezone(&Utc);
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
fn exclusive(p: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(p)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn prepare(
    dir: &Path,
    state: &Path,
    key: &str,
    slot: DateTime<FixedOffset>,
    previous: &Path,
    initial: &[u8],
    prior: &Value,
) -> Result<(Vec<u8>, Value)> {
    let rows = prior["open_rows"].as_array().context("rows")?;
    let original = serde_json::from_slice::<Value>(initial)?["open_rows"]
        .as_array()
        .context("original")?
        .len();
    let ids = rows.iter().map(|r| &r["fp"]).collect::<Vec<_>>();
    let proof = serde_json::to_vec(prior)?;
    let p = dir.join(format!("amp-preflight-{key}.json"));
    ensure!(
        rows.len() >= original && fs::read(state)? == initial && !p.try_exists()?,
        "preflight conflict"
    );
    let mut expected: Value = serde_json::from_slice(initial)?;
    expected["open_rows"] = prior["open_rows"].clone();
    ensure!(&expected == prior, "unexpected merge");
    let summary = json!({"prepared_at_jst":Utc::now().with_timezone(&jst()).to_rfc3339(),"state_path":state,"observation_source":previous,"before_state_sha":digest(initial),"script_sha":digest(include_bytes!("amplitude.rs")),"orig_open_rows":original,"added_fps":&ids[original..],"merged_fps":ids,"merged_open_rows":rows.len(),"dev_build_fps":rows.iter().filter(|r| r["dev_build"]==true).map(|r| &r["fp"]).collect::<Vec<_>>(),"rows_use_fp_dev_keys":true,"other_fields_unchanged":true});
    let bytes = serde_json::to_vec(&summary)?;
    atomic(state, &proof)?;
    exclusive(&p, &bytes)?;
    ensure!(
        fs::read(state)? == proof && fs::read(&p)? == bytes,
        "preflight verification"
    );
    Ok((
        proof.clone(),
        json!({"action":"created","path":p,"scheduled_jst":slot.to_rfc3339(),"dry_run":false,"merge_called":true,"merge_command":null,"preflight_sha256":digest(&bytes),"state_sha256_before_capture":digest(&proof),"state_open_rows_before_capture":rows.len(),"observation_source":previous,"merged_open_rows":rows.len(),"merged_fps":ids}),
    ))
}
fn manifest(
    payload: &Value,
    run: &str,
    output: &str,
    stdout: &Path,
    stderr: &Path,
    preflight: &Value,
) -> Result<Value> {
    let summary = &payload["prior_open"];
    let devices = payload["prior_devices"].as_array().context("devices")?;
    let mut n = 0;
    for k in ["recovered", "interrupted", "still", "unseen"] {
        let count = devices
            .iter()
            .map(|d| d[k].as_u64().context("device count"))
            .sum::<Result<u64>>()?;
        ensure!(summary[k] == count, "device count mismatch");
        n += count;
    }
    let lines = |prefix: &str| {
        output
            .lines()
            .filter(|l| l.starts_with(prefix))
            .collect::<Vec<_>>()
    };
    ensure!(
        lines("PRIOR_OPEN ").len() == 1
            && lines("WINDOW_UTC ").len() == 1
            && lines("PRIOR_OPEN_DEVICE ").len() == devices.len()
            && summary["n"] == n
            && preflight["merged_open_rows"] == n,
        "carryover count mismatch"
    );
    Ok(
        json!({"phase":"completed","run_id":run,"stdout":stdout,"stdout_path":stdout,"stderr_path":stderr,"stdout_bytes":output.len(),"stderr_bytes":0,"judgment":payload["judgment"],"returncode":0,"process_exit_code":0,"prior_open":summary,"prior_devices":devices,"prior_summary_present":true,"prior_totals_consistent":true,"prior_device_lines_parsed":true,"prior_matches_preflight":true,"missing_prior_is_unknown_not_zero":true,"preflight":preflight,"window_lines":lines("WINDOW_UTC "),"prior_open_lines":lines("PRIOR_OPEN "),"prior_device_lines":lines("PRIOR_OPEN_DEVICE ")}),
    )
}
fn run_inner(cfg: &Value, dry: bool) -> Result<()> {
    let t = now(cfg)?;
    let offset = (t.hour() as i64 * 60 + t.minute() as i64 - 380).rem_euclid(480);
    let slot = (t - Duration::minutes(offset))
        .with_second(0)
        .context("slot")?
        .with_nanosecond(0)
        .context("slot")?;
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
    let initial = fs::read(&state)?;
    let mut prior: Value = serde_json::from_slice(&initial)?;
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
    let (proof, preflight) = prepare(&dir, &state, &key, slot, &previous, &initial, &prior)?;
    let start = std::time::Instant::now();
    let end = slot - Duration::minutes(20);
    let (data, window) = remote::block(export(cfg, end))?;
    let times = [end - Duration::hours(8), end];
    ensure!(
        window == times.map(|d| d.with_timezone(&Utc).format("%Y%m%dT%H").to_string()),
        "wrong export window"
    );
    let mut scan = Scan::default();
    scan.parse(cfg, data)?;
    let prod = remote::block(scan.production(cfg))?;
    let (mut payload, lines) = scan.report(&prior, Some(&prod))?;
    let run = t.format("%Y%m%d-%H%M%S-%6f").to_string();
    let output = format!(
        "TRY http=200\nWINDOW_UTC {} {} exclusive_end\nPROJECT_IDS {}\n{lines}",
        window[0],
        window[1],
        field(cfg, "project")?
    );
    payload["ran_at"] = json!(t.to_rfc3339());
    payload["window_utc"] = json!(window);
    payload["elapsed_sec"] = json!(start.elapsed().as_secs());
    let mut obs = carry(&mut payload, &paused)?;
    obs["scheduled_jst"] = json!(slot.to_rfc3339());
    obs["window_jst"] = json!(times.map(|v| v.to_rfc3339()));
    obs["run_id"] = json!(run);
    obs["http"] = json!(200);
    obs["exact8h"] = json!(true);
    obs["process_exit_code"] = json!(0);
    obs["monitoring_complete"] = json!(true);
    obs["additional_export"] = json!(false);
    obs["prior_open"]["rows"] = prior["open_rows"].clone();
    obs["prior_open"]["devices"] = payload["prior_devices"].clone();
    let stdout = dir.join(format!("amp-stdout-{run}.txt"));
    let stderr = dir.join(format!("amp-stderr-{run}.txt"));
    let manifest = manifest(&payload, &run, &output, &stdout, &stderr, &preflight)?;
    ensure!(fs::read(&state)? == proof, "carryover changed");
    exclusive(&stdout, output.as_bytes())?;
    exclusive(&stderr, b"")?;
    exclusive(
        &dir.join(format!("amp-capture-{run}.json")),
        &serde_json::to_vec(&manifest)?,
    )?;
    atomic(&state, &serde_json::to_vec(&payload)?)?;
    ensure!(
        audit::load(&state)? == payload && fs::read(&stdout)? == output.as_bytes(),
        "saved evidence mismatch"
    );
    exclusive(&observation(slot)?, &serde_json::to_vec(&obs)?)?;
    ensure!(
        audit::load(&observation(slot)?)? == obs,
        "saved observation mismatch"
    );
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
#[test]
fn capture_counts_are_verified_before_publication() -> Result<()> {
    let mut scan = Scan::default();
    let cfg = json!({"send_fail":["send"],"upload_start_events":["start"],"recovered_event":"ok"});
    for (i, kind) in ["ok", "start", "send"].iter().enumerate() {
        scan.event(&cfg,&json!({"event_type":kind,"event_time":"2026-01-01T03:10:00Z","event_properties":{"recordingKey":format!("fixture-{i}")}}))?;
    }
    let rows=(0..4).map(|i|json!({"dev":if i<2{"abcd"}else{"defg"},"t":"2026-01-01T01:00:00Z","fp":fp(&format!("fixture-{i}"))})).collect::<Vec<_>>();
    let (mut p, out) = scan.report(&json!({"open_rows":rows}), Some(&BTreeSet::new()))?;
    let text = format!("WINDOW_UTC 20260101T00 20260101T08 exclusive_end\n{out}");
    let check = |p: &Value| {
        manifest(
            p,
            "example",
            &text,
            Path::new("out"),
            Path::new("err"),
            &json!({"merged_open_rows":4}),
        )
    };
    let proof = check(&p)?;
    assert_eq!(
        proof["prior_open"],
        json!({"n":4,"recovered":1,"interrupted":1,"still":1,"unseen":1})
    );
    assert_eq!(proof["prior_devices"].as_array().unwrap().len(), 2);
    p["prior_devices"][0]["still"] = json!(9);
    assert!(check(&p).is_err());
    Ok(())
}
#[test]
fn archive_replay_resolves_devices_and_conflicting_starts() -> Result<()> {
    let cfg =
        json!({"project":"12345","send_fail":["failure"],"upload_start_events":["start","retry"]});
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    for (kind, sec, user) in [
        ("failure", 1, "id: 42 (active)"),
        ("start", 2, "12"),
        ("retry", 2, "12"),
    ] {
        writeln!(
            gz,
            "{}",
            json!({"device_id":"sample-device","user_id":user,"event_type":kind,"event_time":format!("2026-02-01 00:00:0{sec}"),"event_properties":{"recordingKey":"synthetic-recording"}})
        )?;
    }
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(
        "12345_20260201.json.gz",
        zip::write::SimpleFileOptions::default(),
    )?;
    zip.write_all(&gz.finish()?)?;
    let data = zip.finish()?.into_inner();
    assert!(
        Scan::default()
            .parse(&json!({"project":"20260201"}), data.clone())
            .is_err()
    );
    for (user, n) in [(42, 1), (12, 0)] {
        let mut scan = Scan::default();
        scan.parse(&cfg, data.clone())?;
        let (result, output) = scan.report(&Value::Null, Some(&BTreeSet::from([user])))?;
        assert_eq!(result["interrupted"], 0);
        assert_eq!(result["unrecovered_keys"], n);
        assert!(!output.contains("sample-device"));
    }
    Ok(())
}
