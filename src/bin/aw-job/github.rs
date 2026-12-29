use super::remote::{block, call, client, fetch};
use super::*;
use chrono::{Duration, NaiveDate};
use regex::Regex;
use std::collections::BTreeSet;

pub(super) fn valid(value: &str) -> Result<&str> {
    ensure!(
        !value.is_empty()
            && !value.starts_with(['-', '.'])
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "invalid identifier"
    );
    Ok(value)
}
pub(super) fn repo(cfg: &Value) -> Result<String> {
    Ok(format!(
        "{}/{}",
        valid(field(cfg, "organization")?)?,
        valid(field(cfg, "project")?)?
    ))
}
pub(super) fn gh(args: &[&str]) -> Result<Value> {
    let mut child = tokio::process::Command::new("gh");
    child.args(args);
    block(call(child))
}
pub(super) fn api(route: &str) -> Result<Value> {
    gh(&["api", route])
}
fn lookup(cfg: &Value, tag: &str, fields: &[&str]) -> Result<&'static str> {
    let project = fields[5];
    if project == "-" || fields[6] == "-" {
        return Ok("NO_ISSUE");
    }
    let issue = fields[6].parse::<u64>()?;
    let r = format!(
        "{}/{}",
        valid(field(cfg, "organization")?)?,
        valid(project)?
    );
    let info = api(&format!("repos/{r}/issues/{issue}"))?;
    let mut merged = false;
    if r == repo(cfg)? && fields[7] != "-" {
        let pr = fields[7].parse::<u64>()?;
        let data = api(&format!("repos/{r}/pulls/{pr}"))?;
        if data["merged"] == true {
            let sha = valid(field(&data, "merge_commit_sha")?)?;
            let diff = api(&format!("repos/{r}/compare/{sha}...{tag}"))?;
            let reference = Regex::new(&format!(r"#{pr}\b"))?;
            if matches!(field(&diff, "status")?, "ahead" | "identical")
                || diff["commits"]
                    .as_array()
                    .context("invalid comparison")?
                    .iter()
                    .any(|c| {
                        reference.is_match(c["commit"]["message"].as_str().unwrap_or_default())
                    })
            {
                return Ok(if fields[8] == "reflect" {
                    "READY"
                } else {
                    "DEPLOYED"
                });
            }
            merged = true;
        }
    }
    let closed = field(&info, "state")? == "closed";
    Ok(if closed && info["state_reason"] == "not_planned" {
        "DROPPED"
    } else if merged {
        "MERGED"
    } else if closed {
        "CLOSED"
    } else {
        "OPEN"
    })
}
fn ledger(text: &str, at: DateTime<FixedOffset>) -> Result<Vec<String>> {
    let mut lines = vec![];
    for line in text.lines().skip(1).filter(|l| !l.is_empty()) {
        let f = line.split('\t').collect::<Vec<_>>();
        ensure!(f.len() >= 7, "invalid ledger");
        if f[6] != "open" {
            continue;
        }
        let t = if f[5].len() == 10 {
            format!("{} 23:59", f[5])
        } else {
            f[5].to_owned()
        };
        let deadline = NaiveDateTime::parse_from_str(&t, "%Y-%m-%d %H:%M")?;
        let current = at.naive_local();
        if deadline <= current + Duration::hours(6) {
            let state = if (current - deadline).num_minutes() > 0 {
                "OVERDUE"
            } else {
                "SOON"
            };
            lines.push((
                deadline,
                format!(
                    "ledger {state}\t{}\t{}\troom={}\t{}\tmid={}",
                    f[5], f[2], f[1], f[3], f[4]
                ),
            ));
        }
    }
    lines.sort();
    Ok(lines.into_iter().map(|v| v.1).collect())
}
fn loops(dir: &Path, ts: i64, seen: &mut BTreeSet<String>, out: &mut Vec<String>) -> Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        let name = name.to_string_lossy();
        let Some(name) = name.strip_suffix(".alive") else {
            continue;
        };
        if !e.file_type()?.is_file() {
            continue;
        }
        let ended = dir.join(format!("{name}.exit"));
        if ended.try_exists()? {
            let note = fs::read_to_string(ended)?;
            let line = format!("loop {name} ENDED {}", note.trim());
            if ["FOUND", "ERROR", "KILLED", "DIED"]
                .iter()
                .any(|x| note.contains(x))
                && seen.insert(line.clone())
            {
                out.push(line)
            }
            continue;
        }
        let content = fs::read_to_string(e.path())?;
        let number = |key: &str| {
            content
                .split_whitespace()
                .find_map(|p| p.strip_prefix(key))
                .and_then(|s| s.parse::<i32>().ok())
        };
        let interval = i64::from(number("interval=").unwrap_or(300));
        let pid = number("pid=").unwrap_or(0);
        if ts - e.metadata()?.mtime() > interval * 2 + 60
            || pid <= 0
            || unsafe { libc::kill(pid, 0) } != 0
        {
            out.push(format!("loop {name} STALE pid={pid}"))
        }
    }
    Ok(())
}
/// The workflows that decide which prod tag is live.
const LIVE_RELEASE: &str = "one-click-release.yml";
const LIVE_E2E: &str = "api-e2e-prod.yml";
const LIVE_MANUAL: &str = "ecs-deploy-prod.yml";
const RUN_FIELDS: &str =
    "databaseId,displayTitle,headSha,status,conclusion,createdAt,updatedAt,event";

