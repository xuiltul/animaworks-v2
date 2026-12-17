use super::*;
use chrono::{Duration, NaiveDate, Timelike};
use std::io::{BufRead, BufReader};

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    (v[(v.len() - 1) / 2] + v[v.len() / 2]) / 2.
}
fn compare(current: i64, samples: Vec<f64>) -> Value {
    let count = samples.len();
    if count < 14 {
        return json!({"current":current,"sample_count":count,"alert":false,"status":"insufficient_data"});
    }
    let m = median(samples.clone());
    let mad = median(samples.into_iter().map(|x| (x - m).abs()).collect());
    let limit = (m + 3f64.max(6. * mad)).max(if m > 0. { 3. * m } else { 5. });
    let alert = current as f64 >= limit;
    json!({"current":current,"sample_count":count,"alert":alert,"status":if alert{"alert"}else{"normal"},"median":m,"mad":mad,"threshold":limit})
}
fn records(
    dirs: &[PathBuf],
    env: &str,
    date: NaiveDate,
    strict: bool,
    mut visit: impl FnMut(Value, &Path),
) -> Result<()> {
    for dir in dirs {
        let p = dir.join(format!("{env}-errors-{date}.jsonl"));
        if !p.try_exists()? {
            continue;
        }
        for line in BufReader::new(fs::File::open(&p)?).lines() {
            let line = line?;
            if !line.trim_start().starts_with('{') {
                continue;
            }
            match serde_json::from_str(&line) {
                Ok(v) => visit(v, &p),
                Err(e) if strict => return Err(e.into()),
                _ => {}
            }
        }
    }
    Ok(())
}
fn count(v: &Value) -> Result<i64> {
    if v.is_null() || v == "" {
        return Ok(0);
    }
    v.as_i64()
        .or_else(|| v.as_str()?.parse().ok())
        .context("invalid count")
}
fn summary(cfg: &Value) -> Result<Value> {
    let dirs = [path(cfg, "legacy")?, path(cfg, "directory")?];
    let mut out = json!({"ts":"","baseline_alert":false});
    for env in ["prod", "stg"] {
        let mut row = Value::Null;
        records(&dirs, env, now(cfg)?.date_naive(), true, |v, p| {
            if v["ts"].as_str() >= row["ts"].as_str() {
                row = v;
                out["sources"][env] = json!(p)
            }
        })?;
        let stamp = field(&row, "ts")?;
        if stamp > field_or_empty(&out) {
            out["ts"] = json!(stamp)
        }
        let metrics = ["errors", "exceptions"];
        let mut samples = [vec![], vec![]];
        if let Ok(time) = parse_time(stamp) {
            let time = time.with_timezone(&jst());
            for days in 1..=28 {
                let mut last = [None, None];
                records(
                    &dirs,
                    env,
                    time.date_naive() - Duration::days(days),
                    false,
                    |v, _| {
                        let Ok(t) = parse_time(field_or_empty(&v)) else {
                            return;
                        };
                        let t = t.with_timezone(&jst());
                        if (t.hour(), t.minute()) != (time.hour(), time.minute()) {
                            return;
                        }
                        for (i, m) in metrics.iter().enumerate() {
                            if let Ok(n) = count(&v[m])
                                && last[i].is_none_or(|(prev, _)| t >= prev)
                            {
                                last[i] = Some((t, n))
                            }
                        }
                    },
                )?;
                for (i, item) in last.into_iter().enumerate() {
                    if let Some((_, n)) = item {
                        samples[i].push(n as f64)
                    }
                }
            }
        }
        for (m, s) in metrics.into_iter().zip(samples) {
            let k = format!("{env}_{m}");
            let n = count(&row[m])?;
            let r = compare(n, s);
            if r["alert"] == true {
                out["baseline_alert"] = json!(true)
            }
            out[&k] = json!(n);
            out["baseline"][k] = r;
        }
    }
    Ok(out)
}
fn field_or_empty(v: &Value) -> &str {
    v["ts"].as_str().unwrap_or_default()
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(
        args.is_empty() || args == ["--dry-run"],
        "unexpected arguments"
    );
    let text = format!("{}\n", summary(cfg)?);
    if args.is_empty() {
        atomic(
            &path(cfg, "directory")?.join("last-summary.json"),
            text.as_bytes(),
        )?
    }
    print!("{text}");
    Ok(())
}
#[test]
fn threshold_and_tie() -> Result<()> {
    assert_eq!(compare(20, vec![1.; 13])["alert"], false);
    assert_eq!(compare(6, vec![2.; 14])["alert"], true);
    let tmp = tempfile::tempdir()?;
    let p = tmp.path();
    fs::create_dir(p.join("old"))?;
    for env in ["prod", "stg"] {
        for (dir, n) in [(p.join("old"), 1), (p.to_owned(), 3)] {
            fs::write(
                dir.join(format!("{env}-errors-2026-03-01.jsonl")),
                json!({"ts":"2026-03-01T10:00:00","errors":n}).to_string(),
            )?;
        }
    }
    let r = summary(&json!({"directory":p,"legacy":p.join("old"),"as_of":"2026-03-01T11:00:00"}))?;
    assert_eq!(r["prod_errors"], 3);
    Ok(())
}
