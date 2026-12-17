use super::*;
use chrono::Duration;
use std::io::{BufRead, BufReader};

fn stamp(line: &str) -> Option<DateTime<FixedOffset>> {
    let data: Value = serde_json::from_str(line).ok()?;
    parse_time(data["ts"].as_str()?).ok()
}
fn check(dir: &Path, now: DateTime<FixedOffset>) -> Result<String> {
    let mut guard = None;
    for day in [now, now - Duration::days(1)] {
        let f = dir.join(format!("guard-{}.jsonl", day.format("%F")));
        if !f.try_exists()? {
            continue;
        }
        for line in BufReader::new(fs::File::open(f)?).lines() {
            if let Some(t) = stamp(&line?) {
                guard = Some(t)
            }
        }
        if guard.is_some() {
            break;
        }
    }
    let summary = fs::read_to_string(dir.join("last-summary.json"))
        .ok()
        .and_then(|s| stamp(&s));
    let mut stale = vec![];
    for (name, t, minutes, label) in [
        ("guard", guard, 15, "15m"),
        ("summary", summary, 270, "4h30m"),
    ] {
        if t.is_none_or(|v| now - v > Duration::minutes(minutes)) {
            let last = t
                .map(|v| v.format("%FT%H:%M%:z").to_string())
                .unwrap_or_else(|| "none".into());
            stale.push(format!("{name} last={last} threshold={label}"));
        }
    }
    Ok(if stale.is_empty() {
        "MONITOR_LIVE_OK".into()
    } else {
        format!("MONITOR_STALE {}", stale.join(" | "))
    })
}
pub fn freshness(_: &[String], cfg: &Value) -> Result<()> {
    println!("{}", check(&path(cfg, "directory")?, now(cfg)?)?);
    Ok(())
}
fn due(text: &str, section: &str, table: &str, time: DateTime<FixedOffset>) -> Result<Vec<String>> {
    let body = text
        .split_once(section)
        .context("LEDGER_ERROR missing section")?
        .1;
    let rows = body
        .split_once("\n## ")
        .map_or(body, |x| x.0)
        .split_once(table)
        .context("LEDGER_ERROR missing table")?
        .1;
    let date =
        regex::Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(?::\d{2})?(?:[+-]\d{2}:\d{2}|Z)?")?;
    let mut out = vec![];
    let mut started = false;
    for s in rows.lines().map(str::trim) {
        if s.starts_with('#') || started && !s.starts_with('|') {
            break;
        }
        if !s.starts_with('|') {
            continue;
        }
        let fields = s
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect::<Vec<_>>();
        if fields.len() < 3 || fields[0] == "キー" || fields[0].chars().all(|c| "-: ".contains(c))
        {
            continue;
        }
        started = true;
        let Some(m) = date.find(fields[1]) else {
            continue;
        };
        if parse_time(m.as_str())? > time {
            continue;
        }
        let status = fields[2].to_lowercase();
        if status.starts_with("held") {
            out.push(format!("LEDGER_DUE {}", fields[0]))
        }
        if status.starts_with("reserved") {
            out.push(format!("LEDGER_RESERVED {}", fields[0]))
        }
    }
    if out.is_empty() {
        out.push("LEDGER_OK".into())
    }
    Ok(out)
}
pub fn ledger(_: &[String], cfg: &Value) -> Result<()> {
    let text = fs::read_to_string(path(cfg, "ledger")?)?;
    println!(
        "{}",
        due(
            &text,
            field(cfg, "section")?,
            field(cfg, "table")?,
            now(cfg)?
        )?
        .join("\n")
    );
    Ok(())
}
pub fn scratch(args: &[String], cfg: &Value) -> Result<()> {
    let dry = args == ["--dry-run"];
    ensure!(dry || args.is_empty(), "unknown scratch argument");
    let base = path(cfg, "profile")?.canonicalize()?;
    let scratch = base.join("scratch");
    let state = base.join("state");
    ensure!(
        scratch.canonicalize()? == scratch && state.canonicalize()? == state,
        "invalid root"
    );
    let list = fs::read_to_string(state.join("scratch-keep.txt"))?;
    let mut touched = 0;
    let mut kept = 0;
    let mut missing = 0;
    let time = std::time::SystemTime::now();
    for line in list.lines() {
        let name = line
            .split('#')
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<String>();
        if name.is_empty() {
            continue;
        }
        ensure!(
            name != "." && name != ".." && !name.contains('/'),
            "invalid scratch directory"
        );
        let dir = scratch.join(&name);
        if dir.is_symlink() || !dir.is_dir() {
            missing += 1;
            continue;
        }
        let handle = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(dir)?;
        let previous = handle.metadata()?.modified()?;
        if time.duration_since(previous).unwrap_or_default().as_secs() < 43200 {
            kept += 1;
            continue;
        }
        let before = DateTime::<Utc>::from(previous)
            .with_timezone(&jst())
            .format("%m/%d %H:%M")
            .to_string();
        if dry {
            println!("would touch scratch/{name} (前 {before})")
        } else {
            let mut log = fs::OpenOptions::new()
                .append(true)
                .create(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(state.join("scratch-touch-log.md"))?;
            handle.set_modified(time)?;
            writeln!(
                log,
                "- {} touch scratch/{name} (前 {before}・cron)",
                Utc::now().with_timezone(&jst()).format("%F %H:%M")
            )?;
        }
        touched += 1;
    }
    ensure!(missing == 0, "scratch-keep: missing directories={missing}");
    println!("SCRATCH_KEEP_OK touched={touched} kept={kept}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_and_midnight() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path();
        let t = parse_time("2026-01-02T00:10+09:00")?;
        assert!(check(p, t)?.starts_with("MONITOR_STALE"));
        fs::write(
            p.join("guard-2026-01-01.jsonl"),
            "{\"ts\":\"2026-01-01T23:55:00+09:00\"}\nbad",
        )?;
        fs::write(
            p.join("last-summary.json"),
            r#"{"ts":"2026-01-01T19:40:00+09:00"}"#,
        )?;
        assert_eq!(check(p, t)?, "MONITOR_LIVE_OK");
        assert!(check(p, t + Duration::seconds(1))?.contains("threshold=4h30m"));
        Ok(())
    }
    #[test]
    fn ledger_boundaries() -> Result<()> {
        let text = "## due\n### table\n|A|2026-01-01T09:00|held|\n|B|2026-01-01T00:00:00Z|reserved|\n|C|2026-01-01T09:01|held|";
        let t = parse_time("2026-01-01T09:00")?;
        assert_eq!(
            due(text, "## due", "### table", t)?,
            ["LEDGER_DUE A", "LEDGER_RESERVED B"]
        );
        assert!(due(text, "## other", "### table", t).is_err());
        Ok(())
    }
    #[test]
    fn scratch_scope() -> Result<()> {
        let d = tempfile::tempdir()?;
        let p = d.path();
        fs::create_dir_all(p.join("scratch/a"))?;
        fs::create_dir(p.join("state"))?;
        let list = p.join("state/scratch-keep.txt");
        fs::write(&list, "a # ok")?;
        let cfg = json!({"profile":p});
        scratch(&[], &cfg)?;
        fs::write(list, "../state")?;
        assert!(scratch(&[], &cfg).is_err());
        Ok(())
    }
}