/// The prod tag promises are judged against: the newest One-Click Release whose run and its
/// production E2E both succeeded. A tag cut by a release still deploying or testing does not
/// count yet. The error is the HOLD reason.
fn live_tag(cfg: &Value) -> std::result::Result<String, &'static str> {
    let r = repo(cfg).map_err(|_| "parse")?;
    let prefix = field(cfg, "tag_prefix")
        .and_then(valid)
        .map_err(|_| "parse")?;
    let pages = gh(&[
        "api",
        "--paginate",
        "--slurp",
        &format!("repos/{r}/git/matching-refs/tags/{prefix}"),
    ])
    .map_err(|_| "tags")?;
    let mut tags = vec![];
    for page in pages.as_array().ok_or("tags")? {
        for row in page.as_array().ok_or("tags")? {
            let name = row["ref"]
                .as_str()
                .and_then(|s| s.strip_prefix("refs/tags/"))
                .ok_or("tags")?;
            let mut sha = row["object"]["sha"].as_str().ok_or("tags")?.to_owned();
            if live_shape(prefix, name) && row["object"]["type"] == "tag" {
                // An annotated tag points at a tag object: follow it to the commit.
                let object = api(&format!(
                    "repos/{r}/git/tags/{}",
                    valid(&sha).map_err(|_| "tags")?
                ))
                .map_err(|_| "tags")?;
                sha = object["object"]["sha"].as_str().ok_or("tags")?.to_owned();
            }
            tags.push((name.to_owned(), sha));
        }
    }
    let runs = |workflow: &str, limit: &str, why: &'static str| {
        gh(&[
            "run",
            "list",
            "-R",
            &r,
            "--workflow",
            workflow,
            "-L",
            limit,
            "--json",
            RUN_FIELDS,
        ])
        .ok()
        .and_then(|v| v.as_array().cloned())
        .ok_or(why)
    };
    let release = runs(LIVE_RELEASE, "20", "release-runs")?;
    let e2e = runs(LIVE_E2E, "40", "e2e-runs")?;
    let manual = runs(LIVE_MANUAL, "10", "manual-runs")?;
    pick_live(prefix, &tags, &release, &e2e, &manual)
}
/// `prod-<n>.<n>.<n>` and nothing else.
fn live_shape(prefix: &str, tag: &str) -> bool {
    tag.strip_prefix(prefix).is_some_and(|v| {
        let parts = v.split('.').collect::<Vec<_>>();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    })
}
/// The shell's jq, on the fetched lists:
/// - releases in creation order; a release's E2E is a run titled `… / <release run id>`, or a
///   workflow_dispatch run started after the release finished and before the next one began.
///   The newest such E2E decides.
/// - a release counts when it and its E2E completed with success and a prod tag points at its
///   headSha (the newest such tag). The last release that counts is live.
/// - an ecs-deploy-prod run created after it that succeeded or is still going: HOLD, since that
///   run's headSha (main) does not tell which version is in production.
fn pick_live(
    prefix: &str,
    tags: &[(String, String)],
    releases: &[Value],
    e2e: &[Value],
    manual: &[Value],
) -> std::result::Result<String, &'static str> {
    let at = |v: &Value, k: &str| {
        v[k].as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .ok_or("parse")
    };
    let succeeded = |v: &Value| v["status"] == "completed" && v["conclusion"] == "success";
    let version = |t: &str| -> Vec<u128> {
        t[prefix.len()..]
            .split('.')
            .map(|n| n.parse().unwrap_or(u128::MAX))
            .collect()
    };
    let mut order = releases
        .iter()
        .map(|d| Ok((at(d, "createdAt")?, d)))
        .collect::<std::result::Result<Vec<_>, &'static str>>()?;
    order.sort_by_key(|(t, _)| *t);
    let mut live = None;
    for (i, &(created, d)) in order.iter().enumerate() {
        let id = d["databaseId"].as_u64().ok_or("parse")?;
        let done = at(d, "updatedAt")?;
        let head = d["headSha"].as_str().ok_or("parse")?;
        let next = order.get(i + 1).map(|n| n.0);
        let suffix = format!("/ {id}");
        let mut test: Option<(DateTime<FixedOffset>, &Value)> = None;
        for x in e2e {
            let started = at(x, "createdAt")?;
            let title = x["displayTitle"].as_str().ok_or("parse")?;
            let by_hand = x["event"] == "workflow_dispatch"
                && started >= done
                && next.is_none_or(|n| started < n);
            if (title.ends_with(&suffix) || by_hand) && test.is_none_or(|(t, _)| started >= t) {
                test = Some((started, x))
            }
        }
        let tag = tags
            .iter()
            .filter(|(t, sha)| live_shape(prefix, t) && sha == head)
            .max_by_key(|(t, _)| version(t));
        if succeeded(d)
            && test.is_some_and(|(_, x)| succeeded(x))
            && let Some((t, _)) = tag
        {
            live = Some((created, t.clone()))
        }
    }
    let (created, tag) = live.ok_or("no-verified-release")?;
    for m in manual {
        if at(m, "createdAt")? > created
            && (m["status"] != "completed" || m["conclusion"] == "success")
        {
            return Err("manual-deploy-after-release");
        }
    }
    valid(&tag).map_err(|_| "parse")?;
    Ok(tag)
}
/// The iOS app repository (`app_project`, in the same organization). Its App Store bundle is
/// `ios_bundle`.
fn app_project(cfg: &Value) -> Result<&str> {
    valid(field(cfg, "app_project")?)
}

