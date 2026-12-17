use super::*;
use chrono::Duration;
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Seek, SeekFrom},
};

pub(super) fn load(p: &Path) -> Result<Value> {
    if !p.try_exists()? {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_reader(fs::File::open(p)?)?;
    ensure!(v.is_object(), "invalid audit state");
    Ok(v)
}
fn time(v: &Value) -> Option<DateTime<FixedOffset>> {
    v.as_str().and_then(|s| parse_time(s).ok())
}
fn iso(t: DateTime<FixedOffset>) -> String {
    t.with_timezone(&Utc).format("%FT%TZ").to_string()
}
fn read(p: &Path, offset: u64) -> Result<(Vec<Value>, u64)> {
    if !p.try_exists()? {
        return Ok((vec![], 0));
    }
    let mut f = BufReader::new(fs::File::open(p)?);
    let mut pos = if offset > f.get_ref().metadata()?.len() {
        0
    } else {
        offset
    };
    f.seek(SeekFrom::Start(pos))?;
    let mut rows = Vec::new();
    let mut buf = vec![];
    loop {
        buf.clear();
        let count = f.read_until(b'\n', &mut buf)?;
        if buf.last() != Some(&b'\n') {
            break;
        }
        pos += count as u64;
        if let Ok(event) = serde_json::from_slice::<Value>(&buf)
            && event.is_object()
        {
            rows.push(event)
        }
    }
    Ok((rows, pos))
}
fn report(cfg: &Value, daily: bool) -> Result<String> {
    let at = now(cfg)?;
    let title = field(cfg, "title")?;
    let cursor = path(cfg, "cursor")?;
    let _lock = if daily {
        None
    } else {
        let f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(cursor.with_extension("lock"))?;
        f.lock()?;
        Some(f)
    };
    let state = if daily { json!({}) } else { load(&cursor)? };
    let mut notified = time(&state["stale_notified_at"]);
    let mut lines = vec![];
    if cfg.get("state").is_some() {
        let last = time(&load(&path(cfg, "state")?)?["last_success"]);
        let minutes = cfg["stale_minutes"].as_i64().unwrap_or(45);
        ensure!((1..=525600).contains(&minutes), "invalid threshold");
        if last.is_some_and(|t| at - t <= Duration::minutes(minutes)) {
            notified = None
        } else if daily || notified.is_none_or(|t| at - t >= Duration::hours(6)) {
            let reason = last
                .map(|t| {
                    format!(
                        "収集が {} 分止まっています（最終成功 {}）",
                        (at - t).num_minutes(),
                        iso(t)
                    )
                })
                .unwrap_or_else(|| {
                    "収集の成功記録がありません（collector が動いていない可能性）".into()
                });
            lines.push(format!("SEC_WATCH_ERROR {title}: {reason}"));
            notified = Some(at);
        }
    }
    let position = state
        .get("offset")
        .map(|v| v.as_u64().context("invalid cursor"))
        .transpose()?
        .unwrap_or(0);
    let (mut rows, next) = read(&path(cfg, "events")?, position)?;
    if daily {
        rows.retain(|v| time(&v["ts"]).is_none_or(|t| t >= at - Duration::hours(24)));
        let mut counts = BTreeMap::new();
        for v in &rows {
            *counts
                .entry((
                    field(v, "kind")?,
                    field(v, "severity")?,
                    v["explained"] == true,
                ))
                .or_insert(0usize) += 1;
        }
        lines.push(format!(
            "SEC_WATCH_DAILY {title} 直近24時間 {}件",
            rows.len()
        ));
        if counts.is_empty() {
            lines.push("- 記録なし".into())
        }
        for ((kind, level, explained), n) in counts {
            lines.push(format!(
                "- {kind} [{level}・{}] {n}件",
                if explained {
                    "説明つき"
                } else {
                    "説明なし"
                }
            ))
        }
    } else {
        rows.retain(|v| {
            v["explained"] != true && matches!(v["severity"].as_str(), Some("high" | "medium"))
        });
        rows.sort_by(|a, b| {
            (a["severity"].as_str(), a["ts"].as_str())
                .cmp(&(b["severity"].as_str(), b["ts"].as_str()))
        });
        if !rows.is_empty() {
            lines.push(format!(
                "SEC_WATCH_ALERT {title} {}件（説明のつかない出来事）",
                rows.len()
            ));
            for row in rows.iter().take(30) {
                let s = |k: &str| row[k].as_str().unwrap_or("None");
                lines.push(format!(
                    "- [{}] {} {} {}: {} (id={})",
                    s("severity"),
                    s("ts"),
                    s("source"),
                    s("kind"),
                    s("summary"),
                    s("id")
                ));
                if let Some(reason) = row["reason"].as_str().filter(|v| !v.is_empty()) {
                    lines.push(format!("    理由: {reason}"))
                }
            }
            if rows.len() > 30 {
                lines.push(format!("- ほか {} 件", rows.len() - 30))
            }
        }
        let mut saved = json!({"offset":next,"updated":iso(at)});
        if let Some(t) = notified {
            saved["stale_notified_at"] = json!(iso(t))
        }
        atomic(&cursor, &serde_json::to_vec_pretty(&saved)?)?;
    }
    Ok(lines.join("\n"))
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(
        args.is_empty() || args == ["--daily"],
        "unknown watch argument"
    );
    let text = report(cfg, !args.is_empty())?;
    if !text.is_empty() {
        println!("{text}")
    }
    Ok(())
}
#[test]
fn partial_rotate_and_stale() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let p = dir.path();
    let file = p.join("events");
    let cursor = p.join("position");
    let mut cfg = json!({"state":p.join("state"),"cursor":cursor,"events":file,"title":"demo","as_of":"2026-01-01T12:00:00Z"});
    let line = r#"{"severity":"high","kind":"example","summary":"test"}"#;
    fs::write(&file, format!("{line}\n{line}"))?;
    let out = report(&cfg, false)?;
    assert!(out.contains("ERROR") && out.contains("1件"));
    assert_eq!(report(&cfg, false)?, "");
    fs::OpenOptions::new()
        .append(true)
        .open(&file)?
        .write_all(b"\n")?;
    assert!(report(&cfg, false)?.contains("1件"));
    let before = fs::read(&cursor)?;
    assert!(report(&cfg, true)?.contains("2件"));
    assert_eq!(fs::read(&cursor)?, before);
    fs::write(file, format!("{line}\n"))?;
    cfg["as_of"] = json!("2026-01-01T18:00:00Z");
    let out = report(&cfg, false)?;
    assert!(out.contains("ERROR") && out.contains("1件"));
    Ok(())
}
