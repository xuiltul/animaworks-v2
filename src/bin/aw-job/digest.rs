use super::*;
use chrono::{Datelike, Duration, NaiveDate, Weekday};
use std::collections::{BTreeMap, BTreeSet};

fn week(d: NaiveDate) -> String {
    d.format("%G-W%V").to_string()
}
fn digest(dir: &Path, packets: &Path, mon: NaiveDate) -> Result<Value> {
    ensure!(mon.weekday() == Weekday::Mon, "expected Monday");
    let end = mon + Duration::weeks(1);
    let mut missing = BTreeSet::new();
    for i in (0..168).step_by(3) {
        missing.insert(
            (mon.and_hms_opt(0, 0, 0).unwrap() + Duration::hours(i))
                .format("%Y%m%d-%H%M")
                .to_string(),
        );
    }
    let mut seen = BTreeSet::new();
    let mut previous = BTreeSet::new();
    let mut added = BTreeMap::new();
    let mut counts = BTreeMap::new();
    let pattern = regex::Regex::new(r"-crawl-(\d{8}-\d{4})\.md$")?;
    let mut files = vec![];
    for f in fs::read_dir(dir)? {
        let f = f?;
        let name = f.file_name().to_string_lossy().into_owned();
        if let Some(m) = pattern.captures(&name)
            && f.file_type()?.is_file()
        {
            files.push((m[1].to_owned(), name))
        }
    }
    files.sort();
    let link = regex::Regex::new(r"(?m)^- URL:[ \t]*(\S+)[ \t]*$(?:\n- 概要: *(.*))?")?;
    for (stamp, name) in files {
        let date = NaiveDate::parse_from_str(&stamp[..8], "%Y%m%d")?;
        if date >= end {
            break;
        }
        missing.remove(&stamp);
        let text = fs::read_to_string(dir.join(&name))?.replace("\r\n", "\n");
        for m in link.captures_iter(&text) {
            let url = m[1].to_owned();
            if seen.insert(url.clone()) && date >= mon - Duration::weeks(2) {
                *counts
                    .entry(format!("{} {}", week(date), &stamp[9..]))
                    .or_insert(0u64) += 1;
            }
            if date >= mon - Duration::weeks(1) && date < mon {
                previous.insert(url);
            } else if date >= mon && !previous.contains(&url) {
                added.entry(url).or_insert_with(||json!({"source":name,"summary":m.get(2).map_or("",|v|v.as_str()).chars().take(300).collect::<String>()}));
            }
        }
    }
    let pattern = regex::Regex::new(r"-competitor-transfer-packet-(\d{8})\.md$")?;
    let mut items = vec![];
    for f in fs::read_dir(packets)? {
        let f = f?;
        let name = f.file_name().to_string_lossy().into_owned();
        if let Some(m) = pattern.captures(&name)
            && f.file_type()?.is_file()
            && (mon..end).contains(&NaiveDate::parse_from_str(&m[1], "%Y%m%d")?)
        {
            items.push(name)
        }
    }
    items.sort();
    Ok(
        json!({"week":week(mon),"missing":missing,"first_seen":counts,"added_vs_previous":added,"packets":items}),
    )
}
pub fn weekly(args: &[String], cfg: &Value) -> Result<()> {
    let today = now(cfg)?.date_naive();
    let monday = if let Some(arg) = args.first() {
        if arg.contains('W') {
            NaiveDate::parse_from_str(&format!("{arg}-1"), "%G-W%V-%u")?
        } else {
            NaiveDate::parse_from_str(arg, "%F")?
        }
    } else {
        today - Duration::days(7 + i64::from(today.weekday().num_days_from_monday()))
    };
    let report = digest(&path(cfg, "research")?, &path(cfg, "state")?, monday)?;
    let result = format!("{}\n", serde_json::to_string_pretty(&report)?);
    if let Some(label) = cfg.get("output_label") {
        let label = label.as_str().context("output label")?;
        atomic(&path(cfg, "output")?, result.as_bytes())?;
        println!("{label}");
    } else {
        print!("{result}")
    }
    Ok(())
}

#[test]
fn previous_week_and_duplicates() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let d = temp.path();
    fs::write(d.join("a-crawl-20251228-1200.md"), "- URL: old")?;
    fs::write(
        d.join("a-crawl-20251229-0000.md"),
        "- URL: old\n- URL: new\n- 概要: A\n- URL: new\n- 概要: B",
    )?;
    fs::write(d.join("a-competitor-transfer-packet-20260101.md"), "")?;
    let v = digest(d, d, NaiveDate::from_ymd_opt(2025, 12, 29).unwrap())?;
    assert_eq!(v["week"], "2026-W01");
    assert_eq!(v["first_seen"]["2026-W01 0000"], 1);
    assert_eq!(v["missing"].as_array().unwrap().len(), 55);
    assert_eq!(
        v["added_vs_previous"],
        json!({"new":{"source":"a-crawl-20251229-0000.md","summary":"A"}})
    );
    assert_eq!(v["packets"].as_array().unwrap().len(), 1);
    Ok(())
}