/// Whether a watched row belongs to the app. Without `app_project`, every row of another
/// repository counts, so the check says HOLD instead of quietly skipping the store.
fn app_row(cfg: &Value, project: &str) -> bool {
    match app_project(cfg) {
        Ok(app) => project == app,
        Err(_) => project != "-" && cfg["project"].as_str() != Some(project),
    }
}

/// The JP App Store's current iOS version, its release day (JST, `YYYYMMDD`) and the
/// `ios-v<version>_<YYYYMMDD>` tags cut on or before that day (version order).
struct IosStore {
    ver: String,
    rel: String,
    tags: Vec<String>,
}

/// A calendar day written `YYYYMMDD` (no 20260229, month 13 or year 0).
fn real_ymd(s: &str) -> bool {
    s.len() == 8
        && s.bytes().all(|b| b.is_ascii_digit())
        && &s[..4] != "0000"
        && NaiveDate::parse_from_str(s, "%Y%m%d").is_ok()
}

/// `currentVersionReleaseDate` as the JST day. Fractional seconds are dropped; the rest must
/// read back unchanged (`2026-02-29T00:00:00Z` is refused, not moved to 3/1).
fn store_release(raw: &str) -> Option<String> {
    let s = Regex::new(r"\.[0-9]+Z$")
        .ok()?
        .replace(raw, "Z")
        .into_owned();
    let t = NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%SZ").ok()?;
    (t.format("%Y-%m-%dT%H:%M:%SZ").to_string() == s)
        .then(|| (t + Duration::hours(9)).format("%Y%m%d").to_string())
        .filter(|d| real_ymd(d))
}

fn version_key(tag: &str) -> String {
    Regex::new(r"\d+")
        .map(|digits| {
            digits
                .replace_all(tag, |c: &regex::Captures| format!("{:0>24}", &c[0]))
                .into_owned()
        })
        .unwrap_or_else(|_| tag.to_owned())
}

fn store_json(cfg: &Value) -> Result<Value> {
    if let Some(file) = cfg.get("fixture") {
        // Tests only: native jobs refuse a `fixture` key (src/native.rs).
        let data: Value =
            serde_json::from_slice(&fs::read(file.as_str().context("invalid fixture")?)?)?;
        ensure!(!data["store"].is_null(), "store lookup failed");
        return Ok(data["store"].clone());
    }
    let bundle = valid(field(cfg, "ios_bundle")?)?;
    let url = format!("https://itunes.apple.com/lookup?bundleId={bundle}&country=jp");
    // The CDN keeps the plain URL's answer for up to a day, so a new release shows up late.
    // A query that changes every time gets past it; the plain one stays as the fallback.
    let unique = format!(
        "{url}&t={}{}",
        Utc::now().timestamp(),
        uuid::Uuid::new_v4().simple()
    );
    let get = |url: String| block(async { fetch(client()?.get(url)).await });
    newer_store(get(unique), get(url))
}

/// The answer's version as numbers, or None when it is missing or malformed.
fn store_version(answer: &Value) -> Option<Vec<u64>> {
    let ver = answer["results"][0]["version"].as_str()?;
    if !Regex::new(r"^[0-9]+(\.[0-9]+)*$").is_ok_and(|re| re.is_match(ver)) {
        return None;
    }
    ver.split('.').map(|n| n.parse().ok()).collect()
}

/// One whole answer, never a mix: the newer version, and the fresh one on a tie.
/// With no usable version in either, the caller reports it as before.
fn newer_store(fresh: Result<Value>, plain: Result<Value>) -> Result<Value> {
    match (fresh, plain) {
        (Ok(fresh), Ok(plain)) => Ok(if store_version(&fresh) >= store_version(&plain) {
            fresh
        } else {
            plain
        }),
        (fresh, plain) => fresh.or(plain),
    }
}

/// Anything unreadable is a reason, never a store state.
fn ios_store(cfg: &Value) -> std::result::Result<IosStore, String> {
    let org = field(cfg, "organization")
        .and_then(valid)
        .map_err(|_| "config")?;
    let app = app_project(cfg).map_err(|_| "config-app_project")?;
    if cfg.get("fixture").is_none() {
        field(cfg, "ios_bundle")
            .and_then(valid)
            .map_err(|_| "config-ios_bundle")?;
    }
    let j = store_json(cfg).map_err(|_| "store-lookup")?;
    let ver = j["results"][0]["version"].as_str().unwrap_or_default();
    if !Regex::new(r"^[0-9]+(\.[0-9]+)*$").is_ok_and(|re| re.is_match(ver)) {
        return Err("store-version".into());
    }
    let rel = j["results"][0]["currentVersionReleaseDate"]
        .as_str()
        .and_then(store_release)
        .ok_or("store-release-date")?;
    let pages = gh(&[
        "api",
        "--paginate",
        "--slurp",
        &format!("repos/{org}/{app}/git/matching-refs/tags/ios-v{ver}_"),
    ])
    .map_err(|_| "ios-tags-fetch")?;
    let (mut kept, mut bad) = (vec![], vec![]);
    for page in pages.as_array().ok_or("ios-tags-fetch")? {
        for row in page.as_array().ok_or("ios-tags-fetch")? {
            let tag = row["ref"]
                .as_str()
                .and_then(|r| r.strip_prefix("refs/tags/"))
                .ok_or("ios-tags-fetch")?;
            let day = tag.rsplit_once('_').map_or(tag, |p| p.1);
            if valid(tag).is_err() || !real_ymd(day) {
                bad.push(tag.to_owned());
            } else if day <= rel.as_str() {
                // A tag cut after the release day is a TestFlight-only build.
                kept.push(tag.to_owned());
            }
        }
    }
    if !bad.is_empty() {
        return Err(format!("ios-tag-date({})", bad.join(",")));
    }
    if kept.is_empty() {
        return Err("no-ios-tag-on-or-before-release".into());
    }
    kept.sort_by_key(|t| version_key(t));
    Ok(IosStore {
        ver: ver.to_owned(),
        rel,
        tags: kept,
    })
}

