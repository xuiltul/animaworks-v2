use super::audit::load;
use super::*;

fn query(cfg: &Value, id: Option<&str>) -> Result<Value> {
    let mut cmd = tokio::process::Command::new(path(cfg, "gate")?);
    cmd.arg("--json");
    let limit = if let Some(key) = id {
        ensure!(
            !key.starts_with('-') && !key.is_empty(),
            "invalid request id"
        );
        cmd.args(["status", key]);
        60
    } else {
        cmd.arg("delegate-list")
            .env("ANIMAWORKS_ANIMA_DIR", path(cfg, "profile")?)
            .env_remove(format!("{}_TOKEN", field(cfg, "prefix")?));
        90
    };
    remote::block(async {
        tokio::time::timeout(std::time::Duration::from_secs(limit), remote::call(cmd)).await?
    })
}
fn elapsed(v: &Value, now: f64) -> f64 {
    now - v.as_f64().unwrap_or_default()
}
fn update(
    state: &mut Value,
    submit: &Value,
    reply: &Value,
    now: f64,
    name: &str,
) -> Option<String> {
    if submit.is_object() && submit["id"].as_str().is_none_or(str::is_empty) {
        if elapsed(&state["error_at"], now) < 3600. {
            return None;
        }
        state["error_at"] = json!(now);
        return Some(format!(
            "CONTAINMENT_ERROR {name} submit.json に id がありません"
        ));
    }
    state["checked_at"] = json!(now);

    let Some(current) = reply["state"]
        .as_str()
        .filter(|_| reply.get("error").is_none())
    else {
        let error = reply["message"]
            .as_str()
            .or_else(|| reply["error"].as_str())
            .unwrap_or("status unavailable");
        state["last_error"] = json!(error);
        if elapsed(&state["error_at"], now) < 3600. {
            return None;
        }
        state["error_at"] = json!(now);
        return Some(format!(
            "CONTAINMENT_ERROR {name} ゲートの状態を読めません（{error}）"
        ));
    };
    state["last_error"] = Value::Null;
    if current != state["state"] {
        let line = format!(
            "CONTAINMENT_UPDATE {name} {} -> {current}",
            state["state"].as_str().unwrap_or("-")
        );
        state["state"] = json!(current);
        state["since"] = json!(now);
        state.as_object_mut()?.remove("reminded_at");
        return Some(line);
    }
    let started = submit["expires_at"]
        .as_f64()
        .map(|v| v - 21600.)
        .or_else(|| state["since"].as_f64())
        .unwrap_or(now);
    if current == "pending"
        && now - started >= 1800.
        && elapsed(&state["reminded_at"], now) >= 1800.
    {
        state["reminded_at"] = json!(now);
        return Some(format!(
            "CONTAINMENT_WAITING {name} {}",
            ((now - started) / 60.) as i64
        ));
    }
    None
}
fn lock(dir: &Path) -> Result<fs::File> {
    let f = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".aw-approval.lock"))?;
    f.try_lock()?;
    Ok(f)
}
pub fn watch(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let root = path(cfg, "directory")?;
    let _guard = lock(&root)?;
    let mut folders = fs::read_dir(root)?.collect::<std::io::Result<Vec<_>>>()?;
    folders.sort_by_key(|f| f.file_name());
    let t = now(cfg)?.timestamp() as f64;
    let mut quiet = true;
    for folder in folders {
        if !folder.file_type()?.is_dir() || folder.file_name() == "playbooks" {
            continue;
        }
        let p = folder.path();
        let submit = p.join("submit.json");
        if !submit.try_exists()? || p.join("result.md").try_exists()? {
            continue;
        }
        let file = p.join(".watch.json");
        let mut state = load(&file)?;
        let request = load(&submit).unwrap_or_default();
        let result = field(&request, "id")
            .and_then(|s| query(cfg, Some(s)))
            .unwrap_or_default();
        let message = update(
            &mut state,
            &request,
            &result,
            t,
            &folder.file_name().to_string_lossy(),
        );
        atomic(&file, &serde_json::to_vec(&state)?)?;
        if let Some(m) = message {
            println!("{m}");
            quiet = false
        }
    }
    if quiet {
        println!("CONTAINMENT_OK")
    }
    Ok(())
}
fn pending(cfg: &Value, items: &Value, seen: &mut Value) -> Result<Vec<String>> {
    let rows = items["requests"].as_array().context("missing requests")?;
    let t = now(cfg)?.timestamp() as f64;
    let mut next = json!({});
    let mut lines = vec![];
    for row in rows {
        let key = field(row, "id")?;
        if elapsed(&seen[key], t) < 1800. {
            next[key] = seen[key].clone();
            continue;
        }
        let expires =
            DateTime::from_timestamp(row["expires_at"].as_f64().context("expiry")? as i64, 0)
                .context("expiry")?
                .with_timezone(&jst());
        let kinds = row["kinds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(",");
        let flag = field(cfg, "notified")?;
        let team = match &row["team"] {
            Value::Null => "None".to_owned(),
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => anyhow::bail!("invalid team"),
        };
        let title = row["title"]
            .as_str()
            .unwrap_or("")
            .replace(['\n', '\r'], " ");
        lines.push(format!(
            "{} {key} account={} team={team} kinds={kinds} expires={} {flag}={} title={title}",
            field(cfg, "prefix")?,
            field(row, "account")?,
            expires.format("%m/%d_%H:%M"),
            if row[flag] == true { "yes" } else { "no" }
        ));
        next[key] = json!(t);
    }
    *seen = next;
    Ok(lines)
}
pub fn delegates(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let prefix = field(cfg, "prefix")?;
    let file = path(cfg, "seen")?;
    let err = path(cfg, "errors")?;
    let _guard = lock(file.parent().context("parent")?)?;
    let mut seen = load(&file)?;
    match query(cfg, None).and_then(|data| pending(cfg, &data, &mut seen)) {
        Ok(lines) => {
            atomic(&file, &serde_json::to_vec(&seen)?)?;
            if err.try_exists()? {
                fs::remove_file(err)?
            }
            if !lines.is_empty() {
                println!("{}", lines.join("\n"));
                return Ok(());
            }
        }
        Err(_) => {
            let n = if err.try_exists()? {
                fs::read_to_string(&err)?
                    .trim()
                    .parse::<u64>()?
                    .saturating_add(1)
            } else {
                1
            };
            atomic(&err, n.to_string().as_bytes())?;
            if n == 3 || n % 12 == 0 {
                println!("{prefix}_ERROR 委任の承認待ちを {n} 回続けて確認できません");
                return Ok(());
            }
        }
    }
    println!("{prefix}_NONE");
    Ok(())
}
#[test]
fn throttles_pending_and_errors() {
    let mut s = json!({});
    let r = json!({"state":"pending"});
    for (t, emit) in [(0, true), (1799, false), (1800, true), (1810, false)] {
        assert_eq!(
            update(&mut s, &Value::Null, &r, 10000. + t as f64, "sample").is_some(),
            emit
        )
    }
    for t in [12000., 12001., 15600.] {
        assert_eq!(
            update(&mut s, &Value::Null, &Value::Null, t, "sample").is_some(),
            t != 12001.
        )
    }
}
#[test]
fn delegated_notice_keeps_team_title_and_throttle() -> Result<()> {
    let cfg = json!({"prefix":"DELEGATE","notified":"notified"});
    let rows = json!({"requests":[{"id":"x","account":"a","team":42,"expires_at":2000000000,"title":"request","kinds":["read"]}]});
    let mut seen = json!({});
    let first = pending(&cfg, &rows, &mut seen)?;
    assert!(first[0].contains("team=42 ") && first[0].ends_with("notified=no title=request"));
    assert!(pending(&cfg, &rows, &mut seen)?.is_empty());
    pending(&cfg, &json!({"requests":[]}), &mut seen)?;
    assert_eq!(seen, json!({}));
    Ok(())
}
