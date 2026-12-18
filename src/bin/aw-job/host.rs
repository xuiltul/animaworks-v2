use super::*;
use std::time::Duration;
use tokio::process::Command;
pub(super) fn append(cfg: &Value, p: PathBuf, line: &str) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(p)?;
    writeln!(f, "{} {line}", now(cfg)?.format("%FT%T%:z"))?;
    Ok(())
}
fn at(t: i64, fmt: &str) -> String {
    DateTime::from_timestamp(t, 0)
        .filter(|_| t > 0)
        .map(|v| v.with_timezone(&jst()).format(fmt).to_string())
        .unwrap_or_else(|| "なし".into())
}
fn service_lines(data: &Value, t: i64) -> Vec<(bool, String)> {
    let mut lines = vec![];
    let last = data["epoch"].as_i64().unwrap_or_default();
    if t - last > 2700 {
        lines.push((
            true,
            format!(
                "SVC_ALERT [high] 点検停止 最終記録 {}",
                at(last, "%FT%R%:z")
            ),
        ))
    }
    for a in data["alerts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let start = data["alert_first_seen"][a].as_i64().unwrap_or(last);
        let mut s = format!("SVC_ALERT {a} first_seen={}", at(start, "%FT%R%:z"));
        if a.starts_with("[medium]") {
            s.push_str(if t - start >= 3600 {
                " over_1h=yes"
            } else {
                " over_1h=no"
            })
        }
        let silent = a.starts_with("[low] ") || a.starts_with("[medium] ") && t - start < 3600;
        lines.push((!silent || a.to_lowercase().contains("runner"), s))
    }
    for f in data["fixed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let n = data["fixed_counts"][f.split(' ').next().unwrap_or("")]
            .as_u64()
            .unwrap_or(1);
        lines.push((
            !(1..3).contains(&n),
            format!("SVC_FIXED {f}（今日 {n} 回目）"),
        ))
    }
    lines
}
fn backup(cfg: &Value, t: i64) -> Result<Vec<String>> {
    let restic = path(cfg, "restic")?;
    let image = path(cfg, "image")?;
    let running = fs::read_to_string(image.join("running"))
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok());
    let mut lines = vec![];
    let fmt = |e| at(e, "%FT%T%z");
    let field = |v: &Value| match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        x => x.to_string(),
    };
    let load = |p: PathBuf, alerts: &mut Vec<String>| -> Result<Option<Value>> {
        if !p.try_exists()? {
            return Ok(None);
        }
        match audit::load(&p) {
            Ok(v) => Ok(Some(v)),
            Err(_) => {
                alerts.push(format!(
                    "BACKUP_ALERT 状態ファイルが読めない {}",
                    p.display()
                ));
                Ok(None)
            }
        }
    };
    let stamp = |v: &Value| {
        v["time"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| fmt(v["epoch"].as_i64().unwrap_or_default()))
    };
    match load(restic.join("last-backup.json"),&mut lines)? {
        None=>lines.push("BACKUP_ALERT restic: 状態ファイルがない（一度も成功していない）".into()),
        Some(v) if v["status"]=="fail"=>lines.push(format!("BACKUP_ALERT restic: 最後のバックアップが失敗（rc={}・{}）。tail -50 ~/log/restic-mac.log",field(&v["rc"]),field(&v["time"]))),
        Some(v) if t-v["epoch"].as_i64().unwrap_or_default()>43200=>lines.push(format!("BACKUP_ALERT restic: 最後の記録が {}（基準 12時間より古い）。tail -50 ~/log/restic-mac.log",stamp(&v))),
        _=>{}
    }
    for (file, what) in [
        ("last-check.json", "月1の検査（restic check）"),
        ("last-forget.json", "週1の世代整理（forget/prune）"),
    ] {
        if let Some(v) = load(restic.join(file), &mut lines)?
            && v["status"] == "fail"
        {
            lines.push(format!(
                "BACKUP_ALERT restic: {what}が失敗（rc={}・{}）。tail -80 ~/log/restic-mac.log",
                field(&v["rc"]),
                field(&v["time"])
            ))
        }
    }
    match load(image.join("last-fullimage.json"),&mut lines)?{
        None if running.is_none() && t>chrono::DateTime::parse_from_rfc3339("2026-11-03T00:00:00Z")?.timestamp()=>lines.push("BACKUP_ALERT 全体イメージ: まだ一度も S3 へ送れていない。tail -50 ~/log/fullimage-mac.log".into()),
        Some(v) if v["status"]=="fail"=>lines.push(format!("BACKUP_ALERT 全体イメージ: 最後の同期が失敗（rc={}・{}・{}）。tail -50 ~/log/fullimage-mac.log",field(&v["rc"]),field(&v["note"]),field(&v["time"]))),
        Some(v) if t-v["epoch"].as_i64().unwrap_or_default()>40*86400=>lines.push(format!("BACKUP_ALERT 全体イメージ: 最後の同期が {}（基準 40日より古い）",stamp(&v))),
        _=>{}
    }
    if let Some(start) = running
        && start != 0
        && t - start > 108000
    {
        lines.push(format!("BACKUP_ALERT 全体イメージ: 同期が {} から続いている（基準 30時間より長い。その間 Time Machine は止まっている）",fmt(start)))
    }
    if let Some(v) = load(image.join("tm-status.json"), &mut lines)? {
        let last = v["last_ok_epoch"].as_i64().unwrap_or_default();
        if t - last > 21600 {
            let host = cfg["backup_host"].as_str().unwrap_or("NAS");
            lines.push(format!("BACKUP_ALERT timemachine: {host} 上の Time Machine の記録を最後に読めたのが {}（基準 6時間より古い・{}）。{host} に届くか確認",fmt(last),field(&v["note"])));
        }
        let snap = v["last_snapshot_epoch"].as_i64().unwrap_or_default();
        if snap == 0 {
            lines.push("BACKUP_ALERT timemachine: まだ一度も完了していない".into());
        } else if t - snap > 108000 && running.is_none() {
            let stamp = v["last_snapshot"]
                .as_str()
                .filter(|x| !x.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| at(snap, "%FT%T%z"));
            lines.push(format!(
                "BACKUP_ALERT timemachine: 最後の完了が {stamp}（基準 30時間より古い）。間隔は1日"
            ));
        }
    } else {
        lines.push("BACKUP_ALERT timemachine: 見張りの状態ファイルがない（cron の fullimage-mac.sh tm-watch が動いていない）".into())
    }
    Ok(lines)
}
pub(super) async fn probe(mut cmd: Command, limit: u64) -> Result<String> {
    cmd.env_remove("AW_V2_RELEASE_SECRET");
    let r = tokio::time::timeout(
        Duration::from_secs(limit),
        cmd.kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await??;
    ensure!(r.status.success() && r.stderr.is_empty(), "probe failed");
    Ok(String::from_utf8(r.stdout)?)
}
fn disk(s: &str) -> bool {
    let rows = s.lines().collect::<Vec<_>>();
    if rows.len() != 2 {
        return false;
    }
    let v = rows[1].split_whitespace().collect::<Vec<_>>();
    v.len() >= 6
        && v[3].bytes().all(|b| b.is_ascii_digit())
        && v[4]
            .trim_end_matches('%')
            .bytes()
            .all(|b| b.is_ascii_digit())
        && v[3].parse::<u64>().is_ok_and(|x| x >= 60 * 1024 * 1024)
        && v[4]
            .strip_suffix('%')
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|n| n < 80)
}
async fn disk_probe(mut cmd: Command) -> Result<(bool, String, String)> {
    let output = tokio::time::timeout(
        Duration::from_secs(45),
        cmd.env_remove("AW_V2_RELEASE_SECRET")
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await??;
    Ok((
        output.status.success() && output.stderr.is_empty(),
        String::from_utf8(output.stdout)?,
        String::from_utf8(output.stderr)?,
    ))
}
pub fn routine(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.len() == 1, "expected mode");
    let t = now(cfg)?.timestamp();
    let state = path(cfg, "state")?;
    match args[0].as_str() {
        "services" => {
            let data = audit::load(&path(cfg, "services")?)?;
            for (loud, line) in service_lines(&data, t) {
                if loud {
                    println!("{line}")
                } else {
                    append(cfg, state.join("notify-open.md"), &line)?
                }
            }
        }
        "backup" => {
            let text = backup(cfg, t)?.join("\n");
            let ack = state.join("backup-notified.txt");
            if !text.is_empty() && fs::read_to_string(&ack).is_ok_and(|v| v.trim() == text) {
                append(
                    cfg,
                    state.join("backup-repeat.log"),
                    &format!("既報と同一 {}", text.replace('\n', " | ")),
                )?
            } else {
                if ack.try_exists()? {
                    fs::remove_file(ack)?
                }
                if !text.is_empty() {
                    println!("{text}")
                }
            }
        }
        "colima" => {
            let mut ssh = Command::new("/usr/bin/ssh");
            ssh.arg("-F").arg(path(cfg, "ssh_config")?).args([
                "-o",
                "ControlMaster=no",
                "-o",
                "BatchMode=yes",
                "lima-colima",
                "df",
                "-Pk",
                "/var/lib/docker",
            ]);
            let mut docker = Command::new(path(cfg, "docker")?);
            docker.args(["system", "df"]);
            match remote::block(async { tokio::try_join!(disk_probe(ssh), disk_probe(docker)) }) {
                Ok(((true, s, _), (true, d, _)))
                    if disk(&s) && d.contains("Images") && d.contains("Build Cache") =>
                {
                    append(
                        cfg,
                        path(cfg, "log")?,
                        &format!(
                            "OK no cleanup | {} | {}",
                            s.lines().last().unwrap_or(""),
                            d.split_whitespace().collect::<Vec<_>>().join(" ")
                        ),
                    )?
                }
                Ok(((_, s, se), (_, d, de))) => println!(
                    "COLIMA_CHECK: 容量が閾値に達したか測定が不確実。手順書に従い再測定・判断する。\n{s} {se} {d} {de}"
                ),
                _ => println!(
                    "COLIMA_CHECK: 容量が閾値に達したか測定が不確実。手順書に従い再測定・判断する。"
                ),
            }
        }
        _ => anyhow::bail!("invalid routine"),
    }
    Ok(())
}
fn available(s: &str) -> Option<u64> {
    let index = s
        .lines()
        .next()?
        .split_whitespace()
        .position(|s| s == "available")?
        + 1;
    let mem = s
        .lines()
        .find(|s| s.starts_with("Mem:"))?
        .split_whitespace()
        .collect::<Vec<_>>();
    let n = mem.get(index)?.parse::<u64>().ok()?;
    (n <= mem.get(1)?.parse().ok()?).then_some(n)
}
pub(super) async fn capacity(cfg: &Value) -> Result<(String, i64)> {
    let mut ssh = Command::new(path(cfg, "colima")?);
    ssh.args(["ssh", "--profile", "default", "--", "free", "-g"]);
    let mut probes = vec![("ssh".into(), ssh)];
    for (i, v) in cfg["containers"]
        .as_array()
        .context("containers")?
        .iter()
        .enumerate()
    {
        let mut d = Command::new(path(cfg, "docker")?);
        d.args([
            "--host",
            &format!("unix://{}", path(cfg, "socket")?.display()),
            "exec",
            v.as_str().context("container")?,
            "free",
            "-g",
        ]);
        probes.push((format!("rig{}", i + 1), d))
    }
    for (name, mut cmd) in probes {
        cmd.env("LC_ALL", "C");
        for k in [
            "DOCKER_CONTEXT",
            "DOCKER_HOST",
            "DOCKER_TLS_VERIFY",
            "COLIMA_PROFILE",
        ] {
            cmd.env_remove(k);
        }
        if let Ok(raw) = probe(cmd, 10).await
            && let Some(n) = available(&raw)
        {
            return Ok((name, n as i64));
        }
    }
    Ok(("unknown".into(), -1))
}
pub fn refill(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let t = now(cfg)?;
    let db = rusqlite::Connection::open_with_flags(
        path(cfg, "database")?,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut st=db.prepare("select task_id,entry_json,ready or coalesce(length(current_attempt),0)>0 from tasks where anima=? and archived=0 order by json_extract(entry_json,'$.updated_at')")?;
    let mut rows = st.query([field(cfg, "agent")?])?;
    let mut active = 0;
    let mut candidates = vec![];
    let mut app_busy = 0;
    let mut waiting = vec![];
    let app = cfg["app_pattern"]
        .as_str()
        .map(regex::Regex::new)
        .transpose()?;
    let pattern = regex::Regex::new("(?i)Colima|16GB|検証枠|列[ABC]空き|CoreSimulator|専用AVD")?;
    while let Some(r) = rows.next()? {
        let key = r.get::<_, String>(0)?;
        let entry: Value = serde_json::from_str(&r.get::<_, String>(1)?)?;
        let prefix = |k: &str| {
            cfg[k]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|p| key.starts_with(p))
        };
        let is_app = app.as_ref().is_some_and(|re| {
            !prefix("except_prefix")
                && (prefix("app_prefix")
                    || re.is_match(
                        &entry["original_instruction"]
                            .as_str()
                            .unwrap_or_default()
                            .chars()
                            .take(320)
                            .collect::<String>(),
                    ))
        });
        if r.get::<_, bool>(2)? {
            if is_app {
                app_busy += 1
            }

            active += 1;
            continue;
        }
        let v = entry;
        if is_app && v["status"] == "pending" && waiting.len() < 30 {
            waiting.push(key)
        }
        let w = &v["meta"]["waiting_for"];
        if v["status"] == "pending"
            && w["kind"] == "external"
            && pattern.is_match(w["ref"].as_str().unwrap_or(""))
            && t - parse_time(field(&v, "updated_at")?)? >= chrono::Duration::minutes(10)
            && candidates.len() < 20
        {
            candidates.push(r.get::<_, String>(0)?)
        }
    }
    drop(rows);
    drop(st);
    drop(db);
    let minute = chrono::Timelike::minute(&t);
    if !waiting.is_empty() && (minute == 0 || app_busy == 0 && minute.is_multiple_of(15)) {
        let (_, gb) = remote::block(capacity(cfg))?;
        let msg = format!(
            "{} {app_busy} 空き枠 {} 容量GiB {gb} 待ち {} {} 他の候補",
            field(cfg, "app_title")?,
            (8i32 - active).max(0),
            waiting.join(" "),
            field(cfg, "app_action")?
        );
        println!(
            "{}",
            std::iter::once(msg)
                .chain(candidates)
                .collect::<Vec<_>>()
                .join(" ")
        );
        return Ok(());
    }
    if active < 8 && !candidates.is_empty() {
        let (src, n) = remote::block(capacity(cfg))?;
        if n >= 16 {
            let mut host = audit::load(&path(cfg, "host")?).unwrap_or_default();
            if !host["ts"]
                .as_f64()
                .is_some_and(|v| (0.0..600.0).contains(&(t.timestamp() as f64 - v)))
            {
                host = Value::Null
            }
            println!(
                "Colima default {src} available GiB {n} 空き枠 {} 再確認候補（開始許可ではない） {} {} {} {} {}",
                8 - active,
                candidates.join(" "),
                cfg["host_label"].as_str().unwrap_or("ホスト観測"),
                host["ios"].as_str().unwrap_or("不明"),
                host["android"].as_str().unwrap_or("不明"),
                host["adb"].as_str().unwrap_or("未確認")
            );
            return Ok(());
        }
        if chrono::Timelike::minute(&t) < 5 {
            println!(
                "{} {src} {n}",
                cfg["low_label"]
                    .as_str()
                    .unwrap_or("メモリ不足または読取失敗")
            );
            return Ok(());
        }
    }
    println!("VERIFY_QUIET");
    Ok(())
}
#[test]
fn host_boundaries() {
    assert!(disk("header\nd 1 1 62914560 79% /"));
    assert!(!disk("header\nd 1 1 62914560 80% /"));
    assert_eq!(available("total free available\nMem: 30 10 16"), Some(16));
    assert_eq!(available("total available\nMem: 12 16"), None);
    let state = json!({"epoch":5000,"alerts":["[medium] job","[low] runner"],"alert_first_seen":{"[medium] job":1400}});
    assert!(!service_lines(&state, 4999)[0].0);
    assert!(service_lines(&state, 5000).iter().all(|v| v.0));
}