/// "yes" only when every candidate tag contains the merge
/// commit; candidates that disagree, or any failed comparison, are "unknown".
fn app_pr_in_store(
    cfg: &Value,
    store: &std::result::Result<IosStore, String>,
    pr: &str,
) -> &'static str {
    let Ok(store) = store else {
        return "unknown";
    };
    let (Ok(org), Ok(app), Ok(pr)) = (
        field(cfg, "organization").and_then(valid),
        app_project(cfg),
        pr.parse::<u64>(),
    ) else {
        return "unknown";
    };
    let Ok(data) = api(&format!("repos/{org}/{app}/pulls/{pr}")) else {
        return "unknown";
    };
    let Some(sha) = data["merge_commit_sha"]
        .as_str()
        .filter(|_| data["merged"] == true)
    else {
        return "notmerged";
    };
    if valid(sha).is_err() {
        return "unknown";
    }
    let (mut inside, mut outside) = (0, 0);
    for tag in &store.tags {
        let Ok(diff) = api(&format!("repos/{org}/{app}/compare/{sha}...{tag}")) else {
            return "unknown";
        };
        match diff["status"].as_str() {
            Some("ahead" | "identical") => inside += 1,
            Some("behind" | "diverged") => outside += 1,
            _ => return "unknown",
        }
    }
    match (inside, outside) {
        (1.., 0) => "yes",
        (0, 1..) => "no",
        _ => "unknown",
    }
}

/// What a finished check may record: `promise-watch-last.txt` ("tag day", shared with the
/// shell) and, when the store was read and no READY_IOS is pending,
/// `promise-watch-ios-last.txt` ("ios=<version> day", the shell's format).
struct Checkpoint {
    last: String,
    ios: Option<String>,
}

