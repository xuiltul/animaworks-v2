use super::*;
use chrono::Duration;
use std::collections::BTreeMap;
type Time = DateTime<FixedOffset>;
fn iso(t: Time) -> String {
    t.with_timezone(&Utc).format("%FT%TZ").to_string()
}
pub(super) fn pages(route: &str, stop: Option<(&str, Time)>) -> Result<Vec<Value>> {
    let sep = if route.contains('?') { '&' } else { '?' };
    let mut rows = vec![];
    for n in 1..=30 {
        let url = format!("{route}{sep}per_page=100&page={n}");
        let mut response = github::api(&url);
        for seconds in [2, 5] {
            if response.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(seconds));
            response = github::api(&url)
        }
        let data = response?;
        let list = data.as_array().context("page")?;
        for row in list {
            if let Some((key, t)) = stop
                && row[key]
                    .as_str()
                    .and_then(|s| parse_time(s).ok())
                    .is_some_and(|v| v < t)
            {
                return Ok(rows);
            }
            rows.push(row.clone())
        }
        if list.len() < 100 {
            return Ok(rows);
        }
    }
    anyhow::bail!("pagination limit")
}
fn work(cfg: &Value) -> Result<String> {
    let db = rusqlite::Connection::open_with_flags(
        path(cfg, "database")?,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut st =
        db.prepare("select entry_json,input_json from tasks where anima=? and archived=0")?;
    let mut rows = st.query([field(cfg, "agent")?])?;
    let mut out = String::new();
    while let Some(r) = rows.next()? {
        let v = r.get::<_, String>(0)?;
        let entry: Value = serde_json::from_str(&v)?;
        if !matches!(entry["status"].as_str(), Some("done" | "cancelled")) {
            out += &v;
            out += " ";
            out += &r.get::<_, Option<String>>(1)?.unwrap_or_default();
            out += " "
        }
    }
    Ok(out)
}
fn visible(e: &Value, p: &Value, cfg: &Value, refs: Option<&str>) -> bool {
    let Some(refs) = refs else { return true };
    let kind = e["kind"].as_str().unwrap_or("");
    let owner = &p["user"]["login"];
    let own = |s: &Value| s == &cfg["author"] || s == &cfg["reader"];
    if !owner.is_string()
        || own(owner)
        || owner == "dependabot[bot]"
        || kind.starts_with("unlabeled:")
        || e["count"].as_u64().unwrap_or(1) > 1
        || p["draft"].is_null()
        || !p["requested_teams"].as_array().is_some_and(Vec::is_empty)
    {
        return true;
    }
    let number = e["number"].to_string();
    if refs
        .split(|c: char| !c.is_ascii_digit())
        .any(|s| s == number)
    {
        return true;
    }
    for k in ["assignees", "requested_reviewers"] {
        if !p[k]
            .as_array()
            .is_some_and(|a| a.iter().all(|x| !own(&x["login"])))
        {
            return true;
        }
    }
    if p["labels"].as_array().is_none_or(|a| {
        a.iter().any(|l| {
            cfg["labels"]
                .as_array()
                .is_none_or(|set| set.contains(&l["name"]))
        })
    }) {
        return true;
    }
    let ack = e["ack"] == true;
    !(ack && (kind == "review:APPROVED" || p["state"] == "closed" && kind.starts_with("comment")))
}
fn ack(v: &Value) -> bool {
    matches!(
        v.as_str()
            .unwrap_or("")
            .trim()
            .trim_matches([' ', '.', '!', '。', '！'])
            .to_lowercase()
            .as_str(),
        "" | "ok" | "lgtm" | "thanks" | "ありがとうございます" | "確認しました" | "了解です"
    )
}
fn collect(cfg: &Value, repo: &str, lo: Time, hi: Time) -> Result<(Vec<Value>, PullIndex)> {
    let root = format!("repos/{}/{repo}", field(cfg, "organization")?);
    let mut rows = vec![];
    let mut prs = BTreeMap::new();
    let inside = |v: &Value| parse_time(v.as_str()?).ok().filter(|t| *t >= lo && *t < hi);
    for c in pages(
        &format!(
            "{root}/issues/comments?since={}&sort=updated&direction=asc",
            iso(lo)
        ),
        None,
    )? {
        if c["user"]["login"] != cfg["author"] {
            continue;
        }
        let (kind, t) = if let Some(t) = inside(&c["created_at"]) {
            ("comment", t)
        } else if let Some(t) = inside(&c["updated_at"]) {
            ("comment-edited", t)
        } else {
            continue;
        };
        let number = field(&c, "issue_url")?
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .context("issue")?
            .parse::<u64>()?;
        rows.push(json!({"t":iso(t),"repo":repo,"number":number,"kind":kind,"actor":cfg["author"],"url":c["html_url"],"ack":ack(&c["body"])}))
    }
    for e in pages(&format!("{root}/issues/events"), Some(("created_at", lo)))? {
        let label = &e["label"]["name"];
        if e["event"] == "unlabeled"
            && cfg["labels"].as_array().context("labels")?.contains(label)
            && let Some(t) = inside(&e["created_at"])
        {
            rows.push(json!({"t":iso(t),"repo":repo,"number":e["issue"]["number"],"kind":format!("unlabeled:{}",field(&e["label"],"name")?),"actor":e["actor"]["login"],"url":e["issue"]["html_url"]}))
        }
    }
    for p in pages(
        &format!("{root}/pulls?state=all&sort=updated&direction=desc"),
        Some(("updated_at", lo)),
    )? {
        let number = p["number"].as_u64().context("number")?;
        for r in pages(&format!("{root}/pulls/{number}/reviews"), None)? {
            if r["user"]["login"] == cfg["author"]
                && let Some(t) = inside(&r["submitted_at"])
            {
                rows.push(json!({"t":iso(t),"repo":repo,"number":number,"kind":format!("review:{}",field(&r,"state")?),"actor":cfg["author"],"url":r["html_url"],"ack":ack(&r["body"])}))
            }
        }
        prs.insert((repo.into(), number), p);
    }
    Ok((rows, prs))
}
fn collapse(mut items: Vec<Value>) -> Vec<Value> {
    items.sort_by_cached_key(|v| {
        (
            v["t"].to_string(),
            v["repo"].to_string(),
            v["number"].as_u64(),
        )
    });
    let mut out: Vec<Value> = vec![];
    for v in items {
        if let Some(prev) = out.last_mut()
            && v["kind"].as_str().is_some_and(|s| s.starts_with("review:"))
            && ["kind", "repo", "number"].iter().all(|k| v[*k] == prev[*k])
            && v["t"].as_str().and_then(|s| s.get(..16))
                == prev["t"].as_str().and_then(|s| s.get(..16))
        {
            prev["count"] = json!(prev["count"].as_u64().unwrap_or(1) + 1)
        } else {
            out.push(v)
        }
    }
    out
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(
        args.is_empty() || args == ["--dry-run"],
        "unexpected arguments"
    );
    let cursor = path(cfg, "cursor")?;
    let t = now(cfg)?;
    let hi = t - Duration::seconds(60);
    let lo = if cursor.try_exists()? {
        parse_time(
            fs::read_to_string(&cursor)?
                .lines()
                .next()
                .context("cursor")?
                .trim(),
        )?
    } else {
        t - Duration::hours(24)
    };
    let empty = field(cfg, "empty")?;
    field(cfg, "author")?;
    let reader = github::valid(field(cfg, "reader")?)?;
    ensure!(
        github::gh(&["api", "user"])?["login"]
            .as_str()
            .is_some_and(|login| login.eq_ignore_ascii_case(reader)),
        "wrong event reader"
    );
    if hi <= lo {
        println!("{empty}");
        return Ok(());
    }
    let mut events = vec![];
    let mut prs = BTreeMap::new();
    for (rows, index) in reviews::projects(cfg, |repo| collect(cfg, repo, lo, hi))? {
        events.extend(rows);
        prs.extend(index)
    }
    let refs = work(cfg).ok();
    let mut lines = vec![];
    let mut log = String::new();
    for mut e in collapse(events) {
        let repo = field(&e, "repo")?.to_owned();
        let n = e["number"].as_u64().unwrap_or_default();
        let show = visible(
            &e,
            prs.get(&(repo.clone(), n)).unwrap_or(&Value::Null),
            cfg,
            refs.as_deref(),
        );
        e.as_object_mut().context("event")?.remove("ack");
        if let Some(count) = e["count"].as_u64() {
            e["kind"] = json!(format!("{}×{count}", field(&e, "kind")?))
        }
        if show {
            lines.push(format!(
                "{} {repo}#{n} {} by {} {}",
                parse_time(field(&e, "t")?)?
                    .with_timezone(&jst())
                    .format("%m/%d %R"),
                field(&e, "kind")?,
                e["actor"].as_str().unwrap_or("-"),
                e["url"].as_str().unwrap_or("-")
            ))
        }
        log += &format!("{e}\n");
    }
    if args.is_empty() {
        if !log.is_empty() {
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path(cfg, "log")?)?;
            f.write_all(log.as_bytes())?;
            f.sync_all()?
        }
        atomic(&cursor, format!("{}\n", iso(hi)).as_bytes())?
    }
    println!(
        "{}",
        if lines.is_empty() {
            empty.into()
        } else {
            lines.join("\n")
        }
    );
    Ok(())
}
#[test]
fn same_minute_reviews() {
    let a = json!({"kind":"review:APPROVED","repo":"test","number":1,"t":"2026-01-01T12:01:00Z"});
    let mut b = a.clone();
    b["t"] = json!("2026-01-01T12:02:00Z");
    let v = collapse(vec![b, a.clone(), a]);
    assert_eq!(v.len(), 2);
    assert_eq!(v[0]["count"], 2)
}
type PullIndex = BTreeMap<(String, u64), Value>;
