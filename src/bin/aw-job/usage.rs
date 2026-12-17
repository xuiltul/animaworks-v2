use super::*;
use chrono::{Datelike, Duration, NaiveDate};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::os::unix::fs::DirBuilderExt;
use std::{collections::BTreeMap, time::Instant};
type Settings = BTreeMap<String, String>;
fn settings(raw: &str) -> Settings {
    raw.lines()
        .filter_map(|line| {
            let (k, v) = line
                .trim()
                .trim_start_matches('-')
                .split('#')
                .next()?
                .split_once('=')?;
            Some((k.trim().into(), v.trim().into()))
        })
        .collect()
}
fn setting<'a>(s: &'a Settings, k: &str, default: &'a str) -> &'a str {
    s.get(k).map_or(default, String::as_str)
}
struct Query {
    http: reqwest::Client,
    url: reqwest::Url,
    token: String,
    headers: BTreeMap<String, String>,
    cache: PathBuf,
    start: Instant,
    next: Instant,
}
fn validate(q: &Value, reply: &Value) -> Result<usize> {
    let columns = q["columns"].as_array().context("columns")?;
    let rows = reply["data"].as_array().context("rows")?;
    let total = reply["meta"]["total"].as_u64().context("total")? as usize;
    ensure!(
        rows.len() == total.min(q["limit"].as_u64().context("limit")? as usize),
        "incomplete result"
    );
    for row in rows {
        for key in row.as_object().context("row")?.keys() {
            ensure!(columns.iter().any(|k| k == key), "unexpected column")
        }
    }
    Ok(total)
}
impl Query {
    async fn get(&mut self, q: Value) -> Result<(Value, usize)> {
        let key = format!("{:x}.json", Sha256::digest(q.to_string().as_bytes()));
        let p = self.cache.join(key);
        if p.try_exists()? {
            let v = audit::load(&p)?;
            let n = validate(&q, &v)?;
            return Ok((v["data"].clone(), n));
        }
        for attempt in 1..=8 {
            if self.start.elapsed().as_secs() >= 195 {
                anyhow::bail!("resume")
            }
            tokio::time::sleep_until(self.next.into()).await;
            self.next = Instant::now() + std::time::Duration::from_millis(1200);
            let mut req = self
                .http
                .post(self.url.clone())
                .bearer_auth(&self.token)
                .json(&q);
            for (k, v) in &self.headers {
                ensure!(
                    !matches!(
                        k.to_ascii_lowercase().as_str(),
                        "host" | "authorization" | "content-length"
                    ),
                    "invalid header"
                );
                req = req.header(k, v)
            }
            let res = req.send().await;
            let delay = match res {
                Ok(response) if response.status().is_success() => {
                    let mut reply: Value = response
                        .json()
                        .await
                        .map_err(|_| anyhow::anyhow!("invalid JSON"))?;
                    let total = validate(&q, &reply)?;
                    reply = json!({"data":reply["data"],"meta":{"total":total}});
                    atomic(&p, &serde_json::to_vec(&reply)?)?;
                    return Ok((reply["data"].take(), total));
                }
                Ok(r) if r.status().as_u16() == 429 => {
                    r.headers()
                        .get("retry-after")
                        .and_then(|s| s.to_str().ok()?.parse().ok())
                        .unwrap_or(30 * attempt)
                        .clamp(5, 180)
                        + 1
                }
                Ok(r) if r.status().is_server_error() && attempt < 4 => 5 * attempt,
                Err(_) if attempt < 4 => 5 * attempt,
                _ => anyhow::bail!("report source unavailable"),
            };
            if self.start.elapsed().as_secs() + delay > 195 {
                anyhow::bail!("resume")
            }
            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
        }
        anyhow::bail!("retry limit")
    }
    async fn lookup(&mut self, table: &str, col: &str) -> Result<BTreeMap<u64, Value>> {
        let (rows, n) = self
            .get(json!({"table":table,"columns":["id",col],"limit":1000}))
            .await?;
        ensure!(n <= 1000, "group limit");
        rows.as_array()
            .context("groups")?
            .iter()
            .map(|v| Ok((v["id"].as_u64().context("id")?, v[col].clone())))
            .collect()
    }
    async fn records(&mut self, week: NaiveDate) -> Result<BTreeMap<u64, u64>> {
        let mut values = BTreeMap::new();
        let mut spans = vec![];
        for i in 0..7 {
            let t = (week + Duration::days(i)).and_hms_opt(0, 0, 0).unwrap();
            spans.push((t, t + Duration::days(1)))
        }
        while let Some((a, b)) = spans.pop() {
            let start = a.format("%F %T%.6f").to_string();
            let end = (b - Duration::microseconds(1))
                .format("%F %T%.6f")
                .to_string();
            let (rows,n)=self.get(json!({"table":"medical_records","columns":["team_id"],"limit":1000,"where":{"deleted_at":null,"is_test":0},"where_between":{"created_at":[start,end]}})).await?;
            if n > 1000 {
                let mid = a + (b - a) / 2;
                ensure!(
                    mid > a && mid < b && (b - a).num_microseconds().unwrap_or_default() >= 2,
                    "range exhausted"
                );
                spans.push((a, mid));
                spans.push((mid, b));
                continue;
            }
            for r in rows.as_array().context("rows")? {
                if !r["team_id"].is_null() {
                    *values
                        .entry(r["team_id"].as_u64().context("team")?)
                        .or_default() += 1
                }
            }
        }
        Ok(values)
    }
    async fn scheduled(&mut self, id: Option<u64>, a: NaiveDate, b: NaiveDate) -> Result<u64> {
        let mut filter = json!({"deleted_at":null});
        if let Some(id) = id {
            filter["team_id"] = json!(id)
        }
        Ok(self.get(json!({"table":"schedules","columns":["team_id"],"limit":1,"where":filter,"where_between":{"date":[a,b]}})).await?.1 as u64)
    }
}
fn pct(v: Option<f64>) -> String {
    match v {
        None => "-".into(),
        Some(n) if n >= 100. => "100%以上".into(),
        Some(n) => format!("{n:.1}%"),
    }
}
fn rates(s: &[u64], m: &[u64], cfg: &Settings) -> Result<Value> {
    let n = s.len() - 1;
    let threshold = setting(cfg, "MIN_SCHEDULES", "20").parse::<u64>()?;
    let low = setting(cfg, "LOW_RATE_PCT", "10").parse::<f64>()?;
    let drop = setting(cfg, "DROP_RATIO", "0.5").parse::<f64>()?;
    let min = setting(cfg, "MIN_BASELINE_MR", "5").parse::<f64>()?;
    ensure!(
        threshold > 0 && n > 0 && n + 1 == m.len(),
        "invalid threshold"
    );
    let ratio = |a: u64, b: u64| (b >= threshold).then(|| 100. * a as f64 / b as f64);
    let avg = m[..n].iter().sum::<u64>() as f64 / n as f64;
    let mut reasons = vec![];
    let (mode, rate, old, base, delta) = if let Some(r) = ratio(m[n], s[n]) {
        let base = ratio(m[..n].iter().sum(), s[..n].iter().sum());
        let old = ratio(m[n - 1], s[n - 1]);
        if r < low {
            reasons.push(format!("{low}%未満"))
        }
        if avg >= min && base.is_some_and(|v| r <= v * drop) {
            reasons.push(format!("前{n}週平均({})の半分以下", pct(base)))
        }
        (
            "schedule",
            Some(r),
            old,
            base,
            old.map(|o| format!("{:+.1}pt", r - o))
                .unwrap_or_else(|| "前週は予定なし".into()),
        )
    } else {
        if avg >= min && m[n] as f64 <= avg * drop {
            reasons.push(format!("カルテ作成数が前{n}週平均({avg:.1}件)の半分以下"))
        }
        (
            "count",
            (avg > 0.).then(|| m[n] as f64 * 100. / avg),
            None,
            None,
            format!("カルテ{}件（前週{}件）", m[n], m[n - 1]),
        )
    };
    Ok(
        json!({"mode":mode,"rate":rate,"prev_rate":old,"baseline_rate":base,"baseline_avg_mr":avg,"delta":delta,"conditions":reasons}),
    )
}
async fn gather(q: &mut Query, week: NaiveDate, s: &Settings) -> Result<Value> {
    let n = setting(s, "BASELINE_WEEKS", "4").parse::<i64>()?;
    ensure!((1..=12).contains(&n), "invalid baseline");
    let weeks = (0..=n)
        .rev()
        .map(|i| week - Duration::weeks(i))
        .collect::<Vec<_>>();
    let names = q.lookup("teams", "name").await?;
    let groups = q.lookup("teams", "corporation_id").await?;
    let partners = q.lookup("corporations", "partner_id").await?;
    ensure!(
        !names.is_empty() && names.keys().eq(groups.keys()),
        "inconsistent team set"
    );
    let mut totals = json!({});
    let mut counts = vec![];
    for w in &weeks {
        let map = q.records(*w).await?;
        totals["medical_records"][w.to_string()] = json!(map.values().sum::<u64>());
        totals["schedules"][w.to_string()] =
            json!(q.scheduled(None, *w, *w + Duration::days(6)).await?);
        counts.push(map)
    }
    let ids = Regex::new(r"\d+")?;
    let excluded = |k, id| {
        ids.find_iter(setting(s, k, ""))
            .any(|m| m.as_str().parse::<u64>() == Ok(id))
    };
    let pattern = setting(s, "EXCLUDE_NAME_REGEX", "");
    let filter = Regex::new(pattern)?;
    let mut teams = vec![];
    for (id, name) in names {
        let title = name.as_str().context("name")?;
        let mut sched = vec![0; weeks.len()];
        if q.scheduled(Some(id), weeks[0], week + Duration::days(6))
            .await?
            > 0
        {
            for (i, w) in weeks.iter().enumerate() {
                sched[i] = q.scheduled(Some(id), *w, *w + Duration::days(6)).await?
            }
        }
        let m = counts
            .iter()
            .map(|w| w.get(&id).copied().unwrap_or_default())
            .collect::<Vec<_>>();
        let skip = excluded("EXCLUDE_TEAM_IDS", id)
            || excluded("STOPPED_TEAM_IDS", id)
            || excluded("PRETRIAL_TEAM_IDS", id)
            || !pattern.is_empty() && filter.is_match(title)
            || m.iter().all(|v| *v == 0);
        if skip {
            continue;
        }
        let Some(partner) = groups[&id]
            .as_u64()
            .and_then(|g| partners.get(&g))
            .and_then(Value::as_u64)
        else {
            continue;
        };
        let mut row = rates(&sched, &m, s)?;
        let fields = json!({"team_id":id,"name":title,"weeks":weeks,"schedules":sched,"medical_records":m,"partner_id":partner,"excluded":null});
        row.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        teams.push(row)
    }
    Ok(json!({"teams":teams,"week_start":week,"week_end":week+Duration::days(6),"totals":totals}))
}
fn render(
    report: &Value,
    week: NaiveDate,
    partner: u64,
    all: bool,
    settings: &Settings,
) -> Result<(String, Value, String, usize)> {
    let end = week + Duration::days(6);
    let md = |d: NaiveDate| format!("{}/{}", d.month(), d.day());
    let title = format!(
        "週次 使用率{}（{}〜{}）",
        if all { "" } else { "チェック" },
        md(week),
        md(end)
    );
    let n = setting(settings, "BASELINE_WEEKS", "4").parse::<usize>()?;
    let low = setting(settings, "LOW_RATE_PCT", "10").parse::<f64>()?;
    let mut text = format!(
        "[info][title]{title}[/title]使用率は、院ごとの「診察予定の件数に対するカルテ作成の件数」の割合です"
    );
    if all {
        text += "（予定とカルテを患者さんごとに突き合わせない、週次チェックの数え方です）。\n";
    } else {
        text += &format!(
            "。診察予定が無い院は、カルテ作成数を前{n}週の平均と比べています。\nお知らせの基準: 使用率{low}%未満、または前{n}週平均の半分以下に減った院（利用停止中・トライアル開始前の院は除きます）\n"
        );
    }
    let mut rows = report["teams"]
        .as_array()
        .context("teams")?
        .iter()
        .filter(|v| v["partner_id"] == partner)
        .cloned()
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| {
        a["rate"]
            .as_f64()
            .unwrap_or(-1.)
            .total_cmp(&b["rate"].as_f64().unwrap_or(-1.))
    });
    let mut hits = 0;
    let count = rows
        .iter()
        .filter(|r| r["conditions"].as_array().is_some_and(|a| !a.is_empty()))
        .count();
    if !all && count > 0 {
        text += &format!("\n該当 {count}院\n");
    }
    for r in &rows {
        let reasons = r["conditions"].as_array().context("reasons")?;
        if !all && reasons.is_empty() {
            continue;
        }
        let name = field(r, "name")?;
        ensure!(!name.contains(['[', ']', '\r', '\n']), "unsafe label");
        let detail = reasons
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("／");
        let percentage = pct(r["rate"].as_f64());
        let schedule = r["mode"] == "schedule";
        if all {
            let pair = |key: &str| -> Result<(u64, u64)> {
                let v = r[key].as_array().context("counts")?;
                ensure!(v.len() >= 2, "short window");
                Ok((
                    v[v.len() - 1].as_u64().context("current")?,
                    v[v.len() - 2].as_u64().context("previous")?,
                ))
            };
            let (a, b) = pair("schedules")?;
            let (m, p) = pair("medical_records")?;
            if schedule {
                text += &format!(
                    "・{name}　予定{a}件中 カルテ{m}件（{percentage}）　前週 {b}件中{p}件（{}）",
                    pct(r["prev_rate"].as_f64())
                );
            } else {
                text += &format!(
                    "・{name}　予定{a}件・カルテ{m}件（前週カルテ{p}件・前{n}週平均{:.1}件）",
                    r["baseline_avg_mr"].as_f64().context("average")?
                );
            }
            if !detail.is_empty() {
                text += &format!("　※{detail}");
            }
            text.push('\n');
        } else {
            let delta = field(r, "delta")?;
            if schedule {
                text += &format!("・{name}　使用率 {percentage}（前週比 {delta}）　{detail}\n");
            } else {
                text += &format!("・{name}　前{n}週平均比 {percentage}（{delta}）　{detail}\n");
            }
        }
        hits += 1;
    }
    if hits == 0 {
        text += if all {
            "\n対象の院なし\n"
        } else {
            "\n該当なし\n"
        };
    }
    text += "[/info]\n";
    let mut data = report.clone();
    data["teams"] = json!(rows);
    data["list_all"] = json!(all);
    data["config"] = json!({"post_partner_id":partner});
    Ok((title, data, text, hits))
}
fn dispatch(
    cfg: &Value,
    dir: &Path,
    week: NaiveDate,
    s: &Settings,
    targets: &[&Value],
) -> Result<()> {
    let cache = dir.join(format!(".usage-{week}"));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cache)?;
    ensure!(
        !cache.is_symlink() && cache.metadata()?.mode() & 0o077 == 0,
        "private cache required"
    );
    let start = Instant::now();
    let url = reqwest::Url::parse(field(cfg, "url")?)?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none(),
        "invalid source"
    );
    let mut query = Query {
        http: remote::client()?,
        url,
        token: std::env::var("AW_V2_USAGE_TOKEN")?,
        headers: remote::block(remote::edge_headers("AW_V2_USAGE_HEADERS"))?,
        cache: cache.clone(),
        start,
        next: start,
    };
    let report = match remote::block(gather(&mut query, week, s)) {
        Ok(v) => v,
        Err(e) if e.to_string() == "resume" => {
            println!("USAGE_WAIT running week={week}");
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    for target in targets {
        let tag = target["tag"].as_str().context("tag")?;
        let all = !tag.is_empty();
        let partner = if all {
            github::valid(tag)?;
            target["partner"].as_u64().context("partner")?
        } else {
            setting(s, "POST_PARTNER_ID", "").parse()?
        };
        let (title, mut data, body, hits) = render(&report, week, partner, all, s)?;
        let name = if all {
            format!("usage-{week}-{tag}")
        } else {
            format!("usage-{week}")
        };
        data["tag"] = json!(tag);
        data["generated_at"] = json!(now(cfg)?.to_rfc3339());
        let output = dir.join(format!("{name}.json"));
        let mut file = dir.join(format!("{name}-post.txt"));
        atomic(&output, &serde_json::to_vec(&data)?)?;
        atomic(&file, body.as_bytes())?;
        let content = if all {
            let address = setting(s, field(target, "address")?, "");
            ensure!(!address.is_empty(), "missing address");
            file = dir.join(format!("{name}-send.txt"));
            let full = format!(
                "{address}\n{}\n{body}よろしくお願いいたします。\n",
                field(target, "intro")?
            );
            atomic(&file, full.as_bytes())?;
            full
        } else {
            body
        };
        let room = field(target, "room")?;
        let key = format!("{}{}", field(target, "key")?, week.format("%Y%m%d"));
        println!(
            "USAGE_READY kind={} week={week} room={room} key={key} hits={hits} chars={} dup=\"{title}\" file={} json={}",
            field(target, "kind")?,
            content.chars().count(),
            file.display(),
            output.display()
        )
    }
    for e in fs::read_dir(cache)? {
        let p = e?.path();
        if p.file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            && p.extension().is_some_and(|s| s == "json")
        {
            fs::remove_file(p)?
        }
    }
    Ok(())
}
fn check(cfg: &Value) -> Result<()> {
    let day = now(cfg)?.date_naive();
    let week = day - Duration::days(7 + i64::from(day.weekday().num_days_from_monday()));
    let dir = path(cfg, "output")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let lock = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".usage.lock"))?;
    lock.try_lock()?;
    let s = settings(&fs::read_to_string(path(cfg, "settings")?)?);
    let sent = fs::read_to_string(path(cfg, "sent")?)?;
    let mut targets = vec![];
    for target in cfg["targets"].as_array().context("targets")? {
        let flag = target["enabled"].as_str().context("enabled")?;
        if !flag.is_empty() && setting(&s, flag, "0") != "1" {
            continue;
        }
        let claim = format!(
            "\tSENT\troom={}\tkey={}{}\t",
            field(target, "room")?,
            field(target, "key")?,
            week.format("%Y%m%d")
        );
        if !sent.contains(&claim) {
            targets.push(target)
        }
    }
    if targets.is_empty() {
        println!("USAGE_DONE week={week}");
        return Ok(());
    }
    dispatch(cfg, &dir, week, &s, &targets)
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    if args == ["--compare"] {
        let data = audit::load(&path(cfg, "fixture")?)?;
        let week = NaiveDate::parse_from_str(field(&data, "week_start")?, "%F")?;
        let all = data["list_all"].as_bool().context("mode")?;
        let partner = data["config"]["post_partner_id"]
            .as_u64()
            .context("partner")?;
        let s = settings(&fs::read_to_string(path(cfg, "settings")?)?);
        let mut teams = vec![];
        for r in data["teams"].as_array().context("teams")? {
            if !r["excluded"].is_null() {
                continue;
            }
            ensure!(r["partner_id"] == partner, "mixed partner");
            let a: Vec<u64> = serde_json::from_value(r["schedules"].clone())?;
            let b: Vec<u64> = serde_json::from_value(r["medical_records"].clone())?;
            ensure!(a.len() >= 2, "window");
            let mut row = r.clone();
            let score = rates(&a, &b, &s)?;
            for (k, v) in score.as_object().context("score")? {
                ensure!(
                    v == &row[k]
                        || v.as_f64()
                            .zip(row[k].as_f64())
                            .is_some_and(|(a, b)| (a - b).abs() < 1e-9),
                    "score mismatch {k}"
                );
                row[k] = v.clone();
            }
            teams.push(row);
        }
        let n = teams.len();
        let (_, _, body, hits) = render(&json!({"teams":teams}), week, partner, all, &s)?;
        let prior = fs::read_to_string(path(cfg, "expected")?)?;
        ensure!(
            body == prior,
            "body differs: first mismatch at line {:?}",
            body.lines().zip(prior.lines()).position(|(a, b)| a != b)
        );
        println!("USAGE_MATCH eligible={n} hits={hits}");
        return Ok(());
    }
    ensure!(args == ["check"], "expected check");

    if check(cfg).is_err() {
        println!("USAGE_ERROR 集計または宛先の照合に失敗しました")
    }
    Ok(())
}
#[test]
fn isolation_and_thresholds() -> Result<()> {
    let s = settings("LOW_RATE_PCT=10\nMIN_SCHEDULES=20");
    let v = rates(&[30, 30, 20], &[12, 12, 1], &s)?;
    assert_eq!(v["conditions"].as_array().unwrap().len(), 2);
    let mut a = v.clone();
    a["name"] = json!("sample");
    a["partner_id"] = json!(1);
    a["schedules"] = json!([30, 30, 20]);
    a["medical_records"] = json!([12, 12, 1]);
    let mut b = a.clone();
    b["partner_id"] = json!(2);
    b["name"] = json!("unrelated");
    let (_, v, body, n) = render(
        &json!({"teams":[a,b]}),
        NaiveDate::from_ymd_opt(2026, 2, 2).unwrap(),
        1,
        false,
        &s,
    )?;
    assert_eq!(n, 1);
    assert!(!body.contains("unrelated"));
    assert!(!v.to_string().contains("unrelated"));
    assert!(
        validate(
            &json!({"columns":["team_id"],"limit":1}),
            &json!({"data":[{"unexpected":1}],"meta":{"total":1}})
        )
        .is_err()
    );
    Ok(())
}
