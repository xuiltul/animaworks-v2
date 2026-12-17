use super::*;
use chrono::{Datelike, Duration, NaiveDate};
use std::{
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    process::Command,
};

fn dry(args: &[String]) -> Result<bool> {
    ensure!(
        args.is_empty() || args == ["--dry-run"],
        "expected --dry-run"
    );
    Ok(!args.is_empty())
}
fn stream(input: impl std::io::Read) -> Result<Vec<Value>> {
    serde_json::Deserializer::from_reader(input)
        .into_iter()
        .collect::<serde_json::Result<_>>()
        .context("history format")
}
pub fn history(args: &[String], c: &Value) -> Result<()> {
    let src = path(c, "input")?;
    let dst = path(c, "output")?;
    let f = fs::File::open(&src)?;
    let meta = f.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= 128 * 1024 * 1024 && src != dst,
        "invalid input"
    );
    let rows = stream(BufReader::new(f))?;
    ensure!(
        meta.modified()? == src.metadata()?.modified()?,
        "source changed"
    );
    if dry(args)? {
        let same = dst.try_exists()?
            && serde_json::from_reader::<_, Value>(BufReader::new(fs::File::open(&dst)?))?
                == Value::Array(rows);
        println!("matches={same}");
        return Ok(());
    }
    // Keep the existing dashboard's read permissions. Never publish a partial array.
    let mode = if dst.try_exists()? {
        let m = dst.symlink_metadata()?;
        ensure!(
            m.is_file() && m.uid() == unsafe { libc::geteuid() },
            "output owner"
        );
        Some((m.mode() & 0o666, m.gid()))
    } else {
        None
    };
    let tmp = dst.with_file_name(format!(".history-{}", uuid::Uuid::new_v4()));
    atomic(&tmp, &serde_json::to_vec(&rows)?)?;
    let replacement = (|| -> Result<()> {
        if let Some((mode, gid)) = mode {
            std::os::unix::fs::chown(&tmp, None, Some(gid))?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?
        }
        fs::rename(&tmp, &dst)?;
        Ok(())
    })();
    if replacement.is_err() {
        let _ = fs::remove_file(tmp);
    }
    replacement?;
    println!("OK: {} entries written to {}", rows.len(), dst.display());
    Ok(())
}
fn check(c: &Value, day: NaiveDate, t: DateTime<FixedOffset>) -> Result<String> {
    let root = path(c, "directory")?;
    let agent = path(c, "profile")?;
    let recipient = field(c, "recipient")?;
    let days = [day, day + Duration::days(1)]
        .into_iter()
        .filter(|d| *d <= t.date_naive())
        .collect::<Vec<_>>();
    let re =
        regex::Regex::new(r"(?:【週次財務】|週次財務(?:分析)?レポート)\s*(\d{4}-\d{2}-\d{2})")?;
    let (mut snapshot, mut report, mut sent, mut failed) = (false, false, false, false);
    for d in &days {
        let stamp = d.format("%Y%m%d");
        snapshot |= audit::load(&root.join(format!("snapshot_{stamp}.json")))
            .is_ok_and(|v| field(&v, "generated_at").is_ok());
        report |= root
            .join(format!("report_{stamp}.md"))
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0);
        let log = agent.join(format!("activity_log/{d}.jsonl"));
        if !log.try_exists()? {
            continue;
        }
        for line in BufReader::new(fs::File::open(log)?).lines() {
            let Ok(v) = serde_json::from_str::<Value>(&line?) else {
                continue;
            };
            if v["type"] != "message_sent" || v["to"] != recipient {
                continue;
            }
            let body = field(&v, "content")
                .or_else(|_| field(&v, "summary"))
                .unwrap_or_default();
            for s in body.lines().filter(|s| !s.trim().is_empty()).take(3) {
                let Some(cap) = re.captures(s) else { continue };
                if !days.iter().any(|day| day.to_string() == cap[1]) {
                    continue;
                }
                if s.contains("収集不能") {
                    failed = true
                } else {
                    sent |= body.contains(&format!("report_{}.md", cap[1].replace('-', "")))
                }
            }
        }
    }
    let label = format!("OK 週次財務 {day}: ");
    if snapshot && report && sent {
        return Ok(format!("{label}snapshot・report・{recipient}報告あり"));
    }
    if snapshot && failed {
        return Ok(format!(
            "{label}reportなし、全社失敗の連絡あり（全社失敗時の手順）"
        ));
    }
    let state = audit::load(&agent.join("state/cron_occurrences.json"))?;
    let task = &state["occurrences"][field(c, "task")?];
    if task["status"] == "running"
        && let Ok(start) = parse_time(field(task, "started_at")?)
        && (Duration::zero()..=Duration::hours(3)).contains(&(t - start))
    {
        return Ok(format!(
            "{label}実行中（開始 {}）。金曜の確認で再判定する",
            start.format("%H:%M")
        ));
    }
    let target = format!("{recipient}報告");
    let missing = [
        ("snapshot", snapshot),
        ("report", report),
        (target.as_str(), sent),
    ]
    .into_iter()
    .filter_map(|(label, ok)| (!ok).then_some(label))
    .collect::<Vec<_>>()
    .join("・");
    Ok(format!(
        "【要対応】週次財務レポート {day} 回が未完了（{} 時点）。欠けているもの: {missing}。",
        t.format("%m/%d %H:%M")
    ))
}
pub fn weekly(args: &[String], c: &Value) -> Result<()> {
    let t = now(c)?;
    let day = match args {
        [] => {
            t.date_naive() - Duration::days(((t.weekday().num_days_from_monday() + 4) % 7) as i64)
        }
        [key, val] if key == "--date" => NaiveDate::parse_from_str(val, "%Y%m%d")?,
        _ => anyhow::bail!("expected --date YYYYMMDD"),
    };
    println!(
        "{}",
        check(c, day, t)
            .unwrap_or_else(|_| "【要対応】週次財務の未完了検知スクリプトが失敗".to_string())
    );
    Ok(())
}
fn news(text: &str, issue: &str) -> bool {
    text.split("\nlinux (")
        .next()
        .is_some_and(|s| s.starts_with("linux (") && s.contains(issue))
}
pub fn kernel(args: &[String], c: &Value) -> Result<()> {
    let dry = dry(args)?;
    let stamp = path(c, "stamp")?;
    let raw = Command::new("apt-cache")
        .env("LC_ALL", "C")
        .args(["policy", "linux-image-generic"])
        .output()?;
    let text = String::from_utf8(raw.stdout)?;
    let version = text
        .lines()
        .find_map(|s| s.trim().strip_prefix("Candidate:"))
        .unwrap_or_default()
        .trim();
    if !raw.status.success()
        || version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+-~:".contains(&b))
    {
        println!("KERNEL_CHECK_ERROR: candidate not found");
        return Ok(());
    }
    let quiet = format!("NO_KERNEL_FIX_NEWS candidate={version}");
    if stamp.try_exists()? {
        println!("{quiet} (already notified)");
        return Ok(());
    }
    match Command::new("dpkg")
        .args(["--compare-versions", version, "ge", field(c, "minimum")?])
        .status()?
        .code()
    {
        Some(1) => {
            println!("{quiet}");
            return Ok(());
        }
        Some(0) => (),
        _ => anyhow::bail!("version comparison"),
    }
    let url = field(c, "changelog")?.replace("{version}", version);
    ensure!(url.starts_with("https://"), "https required");
    let body = remote::block(async {
        remote::bytes(
            remote::client()?
                .get(url)
                .timeout(std::time::Duration::from_secs(30)),
        )
        .await
    });
    match body {
        Ok(b) if !b.is_empty() => {
            if news(&String::from_utf8_lossy(&b), field(c, "issue")?) {
                let ver = Command::new("uname").arg("-r").output()?;
                ensure!(ver.status.success(), "uname");
                if !dry {
                    atomic(&stamp, now(c)?.to_rfc3339().as_bytes())?
                }
                println!(
                    "KERNEL_FIX_AVAILABLE candidate={version} running={} cve_in_changelog=yes",
                    String::from_utf8(ver.stdout)?.trim()
                )
            } else {
                println!("{quiet} (CVE not in changelog)")
            }
        }
        _ => println!("{quiet} (changelog fetch failed)"),
    };
    Ok(())
}
fn usage(dir: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // statvfs fills the entire structure on success.
    let s = unsafe {
        ensure!(
            libc::statvfs(name.as_ptr(), stat.as_mut_ptr()) == 0,
            "tmp usage"
        );
        stat.assume_init()
    };
    ensure!(s.f_blocks > 0, "unknown size");
    Ok(((s.f_blocks - s.f_bfree) as u128 * 100 / s.f_blocks as u128) as u64)
}
fn tier(name: &str, percent: u64, age: u64) -> Option<u8> {
    if [
        ".X11-unix",
        ".ICE-unix",
        ".XIM-unix",
        ".font-unix",
        ".Test-unix",
        "systemd-private-",
        "snap-private-",
        "tmux-",
        "ssh-",
        "claude-",
        ".mount_",
        "pr-review",
    ]
    .iter()
    .any(|k| name.starts_with(k))
    {
        return None;
    }
    if age >= 12 * 3600
        && [
            "tfdata-",
            "tf-cache-",
            "tf-plugin-cache-",
            "nuget-packages",
            "nuget-http-cache",
            "pytest-of-",
            "MSBuildTemp",
            "aw-machine-codex-",
        ]
        .iter()
        .any(|k| name.starts_with(k))
    {
        return Some(1);
    }
    if percent >= 60 && age >= 24 * 3600 {
        return Some(2);
    }
    if percent >= 85 && age >= 2 * 3600 {
        return Some(3);
    }
    None
}
pub fn patrol(args: &[String], c: &Value) -> Result<()> {
    let apply = args == ["--apply"];
    ensure!(
        apply || args.is_empty() || args == ["--dry-run"],
        "expected --apply or --dry-run"
    );
    let dir = Path::new("/tmp").canonicalize()?;
    let dev = dir.metadata()?.dev();
    let before = usage(&dir)?;
    let mut audit = if apply {
        ensure!(
            cfg!(target_os = "linux") && c.get("as_of").is_none() && c.get("fixture").is_none(),
            "only live linux"
        );
        Some(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(path(c, "log")?)?,
        )
    } else {
        None
    };
    let mut entries = vec![];
    let mut bytes = 0u64;
    for e in fs::read_dir(&dir)? {
        let e = e?;
        let p = e.path();
        let Ok(m) = p.symlink_metadata() else {
            continue;
        };
        if !m.is_dir() && !m.is_file() || m.uid() != unsafe { libc::geteuid() } || m.dev() != dev {
            continue;
        }
        let Some(t) = tier(
            &e.file_name().to_string_lossy(),
            before,
            m.modified()?.elapsed().unwrap_or_default().as_secs(),
        ) else {
            continue;
        };
        entries.push((t, p, m))
    }
    entries.sort_by_key(|e| e.0);
    let mut deleted = vec![];
    for (t, p, m) in entries {
        if apply
            && t > 1
            && !c["extra_cache_prefixes"].as_array().is_some_and(|a| {
                a.iter().filter_map(Value::as_str).any(|s| {
                    s.len() >= 4 && p.file_name().unwrap().to_string_lossy().starts_with(s)
                })
            })
        {
            continue;
        }
        if t == 3 && (!apply || usage(&dir)? < 85) {
            break;
        }
        let Ok(new) = p.symlink_metadata() else {
            continue;
        };
        if new.ino() != m.ino()
            || new.dev() != dev
            || m.modified()? != new.modified()?
            || new.uid() != m.uid()
        {
            continue;
        }
        let size = Command::new("du").args(["-skx", "--"]).arg(&p).output()?;
        if !size.status.success() {
            continue;
        }
        let kb = String::from_utf8(size.stdout)?
            .split_whitespace()
            .next()
            .context("du")?
            .parse::<u64>()?;
        if apply {
            let current = p.symlink_metadata()?;
            if current.ino() != m.ino()
                || current.dev() != dev
                || current.modified()? != m.modified()?
                || current.uid() != m.uid()
            {
                continue;
            }
            if m.is_dir() {
                fs::remove_dir_all(&p)?
            } else {
                fs::remove_file(&p)?
            }
        }
        bytes += kb * 1024;
        deleted.push(json!({"path":p,"tier":format!("tier{t}"),"mb":kb as f64/1024.}));
    }
    let after = usage(&dir)?;
    if let Some(ref mut f) = audit
        && !deleted.is_empty()
    {
        writeln!(
            f,
            "{}",
            json!({"ts":now(c)?.to_rfc3339(),"usage_before":before,"usage_after":after,"freed_mb":bytes as f64/1048576.,"deleted":deleted})
        )?;
    }
    let label = if after >= 85 {
        "CRITICAL"
    } else if deleted.is_empty() {
        "OK"
    } else if apply {
        "CLEANED"
    } else {
        "CANDIDATES"
    };
    println!(
        "STATUS: {label} usage={before}%->{after}% freed={:.1}GB deleted={} candidates={}",
        if apply { bytes as f64 / 1e9 } else { 0. },
        if apply { deleted.len() } else { 0 },
        deleted.len()
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_multiline() -> Result<()> {
        assert_eq!(stream(b"{\n\"a\":1} {\t}\n".as_slice())?.len(), 2);
        assert!(stream(b"{} {".as_slice()).is_err());
        Ok(())
    }
    #[test]
    fn first_release_only() {
        assert!(!news("linux (new)\nlinux (old) issue", "issue"));
        assert!(news("linux (new) issue\nlinux (old)", "issue"));
        assert_eq!(tier("ssh-temp", 99, 999999), None);
        assert_eq!(tier("tfdata-abc", 0, 43200), Some(1));
        assert_eq!(tier("work", 85, 7200), Some(3));
    }
    #[test]
    fn reporting_requires_delivery() -> Result<()> {
        let t = tempfile::tempdir()?;
        let p = t.path();
        let c = json!({"directory":p,"profile":p,"recipient":"review","task":"weekly"});
        fs::create_dir(p.join("activity_log"))?;
        fs::write(
            p.join("snapshot_20250102.json"),
            r#"{"generated_at":"now"}"#,
        )?;
        fs::write(p.join("report_20250103.md"), "report")?;
        let time = parse_time("2025-01-03T12:00:00+09:00")?;
        let day = time.date_naive() - Duration::days(1);
        assert!(check(&c, day, time)?.starts_with("【要対応】"));
        let log = p.join("activity_log/2025-01-03.jsonl");
        fs::write(log,json!({"type":"message_sent","to":"review","content":"【週次財務】2025-01-03\nreport_20250103.md"}).to_string())?;
        assert!(check(&c, day, time)?.starts_with("OK "));
        Ok(())
    }
}
fn unread(
    cfg: &Value,
    reply: &Value,
    previous: &Value,
    ignored: &Value,
) -> Result<(Value, String)> {
    use std::collections::BTreeSet;
    ensure!(
        reply["success"] == true && previous.is_object(),
        "incomplete unread data"
    );
    let mut skip = BTreeSet::new();
    for ids in [
        &cfg["ignore"],
        ignored,
        &ignored["chat_ids"],
        &ignored["ids"],
    ] {
        if let Some(ids) = ids.as_array() {
            for id in ids {
                skip.insert(id.as_str().context("ignored id")?);
            }
        }
    }
    let list = reply["data"]
        .as_array()
        .or_else(|| reply["data"]["items"].as_array())
        .context("missing chats")?;
    let mut state = json!({});
    let mut alerts = vec![];
    let mut page = BTreeSet::new();
    for c in list {
        let id = field(c, "id").or_else(|_| field(c, "chatID"))?;
        ensure!(page.insert(id), "duplicate chat");
        let n = c["unreadCount"].as_u64().context("missing count")?;
        let title = c["title"]
            .as_str()
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect::<String>();
        let network = c["accountID"].as_str().unwrap_or("?");
        state[id] = json!({"unread":n,"network":network,"title":title});
        if !skip.contains(id) && previous[id]["unread"].as_u64().is_none_or(|v| n > v) {
            alerts.push((n, format!("- [{network}] {title} (未読{n}) chatID={id}")));
        }
    }
    alerts.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
    let mut output = format!("New Beeper unread: {}", alerts.len());
    for (_, line) in alerts.into_iter().take(15) {
        output.push('\n');
        output.push_str(&line)
    }
    Ok((state, output))
}
pub fn beeper(args: &[String], c: &Value) -> Result<()> {
    let dry = dry(args)?;
    let p = path(c, "state")?;
    let lock = fs::File::open(p.parent().context("state")?)?;
    lock.try_lock()?;
    let reply = if let Some(fake) = remote::fixture(c)? {
        ensure!(dry, "fixture requires --dry-run");
        fake
    } else {
        let mut cmd = tokio::process::Command::new(path(c, "client")?);
        cmd.env_clear()
            .env("HOME", std::env::var_os("HOME").context("HOME")?)
            .env("PATH", std::env::var_os("PATH").context("PATH")?)
            .env("BEEPER_ACCESS_TOKEN", std::env::var("BEEPER_ACCESS_TOKEN")?)
            .args([
                "chats",
                "list",
                "--unread",
                "--limit",
                "100",
                "-t",
                "127.0.0.1",
                "--json",
            ]);
        remote::block(remote::call(cmd))?
    };
    let (v, msg) = unread(
        c,
        &reply,
        &audit::load(&p)?,
        &audit::load(&path(c, "ignore_file")?)?,
    )?;
    if !dry {
        atomic(&p, &serde_json::to_vec(&v)?)?
    }
    println!("{msg}");
    Ok(())
}
#[test]
fn unread_delta() -> Result<()> {
    let data = json!({"success":true,"data":{"items":[{"id":"one","unreadCount":2},{"chatID":"two","unreadCount":3}]}});
    let (s, out) = unread(&json!({}), &data, &json!({}), &json!({"ids":["two"]}))?;
    assert!(out.starts_with("New Beeper unread: 1"));
    assert_eq!(
        unread(&json!({}), &data, &s, &json!({}))?.1,
        "New Beeper unread: 0"
    );
    Ok(())
}
