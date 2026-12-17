//! Read only the saved results, without calling an upstream service or rerunning a task.
use super::*;
use chrono::Duration;
type Slot = DateTime<FixedOffset>;
fn in_slot(ts: &str, slot: Slot) -> Result<()> {
    let t = parse_time(ts)?;
    ensure!(
        t >= slot && t < slot + Duration::minutes(10),
        "result outside expected window"
    );
    Ok(())
}
fn log_counts(cfg: &Value, slot: Slot) -> Result<Value> {
    use std::io::{BufRead, BufReader};
    let file = path(cfg, "directory")?.join(format!("prod-errors-{}.jsonl", slot.format("%F")));
    let mut proof = None;
    for line in BufReader::new(fs::File::open(file)?).lines() {
        let row: Value = serde_json::from_str(&line?)?;
        let time = parse_time(field(&row, "ts")?)?;
        if time.timestamp().div_euclid(60) != slot.timestamp().div_euclid(60) {
            continue;
        }
        ensure!(
            proof.is_none() && row["env"] == "prod" && row["window_min"] == 30,
            "duplicate or wrong window"
        );
        let errors = row["errors"].as_u64().context("error count")?;
        let exceptions = row["exceptions"].as_u64().context("exception count")?;
        proof = Some(json!({"errors":errors,"exceptions":exceptions}));
    }
    proof.context("missing count snapshot")
}
fn inventory(cfg: &Value, slot: Slot) -> Result<Value> {
    let dir = path(cfg, "output")?;
    let saved = audit::load(&dir.join(format!("{}.json", slot.date_naive())))?;
    ensure!(
        saved == audit::load(&dir.join("latest.json"))?,
        "different inventory snapshots"
    );
    in_slot(field(&saved, "generated_at")?, slot)?;
    let mut n = 0;
    for k in ["npm", "python"] {
        n += saved[k]["packages"]
            .as_object()
            .context("missing inventory")?
            .len();
    }
    ensure!(
        n > 0 && saved["pth_files"].is_array(),
        "incomplete inventory"
    );
    Ok(json!({"matching_snapshots":true,"package_keys":n}))
}
fn backend(cfg: &Value, slot: Slot) -> Result<Value> {
    let dir = path(cfg, "history")?.join(slot.format("%Y%m%d-%H%M").to_string());
    let data = audit::load(&dir.join("extra.json"))?;
    let report = fs::read_to_string(dir.join("summary.txt"))?;
    let start = slot - Duration::hours(3);
    let window = json!([
        start.format("%F %T").to_string(),
        slot.format("%F %T").to_string()
    ]);
    ensure!(
        data["window_jst"] == window
            && data["state"].is_object()
            && data["state"] == audit::load(&path(cfg, "state")?)?,
        "wrong window or state"
    );
    for key in ["bedrock", "fax_chatwork_routes", "fax_stages"] {
        let row = &data["results"][key];
        ensure!(
            row["status"] == "Complete" && row["rows"].is_array(),
            "incomplete query"
        );
    }
    let first = report.lines().next().context("empty summary")?;
    let prefix = field(cfg, "prefix")?;
    let window = format!(
        "window={}..{}",
        start.format("%FT%R%:z"),
        slot.format("%FT%R%:z")
    );
    let quiet = first == format!("{prefix}_QUIET {window}");
    ensure!(
        (quiet || first.starts_with(&format!("{prefix}_ATTENTION {window} reasons=")))
            && !first.contains("incomplete"),
        "incomplete summary"
    );
    Ok(json!({"matching_state":true,"aggregate_groups":3,"attention":!quiet}))
}
fn crawl(cfg: &Value, slot: Slot) -> Result<Value> {
    let prefix = github::valid(field(cfg, "prefix")?)?;
    let file =
        path(cfg, "directory")?.join(format!("{prefix}-crawl-{}.md", slot.format("%Y%m%d-%H%M")));
    let doc = fs::read_to_string(file)?;
    let (head, end) = doc
        .rsplit_once("\n## 結論\n")
        .context("missing conclusion")?;
    ensure!(
        head.contains(&format!("\n- 収集日時: {} JST\n", slot.format("%F %R")))
            && head.contains("\n## 競合候補\n")
            && (end.starts_with("検索結果 ")
                || end.starts_with("公式一覧の直接取得で一次発表候補 ")),
        "invalid or incomplete crawl"
    );
    Ok(json!({"report_bytes":doc.len(),"empty":head.contains("該当なし。監視継続。")}))
}
fn securityhub(cfg: &Value, slot: Slot) -> Result<Value> {
    let state = audit::load(&path(cfg, "state")?)?;
    let profiles = cfg["profiles"].as_array().context("profiles")?;
    ensure!(!profiles.is_empty(), "empty profiles");
    let mut n = 0;
    for p in profiles {
        let data = &state["profiles"][field(p, "name")?];
        in_slot(field(data, "last_run")?, slot)?;
        ensure!(
            data["standards"].as_array().is_some_and(|s| !s.is_empty())
                && data["rules"].is_object()
                && data["controls"].is_object(),
            "incomplete profile"
        );
        n += data["items"].as_object().context("missing items")?.len();
    }
    Ok(json!({"profiles":profiles.len(),"tracked":n}))
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let slot = parse_time(field(cfg, "slot")?)?.with_timezone(&jst());
    ensure!(slot <= Utc::now(), "future slot");
    let tool = field(cfg, "tool")?;
    let c = &cfg["settings"];
    let proof = match tool {
        "log-counts" => log_counts(c, slot)?,
        "inventory" => inventory(c, slot)?,
        "backend" => backend(c, slot)?,
        "crawl" => crawl(c, slot)?,
        "securityhub" => securityhub(c, slot)?,
        _ => anyhow::bail!("unsupported artifact"),
    };
    println!(
        "{}",
        json!({"slot":slot.to_rfc3339(),"tool":tool,"proof":proof,"review":"pending"})
    );
    Ok(())
}
#[test]
fn stale_snapshots_and_partial_profiles_fail() -> Result<()> {
    let slot = parse_time("2026-02-01T09:00:00+09:00")?;
    let d = tempfile::tempdir()?;
    let file = d.path().join("snapshot");
    let cfg = json!({"state":file,"profiles":[{"name":"one"},{"name":"two"}]});
    let profile =
        json!({"last_run":slot.to_rfc3339(),"standards":["x"],"items":{},"rules":{},"controls":{}});
    let mut state = json!({"profiles":{"one":profile,"two":profile}});
    fs::write(&file, state.to_string())?;
    assert_eq!(securityhub(&cfg, slot)?["profiles"], 2);
    state["profiles"]["one"]["last_run"] = json!((slot - Duration::seconds(1)).to_rfc3339());
    fs::write(&file, state.to_string())?;
    assert!(securityhub(&cfg, slot).is_err());
    assert!(in_slot(&(slot + Duration::minutes(10)).to_rfc3339(), slot).is_err());
    Ok(())
}
#[test]
fn audit_only_accepts_a_complete_report_for_this_window() -> Result<()> {
    let slot = parse_time("2026-02-01T00:00:00+09:00")?;
    let d = tempfile::tempdir()?;
    let state = d.path().join("state");
    let c = json!({"directory":d.path(),"prefix":"example","history":d.path(),"state":state,"output":d.path()});
    let log = d.path().join("prod-errors-2026-02-01.jsonl");
    let row =
        json!({"ts":slot.to_rfc3339(),"env":"prod","window_min":30,"errors":2,"exceptions":3});
    fs::write(&log, row.to_string())?;
    assert_eq!(log_counts(&c, slot)?["errors"], 2);
    fs::write(&log, format!("{row}\n{row}"))?;
    assert!(log_counts(&c, slot).is_err());
    let file = d.path().join("example-crawl-20260201-0000.md");
    let head =
        "# sample\n- 収集日時: 2026-02-01 00:00 JST\n## 競合候補\n該当なし。監視継続。\n## 結論\n";
    fs::write(&file, format!("{head}取得失敗 1 件"))?;
    assert!(crawl(&c, slot).is_err());
    fs::write(&file, format!("{head}検索結果 0 件。"))?;
    assert_eq!(crawl(&c, slot)?["empty"], true);
    let snapshot = json!({"generated_at":slot.to_rfc3339(),"npm":{"packages":{"x":1}},"python":{"packages":{}},"pth_files":[]});
    fs::write(d.path().join("2026-02-01.json"), snapshot.to_string())?;
    assert!(inventory(&c, slot).is_err());
    fs::write(d.path().join("latest.json"), snapshot.to_string())?;
    assert_eq!(inventory(&c, slot)?["package_keys"], 1);
    let dir = d.path().join("20260201-0000");
    fs::create_dir(&dir)?;
    fs::write(&state, "{}")?;
    let item = json!({"status":"Complete","rows":[]});
    let data = json!({"window_jst":["2026-01-31 21:00:00","2026-02-01 00:00:00"],"results":{"bedrock":item,"fax_chatwork_routes":item,"fax_stages":item},"state":{}});
    fs::write(dir.join("extra.json"), data.to_string())?;
    fs::write(
        dir.join("summary.txt"),
        "example_QUIET window=2026-01-31T21:00+09:00..2026-02-01T00:00+09:00\n",
    )?;
    assert_eq!(backend(&c, slot)?["attention"], false);
    fs::write(&state, "{\"different\":true}")?;
    assert!(backend(&c, slot).is_err());
    Ok(())
}
