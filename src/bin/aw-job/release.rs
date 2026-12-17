use super::*;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE},
};
use chrono::{Datelike, Duration, Timelike, Weekday};
use cloud::aws;
use github::api;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::process::Stdio;
type Time = DateTime<FixedOffset>;
fn window(t: Time) -> bool {
    t.weekday() == Weekday::Tue && (19..22).contains(&t.hour())
}
fn valid_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn signing_key(cfg: &Value) -> Result<Ed25519KeyPair> {
    let public = fs::read_to_string(path(cfg, "public_key")?)?;
    let der = STANDARD.decode(
        public
            .lines()
            .filter(|s| !s.starts_with("-----"))
            .collect::<String>(),
    )?;
    ensure!(
        der.len() == 44 && der.starts_with(&[48, 42, 48, 5, 6, 3, 43, 101, 112, 3, 33, 0]),
        "expected Ed25519"
    );
    let password = std::env::var("AW_V2_RELEASE_SECRET")?;
    ensure!(password.trim().len() >= 48, "signing material unavailable");
    let seed = ring::digest::digest(&ring::digest::SHA256, password.trim().as_bytes());
    let key = Ed25519KeyPair::from_seed_and_public_key(seed.as_ref(), &der[12..])
        .map_err(|_| anyhow::anyhow!("key mismatch"))?;
    Ok(key)
}
fn ticket(
    cfg: &Value,
    stage: &str,
    branch: &str,
    sha: &str,
    parent: u64,
    t: Time,
) -> Result<String> {
    ensure!(
        window(t)
            && regex::Regex::new(r"^Release/0\.[1-9][0-9]*$")?.is_match(branch)
            && valid_sha(sha)
            && matches!((stage, parent), ("apply", 0) | ("deploy", 1..)),
        "invalid release"
    );
    let repo = github::repo(cfg)?;
    let stamp = t.timestamp();
    let key = signing_key(cfg)?;
    let msg = format!("{repo}:production:v1:{stage}:{branch}:{sha}:{stamp}:{parent}");
    let sig = key.sign(msg.as_bytes());
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key.public_key().as_ref())
        .verify(msg.as_bytes(), sig.as_ref())
        .map_err(|_| anyhow::anyhow!("verification failed"))?;
    Ok(format!(
        "{stamp}.{parent}.{}",
        URL_SAFE.encode(sig.as_ref())
    ))
}
async fn logs(cfg: &Value, a: Time, b: Time) -> Result<Value> {
    let mut query = "stats count(*) as events".to_string();
    for (key, s) in cfg["patterns"].as_object().context("patterns")? {
        let text = s.as_str().context("pattern")?;
        ensure!(
            !text.contains(['\'', '\n', '|'])
                && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
            "pattern"
        );
        query += &format!(", sum(strcontains(@message, '{text}')) as {key}")
    }
    let response = aws(
        cfg,
        &[
            "logs",
            "start-query",
            "--log-group-name",
            &format!("/ecs/{}-app", field(cfg, "cluster")?),
            "--start-time",
            &a.timestamp().to_string(),
            "--end-time",
            &b.timestamp().to_string(),
            "--query-string",
            &query,
        ],
    )
    .await?;
    for _ in 0..20 {
        let v = aws(
            cfg,
            &[
                "logs",
                "get-query-results",
                "--query-id",
                field(&response, "queryId")?,
            ],
        )
        .await?;
        if v["status"] == "Complete" {
            let mut out = json!({});
            for item in v["results"][0].as_array().context("log result")? {
                let k = field(item, "field")?;
                if k != "@ptr" {
                    out[k] = json!(field(item, "value")?.parse::<f64>()?)
                }
            }
            return Ok(out);
        }
        ensure!(
            matches!(v["status"].as_str(), Some("Scheduled" | "Running")),
            "log query incomplete"
        );
        tokio::time::sleep(std::time::Duration::from_secs(1)).await
    }
    anyhow::bail!("log timeout")
}
async fn metrics(cfg: &Value, a: Time, b: Time) -> Result<Value> {
    let prefix = format!("app/{}-edge/", field(cfg, "cluster")?);
    let lbs = aws(
        cfg,
        &[
            "cloudwatch",
            "list-metrics",
            "--namespace",
            "AWS/ApplicationELB",
            "--metric-name",
            "RequestCount",
        ],
    )
    .await?;
    let dims = lbs["Metrics"]
        .as_array()
        .context("metrics")?
        .iter()
        .filter_map(|m| m["Dimensions"].as_array())
        .filter(|d| {
            d.len() == 1
                && d[0]["Value"]
                    .as_str()
                    .is_some_and(|v| v.starts_with(&prefix))
        })
        .collect::<Vec<_>>();
    ensure!(dims.len() == 1, "ambiguous load balancer");
    let queries=[("requests","RequestCount","Sum"),("target5xx","HTTPCode_Target_5XX_Count","Sum"),("elb5xx","HTTPCode_ELB_5XX_Count","Sum"),("latency","TargetResponseTime","p95")].map(|(key,name,stat)|json!({"Id":key,"MetricStat":{"Metric":{"Namespace":"AWS/ApplicationELB","MetricName":name,"Dimensions":dims[0]},"Period":60,"Stat":stat}}));
    let result = aws(
        cfg,
        &[
            "cloudwatch",
            "get-metric-data",
            "--start-time",
            &a.to_rfc3339(),
            "--end-time",
            &b.to_rfc3339(),
            "--metric-data-queries",
            &serde_json::to_string(&queries)?,
        ],
    )
    .await?;
    let rows = result["MetricDataResults"]
        .as_array()
        .context("metric results")?;
    ensure!(
        rows.len() == 4 && result["NextToken"].is_null(),
        "partial metrics"
    );
    let mut out = json!({});
    for row in rows {
        ensure!(row["StatusCode"] == "Complete", "partial metric");
        let values = row["Values"]
            .as_array()
            .context("values")?
            .iter()
            .map(|v| v.as_f64().context("number"))
            .collect::<Result<Vec<_>>>()?;
        let key = field(row, "Id")?;
        out[key] = if key == "latency" {
            json!(values.into_iter().reduce(f64::max))
        } else {
            json!(values.into_iter().sum::<f64>())
        }
    }
    Ok(out)
}
async fn services(cfg: &Value) -> Result<Value> {
    let names = cfg["services"].as_array().context("names")?;
    ensure!(names.len() == 4, "service count");
    let mut args = vec![
        "ecs",
        "describe-services",
        "--cluster",
        field(cfg, "cluster")?,
        "--services",
    ];
    for name in names {
        args.push(name.as_str().context("service")?)
    }
    let rows = aws(cfg, &args).await?;
    let mut out = json!({});
    for v in rows["services"].as_array().context("services")? {
        out[field(v, "serviceName")?] = json!([
            v["runningCount"],
            v["desiredCount"],
            v["pendingCount"],
            v["deployments"][0]["rolloutState"]
        ])
    }
    ensure!(
        names
            .iter()
            .all(|k| k.as_str().is_some_and(|s| out.get(s).is_some()))
            && out.as_object().is_some_and(|m| m.len() == 4),
        "missing service"
    );
    Ok(out)
}
fn snapshot(cfg: &Value, t: Time, minutes: i64) -> Result<Value> {
    let a = t - Duration::minutes(minutes);
    let (mut v, m, s) = remote::block(async {
        tokio::try_join!(logs(cfg, a, t), metrics(cfg, a, t), services(cfg))
    })?;
    v.as_object_mut()
        .context("logs")?
        .extend(m.as_object().context("metrics")?.clone());
    v["minutes"] = json!(minutes);
    v["end"] = json!(t.to_rfc3339());
    Ok(json!({"sample":v,"services":s}))
}
fn healthy(v: &Value) -> Result<bool> {
    let sample = &v["sample"];
    let n = |k: &str| sample[k].as_f64().context("missing metric");
    let services = v["services"].as_object().context("services")?;
    Ok(n("events")? > 0.
        && n("requests")? > 0.
        && n("critical")? == 0.
        && n("mismatches")? == 0.
        && (n("target5xx")? + n("elb5xx")?) / n("requests")? < 0.01
        && services.len() == 4
        && services
            .values()
            .all(|s| s[0].is_u64() && s[0] == s[1] && s[2] == 0 && s[3] == "COMPLETED"))
}
fn gate(repo: &str, sha: &str, parent: Option<&str>) -> Result<()> {
    for context in ["api-e2e", "stg-gate"] {
        let mut ok = false;
        for commit in std::iter::once(sha).chain(parent) {
            ensure!(valid_sha(commit), "commit");
            let v = api(&format!(
                "repos/{repo}/commits/{commit}/status?per_page=100"
            ))?;
            ensure!(v["sha"] == commit, "status sha");
            if let Some(row) = v["statuses"]
                .as_array()
                .context("statuses")?
                .iter()
                .find(|r| r["context"] == context)
            {
                ok = row["state"] == "success";
                break;
            }
        }
        ensure!(ok, "missing or failing staging gate")
    }
    Ok(())
}
fn templates(data: &Value) -> bool {
    data["status"] == "ahead"
        && data["ahead_by"] == 1
        && data["files"].as_array().is_some_and(|a| {
            (1..300).contains(&a.len())
                && a.iter().all(|f| {
                    f["filename"]
                        .as_str()
                        .is_some_and(|p| p.starts_with("terraform/metadata_outputs/production/"))
                        && matches!(f["status"].as_str(), Some("modified" | "added"))
                })
        })
}
fn save(p: &Path, state: &Value) -> Result<()> {
    atomic(p, &serde_json::to_vec(state)?)
}
fn dispatch(cfg: &Value, stage: &str, state: &mut Value, p: &Path, apply: bool) -> Result<()> {
    let repo = github::repo(cfg)?;
    let dir = path(cfg, "directory")?;
    let branch = field(state, "branch")?.to_owned();
    let sha = field(state, "sha")?.to_owned();
    let match_ref = || -> Result<()> {
        ensure!(
            !dir.join("HOLD").try_exists()?
                && apply_watch::migrated(cfg, &repo)? == format!("{branch} {sha}"),
            "hold or release changed"
        );
        Ok(())
    };
    match_ref()?;
    for endpoint in [
        "issues?state=open&labels=release-blocker&per_page=1".to_owned(),
        format!(
            "git/matching-refs/tags/prod-{}.",
            branch.trim_start_matches("Release/")
        ),
    ] {
        ensure!(
            api(&format!("repos/{repo}/{endpoint}"))?
                .as_array()
                .is_some_and(Vec::is_empty),
            "blocked or shipped"
        )
    }
    gate(&repo, &sha, state["before"].as_str())?;
    let t = now(cfg)?;
    let raw =
        fs::read_to_string(path(cfg, "guard")?.join(format!("guard-{}.jsonl", t.date_naive())))?;
    let last: Value = serde_json::from_str(raw.lines().last().context("guard")?)?;
    ensure!(
        (0..720).contains(&(t - parse_time(field(&last, "ts")?)?).num_seconds())
            && last["alerts"].as_array().is_some_and(Vec::is_empty),
        "guard"
    );
    let mut data = snapshot(cfg, t, 15)?;
    ensure!(healthy(&data)?, "unhealthy");
    data["guard"] = last["ts"].clone();
    state[format!("{stage}_baseline")] = data;
    if !apply {
        println!("SHADOW {stage}");
        return Ok(());
    }
    match_ref()?;
    let parent = state["apply"].as_u64().unwrap_or_default();
    let proof = ticket(cfg, stage, &branch, &sha, parent, now(cfg)?)?;
    let mut inputs = json!({"weekly_ticket":proof});
    let workflow = if stage == "apply" {
        inputs["environment"] = json!("production");
        inputs["confirm"] = json!("apply");
        "terraform-apply.yml"
    } else {
        "one-click-release.yml"
    };
    state["phase"] = json!(format!("uncertain-{stage}"));
    save(p, state)?;
    let id = remote::block(async {
        use tokio::io::AsyncWriteExt;
        let mut c = tokio::process::Command::new("gh")
            .args([
                "workflow", "run", workflow, "--repo", &repo, "--ref", &branch, "--json",
            ])
            .env_remove("AW_V2_RELEASE_SECRET")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        c.stdin
            .take()
            .context("stdin")?
            .write_all(&serde_json::to_vec(&inputs)?)
            .await?;
        let result = tokio::time::timeout(std::time::Duration::from_secs(45), c.wait_with_output())
            .await??;
        ensure!(result.status.success(), "uncertain submission");
        let re = regex::Regex::new(r"/actions/runs/(\d+)")?;
        Ok(re
            .captures(std::str::from_utf8(&result.stdout)?)
            .context("uncertain run id")?[1]
            .parse::<u64>()?)
    })?;
    state[stage] = json!(id);
    state["phase"] = json!(stage);
    save(p, state)?;
    println!("START {stage} {id}");
    Ok(())
}
fn tick(cfg: &Value, apply: bool) -> Result<()> {
    let t = now(cfg)?;
    let day = t.date_naive() - Duration::days(t.weekday().days_since(Weekday::Tue) as i64);
    let dir = path(cfg, "directory")?;
    let p = dir.join(format!("{day}.json"));
    let lock = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("lock"))?;
    lock.try_lock()?;
    let mut state = audit::load(&p)?;
    let phase = state["phase"].as_str().unwrap_or("ready").to_owned();
    ensure!(!phase.starts_with("uncertain"), "reconcile run ID manually");
    let repo = github::repo(cfg)?;
    ensure!(api("user")?["login"] == field(cfg, "actor")?, "wrong actor");
    let get = |route: &str| api(&format!("repos/{repo}/{route}"));
    if matches!(phase.as_str(), "apply" | "deploy") {
        let id = state[&phase].as_u64().context("run")?;
        let run = get(&format!("actions/runs/{id}"))?;
        let branch = field(&state, "branch")?;
        ensure!(
            run["id"] == id
                && run["head_sha"] == field(&state, "sha")?
                && run["head_branch"] == branch
                && run["display_title"] == format!("{} {phase} {branch}", field(cfg, "label")?),
            "unexpected run"
        );
        if run["status"] != "completed" {
            ensure!(
                (0..5400).contains(&(t - parse_time(field(&run, "created_at")?)?).num_seconds()),
                "job timeout"
            );
            println!("WATCH {phase} {id} {}", snapshot(cfg, t, 5)?);
            return Ok(());
        }
        if run["conclusion"] != "success" {
            state["phase"] = json!("failed");
            if apply {
                save(&p, &state)?
            }
            println!("STOP {phase} {id}");
            return Ok(());
        }
        if phase == "apply" {
            ensure!(window(t), "expired");
            let refs = get("git/matching-refs/heads/Release/0.")?;
            let (current, sha) = apply_watch::latest(&refs)?;
            let old = field(&state, "sha")?;
            ensure!(branch == current && valid_sha(old), "release changed");
            if sha != old {
                ensure!(
                    templates(&get(&format!("compare/{old}...{sha}"))?),
                    "unexpected template changes"
                )
            }
            state["before"] = json!(old);
            state["sha"] = json!(sha);
            return dispatch(cfg, "deploy", &mut state, &p, apply);
        }
        state["phase"] = json!("observe");
        state["finished"] = json!(field(&run, "updated_at")?);
        if apply {
            save(&p, &state)?
        }
        println!("DEPLOYED {id}")
    }
    if state["phase"] == "observe" {
        let elapsed = t - parse_time(field(&state, "finished")?)?;
        if state["e2e"].is_null() {
            let data = get("actions/workflows/api-e2e-prod.yml/runs?per_page=30")?;
            let label = format!("Production API E2E Tests / {}", state["deploy"]);
            if let Some(r) = data["workflow_runs"]
                .as_array()
                .context("runs")?
                .iter()
                .find(|r| r["display_title"] == label)
                && r["status"] == "completed"
            {
                state["e2e"] = r["id"].clone();
                state["result"] = r["conclusion"].clone();
                if apply {
                    save(&p, &state)?
                }
                println!("E2E {} {}", state["e2e"], state["result"])
            } else if elapsed > Duration::minutes(35) {
                println!("ALERT missing E2E")
            }
        }
        for minute in [0, 15, 60] {
            let k = format!("after{minute}");
            if elapsed >= Duration::minutes(minute) && state.get(&k).is_none() {
                state[&k] = snapshot(cfg, t, 15)?;
                if apply {
                    save(&p, &state)?
                }
                println!("OBSERVE {k} {}", state[&k])
            }
        }
        if elapsed >= Duration::hours(1) && state["e2e"].is_u64() && apply {
            state["phase"] = json!("followup");
            save(&p, &state)?
        }
        return Ok(());
    }
    if phase != "ready" || t.weekday() != Weekday::Tue || t.hour() != 19 || t.minute() >= 15 {
        println!("IDLE");
        return Ok(());
    }
    if day.to_string() == field(cfg, "shadow")? {
        println!("SHADOW only");
        return Ok(());
    }
    let refs = get("git/matching-refs/heads/Release/0.")?;
    let (branch, sha) = apply_watch::latest(&refs)?;
    let decision = audit::load(&dir.join(format!("{day}.ready.json")))?;
    ensure!(
        decision["go"] == true
            && decision["sha"] == sha
            && decision["branch"] == branch
            && decision["observations"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
            && field(&decision, "rollback_tag").is_ok(),
        "no matching GO"
    );
    ensure!(
        fs::read_to_string(dir.join("enabled"))?.trim() == "weekly-v1",
        "disabled"
    );
    let cut = &get("actions/workflows/release-cut.yml/runs?per_page=1")?["workflow_runs"][0];
    ensure!(
        cut["conclusion"] == "success"
            && parse_time(field(cut, "created_at")?)?
                .with_timezone(&jst())
                .date_naive()
                == day,
        "missing release cut"
    );
    state["branch"] = json!(branch);
    state["sha"] = json!(sha);
    state["cut"] = cut["id"].clone();
    dispatch(cfg, "apply", &mut state, &p, apply)
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    if args == ["--check-identity"] {
        ensure!(api("user")?["login"] == field(cfg, "actor")?, "wrong actor");
        let repo = github::repo(cfg)?;
        let project = api(&format!("repos/{repo}"))?;
        ensure!(
            project["full_name"] == repo && project["permissions"]["push"] == true,
            "release role unavailable"
        );
        signing_key(cfg)?;
        println!("RELEASE_IDENTITY_OK");
        return Ok(());
    }
    let apply = args == ["tick", "--apply"];
    ensure!(apply || args == ["tick"], "expected tick");
    ensure!(
        cfg.get("as_of").is_none() && cfg.get("fixture").is_none(),
        "live clock required"
    );
    if let Err(e) = tick(cfg, apply) {
        println!("STOP {e}");
        return Err(e);
    }
    Ok(())
}
#[test]
fn release_guards() -> Result<()> {
    assert!(window(parse_time("2026-01-06T19:00:00+09:00")?));
    assert!(!window(parse_time("2026-01-06T22:00:00+09:00")?));
    let mut data = json!({"status":"ahead","ahead_by":1,"files":[{"filename":"terraform/metadata_outputs/production/test","status":"added"}]});
    assert!(templates(&data));
    data["files"][0]["filename"] = json!("src/main.rs");
    assert!(!templates(&data));
    let mut v = json!({"sample":{"events":1,"requests":100,"critical":0,"mismatches":0,"target5xx":0,"elb5xx":0}});
    for id in 0..4 {
        v["services"][id.to_string()] = json!([1, 1, 0, "COMPLETED"])
    }
    assert!(healthy(&v)?);
    v["sample"]["target5xx"] = json!(1);
    assert!(!healthy(&v)?);
    Ok(())
}
