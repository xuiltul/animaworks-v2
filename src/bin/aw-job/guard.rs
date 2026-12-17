use super::*;
use chrono::{Duration, Timelike};
use cloud::aws;
use futures_util::{StreamExt, TryStreamExt, stream};
type Time = DateTime<FixedOffset>;

async fn logs(cfg: &Value, group: &str, start: i64, pattern: &str, query: &str) -> Result<Value> {
    aws(
        cfg,
        &[
            "logs",
            "filter-log-events",
            "--log-group-name",
            group,
            "--start-time",
            &start.to_string(),
            "--filter-pattern",
            pattern,
            "--query",
            query,
        ],
    )
    .await
}
async fn count(cfg: &Value, group: &str, start: i64, pattern: &str) -> Result<u64> {
    logs(cfg, group, start, pattern, "length(events)")
        .await?
        .as_u64()
        .context("event count")
}
fn append(p: &Path, v: &Value) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(p)?;
    f.lock()?;
    writeln!(f, "{v}")?;
    f.sync_data()?;
    Ok(())
}
pub fn counts(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let dir = path(cfg, "directory")?;
    let t = now(cfg)?;
    let start = (t - Duration::minutes(30)).timestamp_millis();
    let groups = cfg["groups"].as_array().context("groups")?;
    ensure!(!groups.is_empty(), "empty groups");
    let totals = remote::block(async {
        stream::iter(groups.iter().map(|v| async move {
            let group = v.as_str().context("group")?;
            tokio::try_join!(
                count(cfg, group, start, "\"production.ERROR\""),
                count(cfg, group, start, "Exception")
            )
        }))
        .buffered(4)
        .try_collect::<Vec<_>>()
        .await
    })?;
    let (mut errors, mut exceptions) = (0, 0);
    for (a, b) in totals {
        errors += a;
        exceptions += b
    }
    fs::create_dir_all(&dir)?;
    append(
        &dir.join(format!("prod-errors-{}.jsonl", t.format("%F"))),
        &json!({"env":"prod","ts":t.format("%FT%T%:z").to_string(),"period_h":4,"window_min":30,"errors":errors,"exceptions":exceptions}),
    )?;
    if errors > 0 {
        println!("PROD_ALERT: errors={errors} exceptions={exceptions}")
    } else {
        println!("OK")
    }
    Ok(())
}
async fn queues(cfg: &Value) -> Result<Value> {
    let data = aws(
        cfg,
        &[
            "sqs",
            "list-queues",
            "--queue-name-prefix",
            field(cfg, "queue_prefix")?,
        ],
    )
    .await?;
    let mut tasks = stream::iter(data["QueueUrls"].as_array().into_iter().flatten().map(
        |v| async move {
            let url = v.as_str().context("queue")?;
            let name = url.rsplit('/').next().context("name")?;
            let a = aws(
                cfg,
                &[
                    "sqs",
                    "get-queue-attributes",
                    "--queue-url",
                    url,
                    "--attribute-names",
                    "ApproximateNumberOfMessages",
                ],
            )
            .await?;
            Ok::<_, anyhow::Error>((
                name,
                field(&a["Attributes"], "ApproximateNumberOfMessages")?.parse::<i64>()?,
            ))
        },
    ))
    .buffer_unordered(8);
    let mut out = json!({});
    while let Some((k, n)) = tasks.try_next().await? {
        out[k] = json!(n)
    }
    Ok(out)
}
async fn rds(cfg: &Value, t: Time) -> Result<Value> {
    let instance = field(cfg, "instance")?;
    let queries=["DBLoad","DatabaseConnections","CPUUtilization"].map(|m|json!({"Id":m.to_lowercase(),"MetricStat":{"Metric":{"Namespace":"AWS/RDS","MetricName":m,"Dimensions":[{"Name":"DBInstanceIdentifier","Value":instance}]},"Period":300,"Stat":"Average"}}));
    let stamp = |t: Time| t.with_timezone(&Utc).format("%FT%TZ").to_string();
    let data = aws(
        cfg,
        &[
            "cloudwatch",
            "get-metric-data",
            "--start-time",
            &stamp(t - Duration::minutes(10)),
            "--end-time",
            &stamp(t),
            "--metric-data-queries",
            &serde_json::to_string(&queries)?,
        ],
    )
    .await?;
    let mut out = json!({});
    for series in data["MetricDataResults"].as_array().context("metrics")? {
        let max = series["Values"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_f64)
            .reduce(f64::max);
        out[field(series, "Id")?] = json!(max.map(|v| (v * 100.).round() / 100.))
    }
    Ok(out)
}
async fn signatures(cfg: &Value, group: &str, t: Time) -> Result<Value> {
    let pairs = [
        ("gone_away", "gone away"),
        ("lock_wait_timeout", "lock wait timeout"),
        ("deadlock", "deadlock found"),
        ("max_allowed_packet", "max_allowed_packet"),
        ("max_execution_time", "maximum execution time"),
    ];
    let pattern = pairs.map(|(_, p)| format!("?\"{p}\"")).join(" ");
    let data = logs(
        cfg,
        group,
        (t - Duration::minutes(10)).timestamp_millis(),
        &pattern,
        "events[].message",
    )
    .await?;
    let mut result = json!({});
    for v in data.as_array().context("messages")? {
        let s = v.as_str().context("message")?.to_lowercase();
        for (name, p) in pairs {
            if s.contains(p) {
                result[name] = json!(result[name].as_u64().unwrap_or_default() + 1)
            }
        }
    }
    Ok(result)
}
async fn sample(cfg: &Value, t: Time) -> Result<Value> {
    let group = field(cfg, "log_group")?;
    let start = (t - Duration::minutes(30)).timestamp_millis();
    let (a, b, q, s, r) = tokio::join!(
        count(cfg, group, start, field(cfg, "starts")?),
        count(cfg, group, start, field(cfg, "completions")?),
        queues(cfg),
        signatures(cfg, group, t),
        rds(cfg, t)
    );
    Ok(
        json!({"chart_starts_30m":a.ok(),"chart_completions_30m":b.ok(),"queue_depths":q.ok(),"signatures_10m":s.ok(),"rds":r.ok()}),
    )
}
fn warn(alerts: &mut Vec<Value>, critical: bool, code: &str, detail: String) {
    alerts.push(json!({"level":if critical{"CRITICAL"}else{"WARN"},"code":code,"message":detail}))
}
fn night(st: &mut Value, t: Time, q: Option<i64>, name: &str, alerts: &mut Vec<Value>) -> Value {
    let day = t.format("%F").to_string();
    let ts = t.format("%FT%T%:z").to_string();
    if st["night"] != day {
        *st = json!({"night":day,"win_n":0})
    }
    let mut info = json!({"q":q,"sample":"missing"});
    if let Some(n) = q {
        let gap = st["last_ts"]
            .as_str()
            .and_then(|s| parse_time(s).ok())
            .map(|last| (t - last).num_seconds());
        if gap.is_some_and(|s| s < 240) {
            info["sample"] = json!("too_close")
        } else {
            let adjacent = gap.is_some_and(|s| s <= 360);
            if adjacent && st["last_q"].as_i64().is_some_and(|last| n < last) {
                if st["anchor_ts"].is_null() {
                    st["anchor_ts"] = json!(ts)
                }
                st["win_start_ts"] = json!(ts);
                st["win_n"] = json!(1)
            } else if adjacent {
                if let Some(k) = st["win_n"].as_u64().filter(|k| *k > 0) {
                    st["win_n"] = json!(k + 1)
                }
            } else if !st["anchor_ts"].is_null() {
                st["win_start_ts"] = json!(ts);
                st["win_n"] = json!(1)
            } else {
                st["win_start_ts"] = Value::Null;
                st["win_n"] = json!(0)
            }
            st["last_q"] = json!(n);
            st["last_ts"] = json!(ts);
            info["sample"] = json!(if adjacent {
                "ok"
            } else if gap.is_some() {
                "gap"
            } else {
                "first"
            });
            if st["residual_ts"].is_null() && t.hour() * 60 + t.minute() >= 210 {
                st["residual_ts"] = json!(ts);
                st["residual_q"] = json!(n);
                info["residual_0330"] = json!(n)
            }
        }
        let cur = st["last_q"].as_i64().unwrap_or_default();
        if !st["anchor_ts"].is_null() && st["win_n"].as_i64().unwrap_or_default() >= 4 && cur > 0 {
            info["stall"] = json!(true);
            warn(
                alerts,
                true,
                &format!("prewarm_night_stall:{name}"),
                format!("夜間の滞留 {cur} 件"),
            )
        }
        if st["residual_q"].as_i64().is_some_and(|n| n > 300) && cur > 300 {
            warn(
                alerts,
                true,
                &format!("prewarm_residual_0330:{name}"),
                format!("夜間の残量 {cur} 件"),
            )
        }
    }
    info["anchor_ts"] = st["anchor_ts"].clone();
    info["window_start_ts"] = st["win_start_ts"].clone();
    info["window_n"] = st["win_n"].clone();
    info
}
fn assess(cfg: &Value, t: Time, state: &mut Value, r: &mut Value) -> Result<(Value, String)> {
    let ts = t.format("%FT%T%:z").to_string();
    r["ts"] = json!(ts);
    r["env"] = json!("prod");
    let mut alerts = vec![];
    for (key, kind) in [
        ("queue_depths", "sqs"),
        ("signatures_10m", "signatures"),
        ("rds", "rds"),
    ] {
        if !r[key].is_object() {
            warn(
                &mut alerts,
                false,
                &format!("collect_fail_{kind}"),
                "収集失敗".into(),
            )
        }
    }
    match (
        r["chart_starts_30m"].as_u64(),
        r["chart_completions_30m"].as_u64(),
    ) {
        (Some(a), Some(b)) => {
            if a >= 3 && b == 0 {
                warn(
                    &mut alerts,
                    true,
                    "chart_stall",
                    format!("カルテ滞留の疑い: 直近30分で生成開始{a}件に対し完了0件"),
                )
            } else if a >= 8 && b.saturating_mul(4) < a {
                warn(
                    &mut alerts,
                    true,
                    "chart_throughput_collapse",
                    format!("カルテ完了率崩壊: 開始{a}件に対し完了{b}件（25%未満）"),
                )
            } else if a >= 5 && b.saturating_mul(2) < a {
                warn(
                    &mut alerts,
                    false,
                    "chart_throughput_degraded",
                    format!("カルテ完了率低下: 開始{a}件に対し完了{b}件（50%未満）"),
                )
            }
        }
        _ => warn(
            &mut alerts,
            false,
            "collect_fail_throughput",
            "収集失敗".into(),
        ),
    }
    let prewarm = field(cfg, "prewarm")?;
    let quiet = field(cfg, "quiet")?;
    let early = t.hour() * 60 + t.minute() < 270;
    let mut silent = vec![];
    if early {
        let q = r["queue_depths"][prewarm].as_i64();
        r["prewarm_night"] = night(&mut state["prewarm_night"], t, q, prewarm, &mut alerts)
    }
    if let Some(depths) = r["queue_depths"].as_object_mut() {
        let mut dlq = json!({});
        for (name, x) in depths.iter() {
            let n = x.as_i64().context("depth")?;
            if name.ends_with("-dlq") {
                let delta = n - state["dlq_depths"][name].as_i64().unwrap_or(n);
                dlq[name] = json!(n);
                if delta >= 5 {
                    let code = if delta >= 20 {
                        "dlq_surge"
                    } else {
                        "dlq_increase"
                    };
                    warn(
                        &mut alerts,
                        delta >= 20,
                        &format!("{code}:{name}"),
                        format!(
                            "DLQ{}: {name} が5分で+{delta}件（現在{n}件）",
                            if delta >= 20 { "急増" } else { "増加" }
                        ),
                    )
                }
            } else {
                let counts = &mut state["queue_backlog_counts"];
                let muted = early && name == prewarm;
                let streak = if n >= 500 && !muted {
                    let k = counts[name].as_u64().unwrap_or_default() + 1;
                    counts[name] = json!(k);
                    k
                } else {
                    if let Some(m) = counts.as_object_mut() {
                        m.remove(name);
                    }
                    0
                };
                if n >= 100 {
                    let code = format!("queue_backlog:{name}");
                    let msg = if muted {
                        format!("夜の prewarm（記録だけ）: {name} に{n}件")
                    } else if streak == 0 {
                        format!("キュー滞留気味: {name} に{n}件")
                    } else {
                        format!(
                            "キュー滞留{}: {name} に{n}件（連続{streak}/3観測）",
                            if streak >= 3 {
                                "継続"
                            } else {
                                "気味(継続)"
                            }
                        )
                    };
                    if muted || t.hour() < 2 && name == quiet && streak < 3 {
                        silent.push(json!({"code":code,"message":msg}))
                    } else {
                        warn(&mut alerts, streak >= 3, &code, msg)
                    }
                }
            }
        }
        depths.retain(|_, v| v.as_i64().is_some_and(|n| n > 0));
        state["dlq_depths"] = dlq
    }
    if !silent.is_empty() {
        r["night_quiet"] = json!(silent)
    }
    if let Some(m) = r["signatures_10m"].as_object() {
        for (k, v) in m {
            if let Some(n) = v.as_u64().filter(|n| *n > 0) {
                warn(
                    &mut alerts,
                    n >= 3,
                    &format!("sig:{k}"),
                    format!("10分間に {n} 件"),
                )
            }
        }
    }
    if let Some(n) = r["rds"]["dbload"].as_f64().filter(|n| *n >= 6.) {
        warn(
            &mut alerts,
            n >= 12.,
            "rds_dbload",
            format!(
                "RDS DBLoad{}: {n:?}（{}）",
                if n >= 12. { "高騰" } else { "上昇" },
                if n >= 12. {
                    "平均アクティブセッション・閾値12.0"
                } else {
                    "閾値6.0"
                }
            ),
        )
    }
    let mut active = json!({});
    let mut lines = vec![];
    let level = if alerts.iter().any(|v| v["level"] == "CRITICAL") {
        "CRITICAL"
    } else {
        "WARN"
    };
    let summary = format!(
        "starts={} completions={} dbload={} queues_nonzero={}",
        r["chart_starts_30m"],
        r["chart_completions_30m"],
        r["rds"]["dbload"],
        r["queue_depths"].as_object().map_or(0, |m| m.len())
    );
    for a in &mut alerts {
        let code = field(a, "code")?.to_owned();
        let first = state["active_alerts"][&code].as_str().unwrap_or(&ts);
        active[&code] = json!(first);
        a["first_seen"] = json!(first);
        let ongoing = if first == ts {
            String::new()
        } else {
            format!(
                "（初検知 {first} / 継続{}分）",
                (t - parse_time(first)?).num_minutes()
            )
        };
        lines.push(format!(
            "- [{}] {code}: {}{ongoing}",
            field(a, "level")?,
            field(a, "message")?
        ))
    }
    let recovered = state["active_alerts"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
        .filter(|k| active.get(*k).is_none())
        .cloned()
        .collect::<Vec<_>>();
    state["active_alerts"] = active;
    r["alerts"] = json!(alerts);
    let marker = if !lines.is_empty() {
        lines.insert(0, format!("GUARD_ALERT level={level} ts={ts}"));
        lines.push(format!("metrics: {summary}"));
        if let Ok(dir) = path(cfg, "directory") {
            lines.push(format!(
                "raw: {}",
                dir.join(format!("guard-{}.jsonl", t.format("%F")))
                    .display()
            ))
        }
        json!({"kind":"alert","lines":lines,"ts":ts})
    } else if !recovered.is_empty() {
        json!({"kind":"recovered","message":format!("GUARD_RECOVERED ts={ts} 解消: {}",recovered.join(", "))})
    } else {
        json!({"kind":"ok","ts":ts})
    };
    Ok((marker, format!("GUARD_TICK {ts} {summary}")))
}
fn replay(cfg: &Value, dir: &Path, days: u32) -> Result<()> {
    use std::io::BufRead;
    ensure!((1..=90).contains(&days), "days");
    let mut state = json!({});
    let mut checked = 0;
    let mut differs = 0;
    let mut alerts = 0;
    let mut samples = 0;
    let mut skipped = 0;
    let mut last = None;
    let today = now(cfg)?.date_naive();
    let codes = |v: &Value| -> Result<Vec<[String; 4]>> {
        let mut values = v["alerts"]
            .as_array()
            .context("alerts")?
            .iter()
            .map(|x| {
                Ok([
                    field(x, "code")?.to_owned(),
                    field(x, "level")?.to_owned(),
                    field(x, "message")?.to_owned(),
                    field(x, "first_seen")?.to_owned(),
                ])
            })
            .collect::<Result<Vec<_>>>()?;
        values.sort();
        Ok(values)
    };
    for ago in (0..days).rev() {
        let day = today - chrono::Duration::days(i64::from(ago));
        let file = dir.join(format!("guard-{day}.jsonl"));
        if !file.try_exists()? {
            skipped += 1;
            continue;
        }
        ensure!(!file.is_symlink(), "history link");
        for line in std::io::BufReader::new(fs::File::open(file)?).lines() {
            let mut v: Value = serde_json::from_str(&line?)?;
            let t = parse_time(field(&v, "ts")?)?.with_timezone(&jst());
            ensure!(t.date_naive() == day, "unexpected date");
            if last.is_some_and(|old| old > t) {
                skipped += 1;
                continue;
            }
            last = Some(t);
            let expected = codes(&v)?;
            alerts += expected.len();
            // History stores only nonzero depths. Missing samples stay missing.
            if let Some(depths) = v["queue_depths"].as_object_mut() {
                if let Some(prev) = state["dlq_depths"].as_object() {
                    for k in prev.keys() {
                        depths.entry(k).or_insert(json!(0));
                    }
                }
                if let Some(prev) = state["queue_backlog_counts"].as_object() {
                    for k in prev.keys() {
                        depths.entry(k).or_insert(json!(0));
                    }
                }
                depths.entry(field(cfg, "prewarm")?).or_insert(json!(0));
            }
            let (signal, tick) = assess(cfg, t, &mut state, &mut v)?;
            ensure!(tick.starts_with("GUARD_TICK "), "tick");
            if signal["kind"] == "alert" {
                samples += 1
            }
            checked += 1;
            if expected != codes(&v)? {
                differs += 1
            }
        }
    }
    println!(
        "samples={checked} expected_alerts={alerts} alert_samples={samples} different={differs} missing_or_reordered={skipped}"
    );
    ensure!(checked > 0 && differs == 0 && skipped == 0, "review replay");
    Ok(())
}

pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    let dir = path(cfg, "directory")?;
    if let [flag, days] = args
        && flag == "--replay"
    {
        return replay(cfg, &dir, days.parse()?);
    }
    let marker = dir.join(".guard-signal-marker.json");
    if args == ["--signal"] {
        let v = if marker.try_exists()? {
            audit::load(&marker)?
        } else {
            println!("GUARD_OK signal: no marker (未検知)");
            return Ok(());
        };
        match v["kind"].as_str() {
            Some("alert") => {
                for line in v["lines"].as_array().context("lines")? {
                    println!("{}", line.as_str().context("line")?)
                }
            }
            Some("recovered") => println!("{}", field(&v, "message")?),
            Some("ok") => (),
            _ => println!("GUARD_OK signal: no marker"),
        }
        return Ok(());
    }
    ensure!(args.is_empty(), "unexpected arguments");
    let lock = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".guard.lock"))?;
    lock.lock()?;
    let t = now(cfg)?;
    let p = dir.join("guard-state.json");
    let mut state = audit::load(&p)?;
    let mut data = remote::block(sample(cfg, t))?;
    let (signal, tick) = assess(cfg, t, &mut state, &mut data)?;
    append(&dir.join(format!("guard-{}.jsonl", t.format("%F"))), &data)?;
    atomic(&p, &serde_json::to_vec(&state)?)?;
    atomic(&marker, &serde_json::to_vec(&signal)?)?;
    println!("{tick}");
    Ok(())
}
#[test]
fn gaps_and_close_samples() -> Result<()> {
    let t = parse_time("2026-01-01T01:00:00+09:00")?;
    let mut st = Value::Null;
    let mut alerts = vec![];
    for (i, q) in [
        (0, Some(7)),
        (5, Some(6)),
        (6, Some(6)),
        (10, None),
        (15, Some(6)),
        (20, Some(6)),
        (25, Some(6)),
    ] {
        night(&mut st, t + Duration::minutes(i), q, "queue", &mut alerts);
    }
    assert!(alerts.is_empty());
    night(
        &mut st,
        t + Duration::minutes(30),
        Some(6),
        "queue",
        &mut alerts,
    );
    assert_eq!(alerts.len(), 1);
    Ok(())
}
#[test]
fn tick_and_signal_are_separate() -> Result<()> {
    let cfg = json!({"quiet":"a","prewarm":"b"});
    let t = parse_time("2026-01-01T12:00:00+09:00")?;
    let mut state = json!({});
    for (i, n, expected) in [
        (0, 0, "ok"),
        (1, 20, "alert"),
        (2, 20, "recovered"),
        (3, 20, "ok"),
    ] {
        let mut r = json!({"chart_starts_30m":3,"chart_completions_30m":3,"queue_depths":{"sample-dlq":n},"rds":{},"signatures_10m":{}});
        let (m, line) = assess(&cfg, t + Duration::minutes(i * 5), &mut state, &mut r)?;
        assert_eq!(m["kind"], expected);
        assert!(line.starts_with("GUARD_TICK "));
    }
    Ok(())
}