fn watch(
    cfg: &Value,
    dir: &Path,
    time: DateTime<FixedOffset>,
    seen: &mut BTreeSet<String>,
    lines: &mut Vec<String>,
) -> Result<Option<Checkpoint>> {
    let tag = match live_tag(cfg) {
        Ok(tag) => tag,
        Err(why) => {
            lines.push(format!(
                "watch HOLD: 本番反映と本番 E2E の成功を確かめられない（{why}・連絡の要否は判定していない）"
            ));
            return Ok(None);
        }
    };
    let day = time.format("%F");
    let checkpoint = format!("{tag} {day}");
    let store = ios_store(cfg);
    let ioskey = match &store {
        Ok(s) => format!("ios={} {day}", s.ver),
        Err(_) => format!("ios=? {day}"),
    };
    let recorded = |name: &str| {
        fs::read_to_string(dir.join(name))
            .ok()
            .map(|s| s.trim().to_owned())
    };
    if recorded("promise-watch-last.txt").as_deref() == Some(checkpoint.as_str())
        && recorded("promise-watch-ios-last.txt").as_deref() == Some(ioskey.as_str())
    {
        return Ok(None);
    }
    let iosver = store.as_ref().ok().map(|s| s.ver.clone());
    let watch = fs::read_to_string(dir.join("promise-watch.tsv"))?;
    let mut unknown = vec![];
    let mut ios_pending = 0;
    for row in watch.lines().skip(1).filter(|l| !l.is_empty()) {
        let f = row.split('\t').collect::<Vec<_>>();
        ensure!(f.len() >= 11, "invalid watch");
        if f[10] != "watch" && Some(f[10]) != cfg["owner_status"].as_str() {
            continue;
        }
        let app = app_row(cfg, f[5]);
        let in_store = |state: &'static str| -> Result<&'static str> {
            Ok(match app_pr_in_store(cfg, &store, f[7]) {
                "yes" if f[8] == "reflect" => "READY_IOS",
                "yes" => "DEPLOYED_IOS",
                "unknown" => anyhow::bail!("store comparison"),
                _ => state,
            })
        };
        let state = if app && f[7] != "-" && f[6] == "-" {
            // An app row with only a PR is still checked against the store.
            in_store("NO_ISSUE")
        } else if app && f[7] != "-" {
            lookup(cfg, &tag, &f).and_then(in_store)
        } else {
            lookup(cfg, &tag, &f)
        };
        let Ok(state) = state else {
            unknown.push(f[0]);
            continue;
        };
        if state == "READY_IOS" {
            ios_pending += 1;
        }
        // App rows are remembered per store version, so a new iOS release reports a CLOSED
        // row again.
        let key = match (&iosver, app) {
            (Some(v), true) => format!("watch {state} {} ios={v}", f[0]),
            _ => format!("watch {state} {}", f[0]),
        };
        let report = match state {
            "READY" | "READY_IOS" => true,
            "CLOSED" | "DROPPED" | "DEPLOYED" | "DEPLOYED_IOS" => seen.insert(key),
            _ => false,
        };
        if report {
            lines.push(format!(
                "watch {state}\t{}\t{}\t{}#{}\tpr={}\t{}\t{}\t{}",
                f[0], f[2], f[5], f[6], f[7], f[4], f[8], f[9]
            ))
        }
    }
    if let Ok(s) = &store
        && seen.insert(format!("watch IOS_STORE ver={}", s.ver))
    {
        lines.push(format!(
            "watch IOS_STORE ver={} released={} tags={} state=ok",
            s.ver,
            s.rel,
            s.tags.join(" ")
        ));
    }
    if !unknown.is_empty() {
        let ios = match &store {
            Ok(_) => "ok".to_owned(),
            Err(why) => format!("unknown:{why}"),
        };
        lines.push(format!(
            "watch HOLD: incomplete data (UNKNOWN: {} ios={ios})",
            unknown.join(" ")
        ));
        return Ok(None);
    }
    Ok(Some(Checkpoint {
        last: checkpoint,
        ios: (store.is_ok() && ios_pending == 0).then_some(ioskey),
    }))
}
pub fn promises(_: &[String], cfg: &Value) -> Result<()> {
    let dir = path(cfg, "state")?;
    let time = now(cfg)?;
    let f = dir.join("promise-cron-seen.txt");
    let mut seen = if f.try_exists()? {
        fs::read_to_string(&f)?
            .lines()
            .map(str::to_string)
            .collect()
    } else {
        BTreeSet::new()
    };
    let mut lines = ledger(
        &fs::read_to_string(dir.join("customer-promises.tsv"))?,
        time,
    )?;
    let checkpoint = watch(cfg, &dir, time, &mut seen, &mut lines).unwrap_or_else(|_| {
        lines.push("watch HOLD: incomplete data".into());
        None
    });
    loops(&dir.join("watch"), time.timestamp(), &mut seen, &mut lines)?;
    if !seen.is_empty() {
        atomic(
            &f,
            format!("{}\n", seen.into_iter().collect::<Vec<_>>().join("\n")).as_bytes(),
        )?
    }
    if let Some(value) = checkpoint {
        atomic(
            &dir.join("promise-watch-last.txt"),
            format!("{}\n", value.last).as_bytes(),
        )?;
        if let Some(ios) = value.ios {
            atomic(
                &dir.join("promise-watch-ios-last.txt"),
                format!("{ios}\n").as_bytes(),
            )?
        }
    }
    if lines.is_empty() {
        println!("PROMISES_OK")
    } else {
        println!("PROMISES_ATTENTION n={}\n{}", lines.len(), lines.join("\n"))
    }
    Ok(())
}
fn pending(list: &[Value], cursor: &str) -> usize {
    list.iter()
        .position(|v| v["tagName"] == cursor)
        .unwrap_or(1.min(list.len()))
}
fn notes(body: &str, visible: &BTreeSet<u64>) -> Result<String> {
    let re = Regex::new(r"^### \[#(\d+)\](?:\([^)]*\))?\s*(.*)")?;
    let links = Regex::new(r"\(https://github\.com/[^)]*\)")?;
    let mut out = vec![];
    let mut high = false;
    for line in body.lines() {
        if line.starts_with("# ") {
            high = line.starts_with("# ハイライト");
            continue;
        }
        if let Some(m) = re.captures(line) {
            let n = m[1].parse::<u64>()?;
            let label = if visible.contains(&n) {
                " [user-visible]"
            } else {
                ""
            };
            out.push(format!(
                "- #{n}{label} {}",
                m[2].rsplit_once(" @").map_or(&m[2], |p| p.0)
            ));
        } else if line.starts_with("## ") || high && !line.trim().is_empty() && line != "---" {
            out.push(links.replace_all(line, "").into_owned())
        }
    }
    Ok(out.join("\n"))
}
pub fn releases(_: &[String], cfg: &Value) -> Result<()> {
    let cursor = path(cfg, "cursor")?;
    let r = repo(cfg)?;
    let list = gh(&[
        "release",
        "list",
        "-R",
        &r,
        "--limit",
        "20",
        "--json",
        "tagName,name,publishedAt",
    ])?;
    let list = list.as_array().context("release list")?;
    if list.is_empty() {
        return Ok(());
    }
    let latest = valid(field(&list[0], "tagName")?)?;
    if !cursor.try_exists()? {
        return atomic(&cursor, format!("{latest}\n").as_bytes());
    }
    let list = &list[..pending(list, fs::read_to_string(&cursor)?.trim())];
    if list.is_empty() {
        return Ok(());
    }
    let runs = gh(&[
        "run",
        "list",
        "-R",
        &r,
        "--workflow",
        field(cfg, "workflow")?,
        "--limit",
        "40",
        "--json",
        "databaseId,headSha,status,conclusion,createdAt",
    ])?;
    let mut success = None;
    for (i, item) in list.iter().enumerate() {
        let tag = valid(field(item, "tagName")?)?;
        let mut reference = api(&format!("repos/{r}/git/ref/tags/{tag}"))?;
        if reference["object"]["type"] == "tag" {
            let sha = valid(field(&reference["object"], "sha")?)?;
            reference = api(&format!("repos/{r}/git/tags/{sha}"))?
        }
        let sha = field(&reference["object"], "sha")?;
        if let Some(run) = runs
            .as_array()
            .context("invalid runs")?
            .iter()
            .find(|v| v["headSha"] == sha && v["conclusion"] == "success")
        {
            success = Some((i, run["databaseId"].clone()));
            break;
        }
    }
    let (index, deploy) = if let Some((i, id)) = success {
        (i, format!("verified by later or matching deployment {id}"))
    } else {
        if now(cfg)? - parse_time(field(list.last().unwrap(), "publishedAt")?)?
            <= Duration::hours(6)
        {
            return Ok(());
        }
        (0, "UNVERIFIED 本番反映は未確認".into())
    };
    let rows = gh(&[
        "pr",
        "list",
        "-R",
        &r,
        "--state",
        "merged",
        "--label",
        "user-visible",
        "--limit",
        "500",
        "--json",
        "number",
    ])?;
    let visible = rows
        .as_array()
        .context("PR list")?
        .iter()
        .filter_map(|v| v["number"].as_u64())
        .collect();
    let mut output = vec![];
    for item in list[index..].iter().rev() {
        let tag = valid(field(item, "tagName")?)?;
        let body = gh(&["release", "view", tag, "-R", &r, "--json", "body"])?;
        let text = field(&body, "body")?;
        let file = cursor.with_file_name(format!("release-body-{tag}.md"));
        atomic(&file, text.as_bytes())?;
        output.push(format!(
            "===== リリース: {tag} =====\ndeploy: {deploy}\n{}\n{}",
            file.display(),
            notes(text, &visible)?
        ));
    }
    println!("{}", output.join("\n"));
    std::io::stdout().flush()?;
    atomic(
        &cursor,
        format!("{}\n", field(&list[index], "tagName")?).as_bytes(),
    )
}
#[test]
fn test_notes() -> Result<()> {
    let text = "# ハイライト\nFirst\n# All\n## Changes\n### [#13](url) Item @bot";
    assert_eq!(
        notes(text, &BTreeSet::from([13]))?,
        "First\n## Changes\n- #13 [user-visible] Item"
    );
    assert_eq!(pending(&[json!({"tagName":"r1"})], "r1"), 0);
    Ok(())
}
#[test]
fn due_soon() -> Result<()> {
    let rows = "header\na\tb\tc\td\te\t2026-01-01\topen";
    assert!(ledger(rows, parse_time("2026-01-01T18:00")?)?[0].contains("SOON"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_store_answer_wins_whole() {
        let a = |ver: &str, day: &str| {
            Ok(json!({"results":[{"version":ver,"currentVersionReleaseDate":day}]}))
        };
        let fail = || Err(anyhow::anyhow!("offline"));
        let pick = |fresh, plain| {
            newer_store(fresh, plain).ok().map(|v: Value| {
                let r = &v["results"][0];
                format!("{}/{}", r["version"], r["currentVersionReleaseDate"]).replace('"', "")
            })
        };
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(pick(a("1.0.16", "f"), a("1.0.15", "p")), some("1.0.16/f"));
        assert_eq!(pick(a("1.0.15", "f"), a("1.0.16", "p")), some("1.0.16/p"));
        assert_eq!(pick(a("1.0.16", "f"), a("1.0.16", "p")), some("1.0.16/f"));
        assert_eq!(pick(a("1.0.10", "f"), a("1.0.9", "p")), some("1.0.10/f"));
        assert_eq!(pick(a("1.0.9", "f"), a("1.0.10", "p")), some("1.0.10/p"));
        assert_eq!(pick(fail(), a("1.0.15", "p")), some("1.0.15/p"));
        assert_eq!(pick(a("1.0.16", "f"), fail()), some("1.0.16/f"));
        assert_eq!(pick(fail(), fail()), None);
        // A malformed version loses to a usable one; two malformed ones stay malformed.
        assert_eq!(pick(a("1.0.x", "f"), a("1.0.15", "p")), some("1.0.15/p"));
        assert_eq!(pick(a("1.0.16", "f"), a("", "p")), some("1.0.16/f"));
        assert_eq!(pick(a("1.0.x", "f"), a("", "p")), some("1.0.x/f"));
        let empty = || Ok(json!({"resultCount":0,"results":[]}));
        assert_eq!(pick(empty(), a("1.0.15", "p")), some("1.0.15/p"));
    }

    #[test]
    fn real_ymd_accepts_calendar_days_only() {
        assert!(real_ymd("20261212"));
        assert!(real_ymd("20240229"), "a real leap day");
        assert!(!real_ymd("20260229"));
        assert!(!real_ymd("20261301"));
        assert!(!real_ymd("20261131"));
        assert!(!real_ymd("00000101"));
        assert!(!real_ymd("2026121"));
        assert!(!real_ymd("2026-12-1"));
    }

    #[test]
    fn store_release_is_the_jst_day_and_refuses_rolled_dates() {
        assert_eq!(
            store_release("2026-12-12T01:00:00Z").as_deref(),
            Some("20261212")
        );
        assert_eq!(
            store_release("2026-12-11T15:30:00Z").as_deref(),
            Some("20261212")
        );
        assert_eq!(
            store_release("2026-12-11T14:59:59.120Z").as_deref(),
            Some("20261211")
        );
        assert_eq!(
            store_release("2024-02-29T00:00:00Z").as_deref(),
            Some("20240229")
        );
        // jq would move these to 3/1; they are unknown, not a release day.
        assert_eq!(store_release("2026-02-29T00:00:00Z"), None);
        assert_eq!(store_release("2026-12-12"), None);
        assert_eq!(store_release(""), None);
        assert_eq!(store_release("2026-12-12T01:00:00+09:00"), None);
    }

    #[test]
    fn version_key_orders_like_sort_v() {
        let mut tags = vec![
            "ios-v1.0.15_20261211".to_owned(),
            "ios-v1.0.15_20261209".to_owned(),
            "ios-v1.0.15_20261210".to_owned(),
        ];
        tags.sort_by_key(|t| version_key(t));
        assert_eq!(
            tags,
            [
                "ios-v1.0.15_20261209",
                "ios-v1.0.15_20261210",
                "ios-v1.0.15_20261211"
            ]
        );
    }
}
#[test]
fn live_tag_waits_for_the_release_and_its_production_e2e() {
    // One-Click Release runs: 0.14 (verified), then 0.15.
    let run = |id: u64, sha: &str, state: &str, created: &str, updated: &str| {
        let (status, conclusion) = match state {
            "success" | "failure" | "cancelled" | "skipped" => ("completed", state),
            s => (s, ""),
        };
        json!({"databaseId":id,"displayTitle":format!("run {id}"),"headSha":sha,"status":status,
            "conclusion":conclusion,"createdAt":created,"updatedAt":updated,"event":"workflow_dispatch"})
    };
    let e2e = |of: u64, state: &str, created: &str, event: &str| {
        let mut v = run(9_000 + of % 1000, "main-sha", state, created, created);
        v["displayTitle"] = json!(format!("Production API E2E Tests / {of}"));
        v["event"] = json!(event);
        v
    };
    let tags = [
        ("prod-0.14.0".to_string(), "sha14".to_string()),
        ("prod-0.15.0".to_string(), "sha15".to_string()),
        ("prod-0.15.0-rc1".to_string(), "sha15".to_string()),
        ("ios-v1.0.16".to_string(), "sha15".to_string()),
    ];
    let r14 = run(
        14,
        "sha14",
        "success",
        "2026-12-19T03:49:18Z",
        "2026-12-19T04:34:37Z",
    );
    let e14 = e2e(14, "success", "2026-12-19T04:35:00Z", "workflow_run");
    let r15 = |state: &str| {
        run(
            15,
            "sha15",
            state,
            "2026-12-22T10:37:09Z",
            "2026-12-22T11:28:04Z",
        )
    };
    let e15 = |state: &str| e2e(15, state, "2026-12-22T11:28:06Z", "workflow_run");
    let pick = |rel: &[Value], tests: &[Value], manual: &[Value]| {
        pick_live("prod-", &tags, rel, tests, manual)
    };
    let ok = |t: &str| Ok(t.to_string());

    // deploy 中・deploy 失敗: 0.15 is tagged, but 0.14 stays the base.
    assert_eq!(
        pick(
            &[r15("in_progress"), r14.clone()],
            std::slice::from_ref(&e14),
            &[]
        ),
        ok("prod-0.14.0")
    );
    assert_eq!(
        pick(
            &[r15("failure"), r14.clone()],
            std::slice::from_ref(&e14),
            &[]
        ),
        ok("prod-0.14.0")
    );
    // deploy 済み・E2E 中, E2E 失敗, E2E skipped, no E2E yet.
    for state in ["in_progress", "queued", "failure", "skipped"] {
        let tests = [e15(state), e14.clone()];
        assert_eq!(
            pick(&[r15("success"), r14.clone()], &tests, &[]),
            ok("prod-0.14.0"),
            "{state}"
        );
    }
    assert_eq!(
        pick(
            &[r15("success"), r14.clone()],
            std::slice::from_ref(&e14),
            &[]
        ),
        ok("prod-0.14.0")
    );
    // E2E 成功: 0.15 becomes the base (same day: the checkpoint "tag day" changes, so no SKIP).
    assert_eq!(
        pick(
            &[r15("success"), r14.clone()],
            &[e15("success"), e14.clone()],
            &[]
        ),
        ok("prod-0.15.0")
    );
    // An earlier skipped E2E of the same release does not hide the later success, and the
    // newest decides when a success is followed by a failure.
    let skipped = e2e(15, "skipped", "2026-12-22T11:02:05Z", "workflow_run");
    assert_eq!(
        pick(
            &[r15("success"), r14.clone()],
            &[e15("success"), skipped.clone(), e14.clone()],
            &[]
        ),
        ok("prod-0.15.0")
    );
    let later_fail = e2e(15, "failure", "2026-12-22T12:00:00Z", "workflow_run");
    assert_eq!(
        pick(
            &[r15("success"), r14.clone()],
            &[later_fail, e15("success"), e14.clone()],
            &[]
        ),
        ok("prod-0.14.0")
    );
    // E2E 失敗の後に手動 E2E 成功 (its title carries its own run id, not the release's).
    let by_hand = |state: &str, at: &str| e2e(51065458974, state, at, "workflow_dispatch");
    let tests = [
        by_hand("success", "2026-12-22T13:08:35Z"),
        by_hand("cancelled", "2026-12-22T11:59:21Z"),
        e15("failure"),
        e14.clone(),
    ];
    assert_eq!(
        pick(&[r15("success"), r14.clone()], &tests, &[]),
        ok("prod-0.15.0")
    );
    // A dispatched E2E before the release finished, or after the next release began, is not its E2E.
    let early = [
        by_hand("success", "2026-12-22T11:00:00Z"),
        e15("failure"),
        e14.clone(),
    ];
    assert_eq!(
        pick(&[r15("success"), r14.clone()], &early, &[]),
        ok("prod-0.14.0")
    );
    let r16 = run(
        16,
        "sha16",
        "in_progress",
        "2026-12-22T13:00:00Z",
        "2026-12-22T13:05:00Z",
    );
    assert_eq!(
        pick(&[r16.clone(), r15("success"), r14.clone()], &tests, &[]),
        ok("prod-0.14.0")
    );
    // One-Click での切戻し: a later release of 0.14's commit, verified, makes 0.14 live again.
    let back = run(
        17,
        "sha14",
        "success",
        "2026-12-23T01:00:00Z",
        "2026-12-23T01:40:00Z",
    );
    let back_e2e = e2e(17, "success", "2026-12-23T01:41:00Z", "workflow_run");
    assert_eq!(
        pick(
            &[back.clone(), r15("success"), r14.clone()],
            &[back_e2e.clone(), e15("success"), e14.clone()],
            &[]
        ),
        ok("prod-0.14.0")
    );
    // ecs-deploy-prod after the live release: running or succeeded holds, failed or earlier does not.
    let verified = [r15("success"), r14.clone()];
    let tests = [e15("success"), e14.clone()];
    for (state, created, want) in [
        (
            "success",
            "2026-12-22T15:00:00Z",
            Err("manual-deploy-after-release"),
        ),
        (
            "in_progress",
            "2026-12-22T15:00:00Z",
            Err("manual-deploy-after-release"),
        ),
        ("failure", "2026-12-22T15:00:00Z", ok("prod-0.15.0")),
        ("success", "2026-12-21T15:00:00Z", ok("prod-0.15.0")),
    ] {
        let m = run(99, "main-sha", state, created, created);
        assert_eq!(pick(&verified, &tests, &[m]), want, "{state} {created}");
    }
    // 成功した反映なし, or a verified release with no prod tag on its commit.
    assert_eq!(pick(&[], &[], &[]), Err("no-verified-release"));
    assert_eq!(
        pick(&[r15("failure")], &[e15("success")], &[]),
        Err("no-verified-release")
    );
    let untagged = run(
        18,
        "sha18",
        "success",
        "2026-12-22T10:00:00Z",
        "2026-12-22T10:30:00Z",
    );
    assert_eq!(
        pick(
            &[untagged],
            &[e2e(18, "success", "2026-12-22T10:31:00Z", "workflow_run")],
            &[]
        ),
        Err("no-verified-release")
    );
    // 取得の形が違う: HOLD as parse.
    let mut broken = r14.clone();
    broken["createdAt"] = json!(null);
    assert_eq!(
        pick(&[broken], std::slice::from_ref(&e14), &[]),
        Err("parse")
    );
    let mut broken = e14.clone();
    broken["displayTitle"] = json!(1);
    assert_eq!(
        pick(std::slice::from_ref(&r14), &[broken], &[]),
        Err("parse")
    );
    // The newest tag on a commit wins; only prod-<n>.<n>.<n> counts.
    let two = [
        ("prod-0.9.0".to_string(), "sha14".to_string()),
        ("prod-0.10.0".to_string(), "sha14".to_string()),
    ];
    assert_eq!(
        pick_live(
            "prod-",
            &two,
            std::slice::from_ref(&r14),
            std::slice::from_ref(&e14),
            &[]
        ),
        ok("prod-0.10.0")
    );
    assert!(
        !live_shape("prod-", "prod-0.15.0-rc1")
            && !live_shape("prod-", "prod-0.15")
            && live_shape("prod-", "prod-0.15.0")
    );
}

#[test]
fn app_rows_come_from_the_config_and_are_never_skipped_without_it() {
    let set = json!({"project": "server", "app_project": "server-app"});
    assert!(app_row(&set, "server-app"));
    assert!(!app_row(&set, "server") && !app_row(&set, "other") && !app_row(&set, "-"));
    let unset = json!({"organization": "org", "project": "server"});
    assert!(app_row(&unset, "server-app"));
    assert!(!app_row(&unset, "server") && !app_row(&unset, "-"));
    assert_eq!(
        ios_store(&unset).err().as_deref(),
        Some("config-app_project")
    );
    let no_bundle =
        json!({"organization": "org", "project": "server", "app_project": "server-app"});
    assert_eq!(
        ios_store(&no_bundle).err().as_deref(),
        Some("config-ios_bundle")
    );
}
