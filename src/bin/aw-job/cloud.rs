// Read-only monitoring. Never write log payloads to a report.
use super::remote::{block, call, client, fetch, fixture};
use super::*;
use chrono::Duration;
use sha2::{Digest, Sha256};
pub(super) async fn aws(cfg: &Value, args: &[&str]) -> Result<Value> {
    // Prefer the standalone macOS installation over a package-manager interpreter.
    let program = if cfg!(target_os = "macos") && Path::new("/usr/local/bin/aws").is_file() {
        "/usr/local/bin/aws"
    } else {
        "aws"
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.env_remove("GH_TOKEN").args(args).args([
        "--profile",
        field(cfg, "profile")?,
        "--region",
        field(cfg, "region")?,
        "--output",
        "json",
        "--no-cli-pager",
    ]);
    call(cmd).await
}
async fn metric(
    cfg: &Value,
    namespace: &str,
    metric: &str,
    dim: &str,
    key: &str,
    start: &str,
    end: &str,
) -> Result<f64> {
    let data = aws(
        cfg,
        &[
            "cloudwatch",
            "get-metric-statistics",
            "--namespace",
            namespace,
            "--metric-name",
            metric,
            "--dimensions",
            &format!("Name={dim},Value={}", field(cfg, key)?),
            "--start-time",
            start,
            "--end-time",
            end,
            "--period",
            "60",
            "--statistics",
            "Sum",
        ],
    )
    .await?;
    data["Datapoints"]
        .as_array()
        .context("no datapoints")?
        .iter()
        .map(|r| r["Sum"].as_f64().context("invalid sum"))
        .sum()
}
async fn check(cfg: &Value, start: &str, end: &str) -> Result<Option<[f64; 3]>> {
    if let Some(v) = cfg.get("sample") {
        return Ok(serde_json::from_value(v.clone())?);
    }
    let res = aws(
        cfg,
        &[
            "cloudwatch",
            "describe-alarms",
            "--alarm-name-prefix",
            field(cfg, "alarm_prefix")?,
            "--max-records",
            "1",
        ],
    )
    .await?;
    if res["MetricAlarms"]
        .as_array()
        .context("invalid alarms")?
        .is_empty()
    {
        return Ok(None);
    }
    let (t, d, f) = tokio::try_join!(
        metric(
            cfg,
            "AWS/Events",
            "TriggeredRules",
            "RuleName",
            "rule",
            start,
            end
        ),
        metric(
            cfg,
            "AWS/SNS",
            "NumberOfNotificationsDelivered",
            "TopicName",
            "topic",
            start,
            end
        ),
        metric(
            cfg,
            "AWS/SNS",
            "NumberOfNotificationsFailed",
            "TopicName",
            "topic",
            start,
            end
        )
    )?;
    Ok(Some([t, d, f]))
}
async fn report(cfg: &Value) -> Result<String> {
    let today = now(cfg)?;
    let mut start = today
        .date_naive()
        .and_hms_opt(9, 0, 0)
        .unwrap()
        .and_local_timezone(jst())
        .unwrap();
    if today <= start {
        start -= Duration::days(1)
    }
    let begin = start.with_timezone(&Utc).to_rfc3339();
    let end = today.with_timezone(&Utc).to_rfc3339();
    let jobs = cfg["environments"]
        .as_array()
        .context("environments missing")?;
    ensure!(!jobs.is_empty() && jobs.len() <= 16, "invalid environments");
    let results = futures_util::future::join_all(jobs.iter().map(|v| check(v, &begin, &end))).await;
    let mut lines = vec![];
    let mut priority = 0;
    for (v, r) in jobs.iter().zip(results) {
        let env = field(v, "name")?;
        let (level, line) = match r {
            Err(_) => (2, format!("{env}: 確認失敗")),
            Ok(None) => (0, format!("{env}=未導入")),
            Ok(Some([t, d, f])) => {
                let level = if t < 1. || d < 1. || f > 0. { 3 } else { 1 };
                (
                    level,
                    format!("{env}: EventBridge検知={t} SNS配信={d} SNS失敗={f}"),
                )
            }
        };
        lines.push(line);
        priority = priority.max(level);
    }
    Ok(format!(
        "CANARY_{} window={}-{}JST {}",
        ["NOT_DEPLOYED", "OK", "ERROR", "MISSING"][priority],
        start.format("%m/%d %H:%M"),
        today.format("%H:%M"),
        lines.join(" / ")
    ))
}
pub fn canary(_: &[String], cfg: &Value) -> Result<()> {
    println!("{}", block(report(cfg))?);
    Ok(())
}

async fn counts(cfg: &Value, team: u64, start: i64, end: i64) -> Result<[u64; 2]> {
    let query = format!(
        r#"fields @message | filter @message like /karte transfer flow: (composed|failed)/ | parse @message /"team_id"\s*:\s*"?(?<tid>\d+)/ | parse @message /karte transfer flow: (?<kind>composed|failed)/ | filter tid = "{team}" | stats count() as n by kind"#
    );
    let q = aws(
        cfg,
        &[
            "logs",
            "start-query",
            "--log-group-name",
            field(cfg, "log_group")?,
            "--start-time",
            &start.to_string(),
            "--end-time",
            &end.to_string(),
            "--query-string",
            &query,
        ],
    )
    .await?;
    for _ in 0..35 {
        let r = aws(
            cfg,
            &[
                "logs",
                "get-query-results",
                "--query-id",
                field(&q, "queryId")?,
            ],
        )
        .await?;
        match field(&r, "status")? {
            "Running" | "Scheduled" => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
            "Complete" => {
                let mut n = [0u64; 2];
                for row in r["results"].as_array().context("results")? {
                    let cells = row.as_array().context("cells")?;
                    let col = |k: &str| {
                        cells
                            .iter()
                            .find(|v| v["field"] == k)
                            .and_then(|v| v["value"].as_str())
                            .context("field")
                    };
                    let i = match col("kind")? {
                        "failed" => 0,
                        "composed" => 1,
                        _ => anyhow::bail!("unknown outcome"),
                    };
                    n[i] = n[i].checked_add(col("n")?.parse()?).context("overflow")?;
                }
                return Ok(n);
            }
            _ => anyhow::bail!("query failed"),
        }
    }
    anyhow::bail!("query timed out")
}
async fn inspect(
    cfg: &Value,
    marker: &Value,
    team: u64,
    sample: Option<&Value>,
) -> Result<Option<String>> {
    let start = DateTime::parse_from_rfc3339(field(marker, "since")?)?.timestamp();
    let end = now(cfg)?.timestamp();
    ensure!(start > 0 && start < end, "invalid window");
    let [failed, composed] = match sample {
        Some(v) => serde_json::from_value(v["counts"].clone())?,
        None => counts(cfg, team, start, end).await?,
    };
    if failed == 0 && composed == 0 && marker["confirmed"] == true {
        return Ok(None);
    }
    let flow = field(cfg, "flow")?;
    let live = if let Some(v) = sample {
        v["live"].clone()
    } else {
        let mut url = reqwest::Url::parse(field(cfg, "base_url")?)?;
        ensure!(
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "invalid URL"
        );
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid base"))?
            .pop_if_empty()
            .extend(["teams", &team.to_string(), "flows", flow]);
        let headers: std::collections::BTreeMap<String, String> =
            remote::edge_headers("AW_V2_FLOW_HEADERS").await?;
        let mut req = client()?.get(url);
        if std::env::var_os("AW_V2_EDGE_HOST").is_some() {
            req = req.bearer_auth(std::env::var("AW_V2_FLOW_TOKEN")?);
        }
        for (key, value) in headers {
            req = req.header(key, value);
        }
        fetch(req).await?["data"].take()
    };
    let hash = format!("{:x}", Sha256::digest(field(&live, "source")?.as_bytes()));
    ensure!(
        live["team_id"] == team
            && live["flow_name"] == flow
            && live["scope_type"] == "team"
            && live["source_sha256"] == hash,
        "scope or digest mismatch"
    );
    let status = if marker["confirmed"] != true
        || marker["sha"] != hash
        || marker["version"] != live["published_version"]
        || live["published_version"].is_null()
    {
        "ERROR"
    } else if failed != 0 {
        "FAILED"
    } else {
        "CHECK"
    };
    Ok(Some(format!(
        "{status} failed={failed} composed={composed}"
    )))
}
/// A CHECK line is left out only when the workplace's check-ack.json, a regular file and no link, holds exactly this line with the since
/// and sha of the watch.json this run judged. Anything missing, unreadable, broken, linked or
/// different keeps the line; FAILED and ERROR lines are always kept.
fn acked(dir: &Path, line: &str, watch: &Value) -> bool {
    let (Some(since), Some(sha)) = (watch["since"].as_str(), watch["sha"].as_str()) else {
        return false;
    };
    if !line.starts_with("CHECK ") || since.is_empty() || sha.is_empty() {
        return false;
    }
    let file = dir.join("check-ack.json");
    let read = || -> Result<Value> {
        ensure!(
            fs::symlink_metadata(&file)?.file_type().is_file(),
            "not a file"
        );
        let f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&file)?;
        Ok(serde_json::from_reader(std::io::Read::take(&f, 64 * 1024))?)
    };
    read().is_ok_and(|ack| ack == json!({"line": line, "since": since, "sha": sha}))
}
pub fn patrol(_: &[String], cfg: &Value) -> Result<()> {
    let lines = patrol_lines(cfg)?;
    if lines.is_empty() {
        println!("TRANSFER_IDLE")
    } else {
        println!("{}", lines.join("\n"))
    }
    Ok(())
}
fn patrol_lines(cfg: &Value) -> Result<Vec<String>> {
    let dir = path(cfg, "directory")?;
    let samples = fixture(cfg)?;
    let re = regex::Regex::new(r"^team-(\d+)-issue-(\d+)$")?;
    let mut lines = vec![];
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        let name = name.to_string_lossy();
        let Some(m) = re.captures(&name) else {
            continue;
        };
        let marker = e.path().join("watch.json");
        if !e.file_type()?.is_dir() || !marker.try_exists()? {
            continue;
        }
        let team = m[1].parse::<u64>()?;
        let issue = m[2].parse::<u64>()?;
        let result = block(async {
            ensure!(!marker.is_symlink(), "unexpected link");
            let data: Value = serde_json::from_slice(&fs::read(&marker)?)?;
            let line = inspect(cfg, &data, team, samples.as_ref().map(|s| &s[&*name])).await?;
            Ok((data, line))
        });
        match result {
            Ok((data, Some(t))) => {
                let line = t.replacen(' ', &format!(" team={team} issue={issue} "), 1);
                if !acked(&e.path(), &line, &data) {
                    lines.push(line)
                }
            }
            Ok((_, None)) => {}
            Err(_) => lines.push(format!("ERROR team={team} issue={issue}")),
        }
    }
    lines.sort();
    Ok(lines)
}
#[test]
fn canary_order() -> Result<()> {
    let cfg = json!({"as_of":"2026-03-01T09:00:00+09:00","environments":[{"name":"one","sample":[1,1,1]},{"name":"two","sample":null}]});
    assert!(block(report(&cfg))?.starts_with("CANARY_MISSING window=02/28 09:00"));
    Ok(())
}
#[test]
fn patrol_mismatch() -> Result<()> {
    let cfg = json!({"as_of":"2026-03-01T09:00:00+09:00","flow":"test"});
    let marker = json!({"since":"2026-02-28T00:00:00Z","confirmed":true});
    assert!(block(inspect(&cfg, &marker, 1, Some(&json!({"counts":[0,0]}))))?.is_none());
    assert!(
        block(inspect(
            &cfg,
            &marker,
            1,
            Some(&json!({"counts":[1,0],"live":{"source":"a","team_id":2}}))
        ))
        .is_err()
    );
    Ok(())
}
#[test]
fn patrol_leaves_out_only_acknowledged_checks() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let sha = format!("{:x}", Sha256::digest(b"a"));
    let since = "2026-02-28T00:00:00Z";
    // (team, issue, failed, marker version): live publishes version 3, so version 2 is ERROR.
    let world = |places: &[(u64, u64, u64, u64)]| -> Result<(tempfile::TempDir, Value)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("sora");
        fs::create_dir(&root)?;
        let mut samples = json!({});
        for &(team, issue, failed, version) in places {
            let name = format!("team-{team}-issue-{issue}");
            fs::create_dir(root.join(&name))?;
            fs::write(
                root.join(&name).join("watch.json"),
                json!({"since":since,"confirmed":true,"sha":sha,"version":version}).to_string(),
            )?;
            samples[&name] = json!({"counts":[failed,2],"live":{"source":"a","team_id":team,
                "flow_name":"test","scope_type":"team","source_sha256":sha,"published_version":3}});
        }
        let fixture = tmp.path().join("fixture.json");
        fs::write(&fixture, samples.to_string())?;
        let cfg = json!({"as_of":"2026-03-01T09:00:00+09:00","flow":"test",
            "directory":root,"fixture":fixture});
        Ok((tmp, cfg))
    };
    let place = |cfg: &Value, name: &str| Path::new(cfg["directory"].as_str().unwrap()).join(name);
    let ack = |cfg: &Value, name: &str, v: &Value| {
        fs::write(place(cfg, name).join("check-ack.json"), v.to_string())
    };
    let good = |line: &str| json!({"line": line, "since": since, "sha": sha});
    let check = "CHECK team=1 issue=10 failed=0 composed=2";
    let check4 = "CHECK team=4 issue=40 failed=0 composed=2";
    let failed = "FAILED team=2 issue=20 failed=1 composed=2";
    let error = "ERROR team=3 issue=30 failed=0 composed=2";

    // Every line an acknowledged CHECK: nothing left, so patrol says TRANSFER_IDLE.
    let (_t, cfg) = world(&[(1, 10, 0, 3), (4, 40, 0, 3)])?;
    assert_eq!(patrol_lines(&cfg)?, [check, check4]);
    ack(&cfg, "team-1-issue-10", &good(check))?;
    ack(&cfg, "team-4-issue-40", &good(check4))?;
    assert!(patrol_lines(&cfg)?.is_empty());

    // One thing off, and the CHECK line stays.
    type Setup = Box<dyn Fn(&Path) -> std::io::Result<()>>;
    let write = |v: Value| -> Setup {
        Box::new(move |d: &Path| fs::write(d.join("check-ack.json"), v.to_string()))
    };
    let cases: Vec<(&str, Setup)> = vec![
        ("no ack", Box::new(|_: &Path| Ok(()))),
        (
            "line differs",
            write(good("CHECK team=1 issue=10 failed=0 composed=3")),
        ),
        (
            "since differs",
            write(json!({"line":check,"since":"2026-02-28T00:00:01Z","sha":sha})),
        ),
        (
            "sha differs",
            write(json!({"line":check,"since":since,"sha":"b"})),
        ),
        ("field missing", write(json!({"line":check,"since":since}))),
        (
            "field extra",
            write(json!({"line":check,"since":since,"sha":sha,"x":1})),
        ),
        (
            "broken",
            Box::new(|d: &Path| fs::write(d.join("check-ack.json"), "{")),
        ),
        (
            "unreadable",
            Box::new({
                let v = good(check);
                move |d: &Path| {
                    let f = d.join("check-ack.json");
                    fs::write(&f, v.to_string())?;
                    fs::set_permissions(&f, fs::Permissions::from_mode(0o000))
                }
            }),
        ),
        (
            "link",
            Box::new({
                let v = good(check);
                move |d: &Path| {
                    fs::write(d.join("real.json"), v.to_string())?;
                    std::os::unix::fs::symlink(d.join("real.json"), d.join("check-ack.json"))
                }
            }),
        ),
        (
            "directory",
            Box::new(|d: &Path| fs::create_dir(d.join("check-ack.json"))),
        ),
    ];
    for (name, setup) in cases {
        let (_t, cfg) = world(&[(1, 10, 0, 3)])?;
        setup(&place(&cfg, "team-1-issue-10"))?;
        assert_eq!(patrol_lines(&cfg)?, [check], "{name}");
    }

    // Only another workplace holds the matching ack.
    let (_t, cfg) = world(&[(1, 10, 0, 3), (4, 40, 0, 3)])?;
    ack(&cfg, "team-4-issue-40", &good(check))?;
    assert_eq!(patrol_lines(&cfg)?, [check, check4]);

    // FAILED and ERROR stay next to an acknowledged CHECK, even when acked themselves.
    let (_t, cfg) = world(&[(1, 10, 0, 3), (2, 20, 1, 3), (3, 30, 0, 2)])?;
    assert_eq!(patrol_lines(&cfg)?, [check, error, failed]);
    ack(&cfg, "team-1-issue-10", &good(check))?;
    assert_eq!(patrol_lines(&cfg)?, [error, failed]);
    ack(&cfg, "team-2-issue-20", &good(failed))?;
    ack(&cfg, "team-3-issue-30", &good(error))?;
    assert_eq!(patrol_lines(&cfg)?, [error, failed]);
    Ok(())
}
