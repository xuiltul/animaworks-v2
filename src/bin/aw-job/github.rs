use super::remote::{block, call};
use super::*;
use chrono::Duration;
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
fn latest(cfg: &Value) -> Result<String> {
    let r = repo(cfg)?;
    let pattern = valid(field(cfg, "tag_prefix")?)?;
    let pages = gh(&[
        "api",
        "--paginate",
        "--slurp",
        &format!("repos/{r}/git/matching-refs/tags/{pattern}"),
    ])?;
    let mut tags = vec![];
    for page in pages.as_array().context("invalid tags")? {
        for row in page.as_array().context("invalid page")? {
            let tag = field(row, "ref")?
                .strip_prefix("refs/tags/")
                .context("missing tag")?;
            if tag.starts_with(pattern) {
                tags.push(valid(tag)?.to_owned())
            }
        }
    }
    let digits = Regex::new(r"\d+")?;
    tags.into_iter()
        .max_by_key(|tag| {
            digits
                .replace_all(tag, |c: &regex::Captures| format!("{:0>24}", &c[0]))
                .into_owned()
        })
        .context("no tags")
}
fn watch(
    cfg: &Value,
    dir: &Path,
    time: DateTime<FixedOffset>,
    seen: &mut BTreeSet<String>,
    lines: &mut Vec<String>,
) -> Result<Option<String>> {
    let tag = latest(cfg)?;
    let checkpoint = format!("{tag} {}", time.format("%F"));
    if fs::read_to_string(dir.join("promise-watch-last.txt")).is_ok_and(|s| s.trim() == checkpoint)
    {
        return Ok(None);
    }
    let watch = fs::read_to_string(dir.join("promise-watch.tsv"))?;
    let mut failed = false;
    for row in watch.lines().skip(1).filter(|l| !l.is_empty()) {
        let f = row.split('\t').collect::<Vec<_>>();
        ensure!(f.len() >= 11, "invalid watch");
        if f[10] != "watch" && Some(f[10]) != cfg["owner_status"].as_str() {
            continue;
        }
        let Ok(state) = lookup(cfg, &tag, &f) else {
            failed = true;
            continue;
        };
        if matches!(state, "READY" | "CLOSED" | "DROPPED" | "DEPLOYED")
            && (state == "READY" || seen.insert(format!("watch {state} {}", f[0])))
        {
            lines.push(format!(
                "watch {state}\t{}\t{}\t{}#{}\tpr={}\t{}\t{}\t{}",
                f[0], f[2], f[5], f[6], f[7], f[4], f[8], f[9]
            ))
        }
    }
    ensure!(!failed, "incomplete lookup");
    Ok(Some(checkpoint))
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
            format!("{value}\n").as_bytes(),
        )?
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