#[test]
fn backup_repeat_respects_snapshot_identity() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let cfg = json!({"restic":dir,"image":dir,"state":dir,"as_of":"2026-08-01T00:00:00+09:00"});
    let t = now(&cfg)?.timestamp();
    for name in ["last-backup.json", "last-fullimage.json"] {
        fs::write(dir.join(name), json!({"epoch":t}).to_string())?;
    }
    let snapshot = |stamp: &str| {
        fs::write(
            dir.join("tm-status.json"),
            json!({"last_snapshot_epoch":t-108001,"last_snapshot":stamp,"last_ok_epoch":t})
                .to_string(),
        )
    };
    snapshot("previous")?;
    let ack = dir.join("backup-notified.txt");
    fs::write(
        &ack,
        "BACKUP_ALERT timemachine: 最後の完了が previous（基準 30時間より古い）。間隔は1日\n",
    )?;
    routine(&["backup".into()], &cfg)?;
    assert!(ack.exists() && dir.join("backup-repeat.log").exists());
    snapshot("changed")?;
    routine(&["backup".into()], &cfg)?;
    assert!(!ack.exists());
    Ok(())
}

fn capacity_verdict(gib: i64) -> &'static str {
    if gib >= 16 { "OK" } else { "WAIT" }
}

pub fn check_capacity(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let (src, gib) = remote::block(capacity(cfg))?;
    let verdict = capacity_verdict(gib);
    println!("{verdict} colima default {src} available_GiB {gib}");
    ensure!(verdict == "OK", "capacity check did not pass");
    Ok(())
}

#[test]
fn capacity_requires_a_known_minimum() {
    for gib in [-1, 0, 15] {
        assert_eq!(capacity_verdict(gib), "WAIT");
    }
    assert_eq!(capacity_verdict(16), "OK");
    assert_eq!(capacity_verdict(32), "OK");
    assert_eq!(available("total available\nMem: 32 -1"), None);
    assert_eq!(available("total free\nMem: 32 22"), None);
}
