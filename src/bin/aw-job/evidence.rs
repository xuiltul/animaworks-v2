// Read-only operational evidence for an existing scheduled run. Never launch the job.
use super::*;
use std::io::{BufRead, BufReader};

fn inspect(
    reader: impl BufRead,
    slot: DateTime<FixedOffset>,
    tool: &str,
) -> Result<(usize, usize)> {
    let mut count = 0;
    let mut good = 0;
    for row in reader.lines() {
        let row = row?;
        if !row.contains("cron_executed") {
            continue;
        }
        let v: Value = serde_json::from_str(&row)?;
        if v["type"] != "cron_executed" {
            continue;
        }
        let stamp = parse_time(field(&v, "ts")?)?;
        if !(0..600).contains(&(stamp - slot).num_seconds()) {
            continue;
        }
        let Some(args) = v["meta"]["command"].as_str().and_then(shlex::split) else {
            continue;
        };
        if !args
            .windows(2)
            .any(|a| a[0].ends_with("/libexec/aw-job") && a[1] == tool)
        {
            continue;
        }
        count += 1;
        if v["meta"]["exit_code"] == 0 {
            good += 1
        }
    }
    Ok((count, good))
}
pub fn run(args: &[String], c: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let slot = parse_time(field(c, "slot")?)?.with_timezone(&jst());
    ensure!(slot <= Utc::now(), "future slot");
    let tool = field(c, "tool")?;
    ensure!(TOOLS.iter().any(|(k, _)| k == &tool), "unknown tool");
    let profile = path(c, "profile")?.canonicalize()?;
    let file = profile
        .join("activity_log")
        .join(format!("{}.jsonl", slot.format("%F")));
    ensure!(
        file.canonicalize()? == file && file.is_file(),
        "invalid log"
    );
    let (count, good) = inspect(BufReader::new(fs::File::open(file)?), slot, tool)?;
    let observed = Utc::now().with_timezone(&jst());
    println!(
        "{}",
        json!({"tool":tool,"slot":slot.to_rfc3339(),"observed":observed.to_rfc3339(),"runs":count,"exit_zero":good,"review":"pending"})
    );
    ensure!(
        count == 1 && good == 1,
        "missing, failed or duplicate execution"
    );
    Ok(())
}
#[test]
fn distinguish_repeated_and_unrelated_executions() -> Result<()> {
    let t = parse_time("2026-02-01T09:00:00+09:00")?;
    let mut raw = String::new();
    for (dt, tool, code) in [
        (0, "a", 0),
        (60, "a", 1),
        (600, "a", 0),
        (1, "ab", 0),
        (-1, "a", 0),
    ] {
        let stamp = t + chrono::Duration::seconds(dt);
        raw += &format!(
            "{}\n",
            json!({"type":"cron_executed","ts":stamp.to_rfc3339(),"meta":{"command":format!("opsa run -- /opt/libexec/aw-job {tool} cfg"),"exit_code":code}})
        );
    }
    assert_eq!(inspect(raw.as_bytes(), t, "a")?, (2, 1));
    assert_eq!(inspect(raw.as_bytes(), t, "absent")?, (0, 0));
    Ok(())
}
