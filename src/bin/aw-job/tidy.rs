use super::*;
use chrono::Duration;
use simulator::command;
use std::time::SystemTime;

fn stale(time: SystemTime, days: u64) -> bool {
    time.elapsed().is_ok_and(|d| d.as_secs() >= days * 86400)
}
fn simulator_old(p: &Path) -> Result<bool> {
    if !p.is_dir() || p.is_symlink() {
        return Ok(false);
    }
    let mut latest = None;
    for sub in [
        "data/var/run",
        "data/Library/Logs",
        "data/Library/Preferences",
    ] {
        let v = p.join(sub);
        if v.try_exists()? {
            latest = latest.max(Some(v.metadata()?.modified()?))
        }
    }
    Ok(latest
        .or_else(|| p.metadata().ok()?.created().ok())
        .is_some_and(|t| stale(t, 3)))
}
fn avd_old(ini: &Path, dir: &Path, processes: &str) -> Result<bool> {
    if ini.is_symlink() || dir.is_symlink() || !ini.is_file() || !dir.is_dir() {
        return Ok(false);
    }
    let name = ini
        .file_stem()
        .and_then(|s| s.to_str())
        .context("invalid avd")?;
    if processes.contains(name) || !stale(ini.metadata()?.modified()?, 7) {
        return Ok(false);
    }
    for item in fs::read_dir(dir)? {
        let entry = item?;
        if entry.file_name().to_string_lossy().ends_with(".lock")
            || !stale(entry.path().symlink_metadata()?.modified()?, 7)
        {
            return Ok(false);
        }
    }
    Ok(true)
}
fn devices(cfg: &Value, apply: bool) -> Result<()> {
    let mut owners = cfg["owners"]
        .as_array()
        .context("owners")?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for item in fs::read_dir(path(cfg, "animas")?)? {
        let entry = item?;
        if entry.file_type()?.is_dir() {
            owners.push(entry.file_name().to_string_lossy().into_owned())
        }
    }
    let owned = |s: &str| {
        owners.iter().any(|o| {
            !o.is_empty() && !o.starts_with('.') && s.to_lowercase().starts_with(&o.to_lowercase())
        })
    };
    let simdir = path(cfg, "devices")?;
    let avds = path(cfg, "avds")?;
    ensure!(
        !avds.is_symlink() && !simdir.is_symlink(),
        "unexpected symlink"
    );
    let mode = if apply { "TIDY_DONE" } else { "TIDY_CANDIDATE" };
    let list = || -> Result<Vec<Value>> {
        let data: Value = serde_json::from_str(&command(
            "/usr/bin/xcrun",
            &["simctl", "list", "-j", "devices"],
        )?)?;
        Ok(data["devices"]
            .as_object()
            .context("devices")?
            .values()
            .filter_map(Value::as_array)
            .flatten()
            .cloned()
            .collect())
    };
    let log = path(cfg, "log")?;
    for s in list()? {
        let name = field(&s, "name")?;
        if !owned(name) || s["state"] != "Shutdown" {
            continue;
        }
        let id = field(&s, "udid")?;
        uuid::Uuid::parse_str(id)?;
        if !simulator_old(&simdir.join(id))? {
            continue;
        }
        let msg = format!("{mode} sim name={name}");
        if apply {
            if !list()?
                .iter()
                .any(|v| v["udid"] == id && v["name"] == name && v["state"] == "Shutdown")
                || !simulator_old(&simdir.join(id))?
            {
                continue;
            }
            host::append(cfg, log.clone(), &format!("pending delete-sim {id}"))?;
            command("/usr/bin/xcrun", &["simctl", "delete", id])?;
            ensure!(
                !list()?.iter().any(|v| v["udid"] == id),
                "simulator removal unconfirmed"
            );
            host::append(cfg, log.clone(), &format!("verified delete-sim {id}"))?;
        }
        println!("{msg}")
    }
    if !avds.try_exists()? {
        return Ok(());
    }
    let running = || command("/bin/ps", &["-axo", "command="]);
    let ps = running()?;
    for item in fs::read_dir(&avds)? {
        let ini = item?.path();
        if ini.extension().and_then(|s| s.to_str()) != Some("ini") {
            continue;
        }
        let name = ini
            .file_stem()
            .and_then(|s| s.to_str())
            .context("avd name")?;
        if !owned(name) {
            continue;
        }
        github::valid(name)?;
        let dir = avds.join(format!("{name}.avd"));
        if !avd_old(&ini, &dir, &ps)? {
            continue;
        }
        if apply {
            if !avd_old(&ini, &dir, &running()?)? {
                continue;
            }
            host::append(cfg, log.clone(), &format!("pending delete-avd {name}"))?;
            fs::remove_dir_all(&dir)?;
            fs::remove_file(&ini)?;
            ensure!(
                !dir.try_exists()? && !ini.try_exists()?,
                "AVD removal unconfirmed"
            );
            host::append(cfg, log.clone(), &format!("verified delete-avd {name}"))?;
        }
        println!("{mode} avd name={name}")
    }
    Ok(())
}
fn tab_summary(text: &str, cutoff: DateTime<FixedOffset>) -> (bool, u64) {
    let last = text.lines().last().unwrap_or("");
    let count = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| {
            v["ts"]
                .as_str()
                .and_then(|s| parse_time(s).ok())
                .is_some_and(|t| t >= cutoff)
        })
        .map(|v| {
            v["closed"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| k.as_str() != "close-failed")
                .filter_map(|(_, v)| v.as_u64())
                .sum::<u64>()
        })
        .sum();
    (last.contains("-1712") || last.contains("-1743"), count)
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    let apply = args == ["--apply"];
    ensure!(args.is_empty() || apply, "unexpected arguments");
    ensure!(
        !apply || (cfg.get("as_of").is_none() && cfg.get("fixture").is_none()),
        "live clock required"
    );
    let devices_ok = devices(cfg, apply).is_ok();
    if !devices_ok {
        println!("TIDY_ALERT device inspection or cleanup incomplete")
    }
    let cutoff = now(cfg)? - Duration::days(1);
    let (blocked, n) = tab_summary(
        &fs::read_to_string(path(cfg, "tabs")?).unwrap_or_default(),
        cutoff,
    );
    if blocked {
        println!("TIDY_ALERT chrome-tcc")
    } else if n >= 10 {
        println!("TIDY_ALERT chrome-many {n}")
    }
    let trees = path(cfg, "trees")?;
    if !trees.try_exists()? || trees.metadata()?.modified()?.elapsed()?.as_secs() > 10800 {
        println!("TIDY_ALERT trees missing or stale")
    } else {
        let n = audit::load(&trees)?["skipped_busy"]
            .as_array()
            .map_or(0, Vec::len);
        if n > 0 {
            println!("TIDY_INFO trees-busy {n}")
        }
    }
    let since = cutoff.format("%F %T").to_string();
    if fs::read_to_string(path(cfg, "fd")?)
        .unwrap_or_default()
        .lines()
        .rev()
        .take(200)
        .any(|l| l >= since.as_str() && (l.contains("notify: 失敗") || l.contains("level=red")))
    {
        println!("TIDY_ALERT fd")
    }
    let df = command("/bin/df", &["-P", "/System/Volumes/Data"])?;
    let pct = df
        .lines()
        .last()
        .and_then(|l| {
            l.split_whitespace()
                .find_map(|v| v.strip_suffix('%')?.parse::<u32>().ok())
        })
        .context("disk")?;
    if pct >= 80 {
        println!("TIDY_ALERT disk {pct}%")
    }
    ensure!(devices_ok, "device inspection or cleanup incomplete");
    Ok(())
}
#[test]
fn never_clean_running_locked_or_symlinked() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let ini = tmp.path().join("example.ini");
    let dir = tmp.path().join("example.avd");
    fs::File::create(&ini)?.set_modified(SystemTime::UNIX_EPOCH)?;
    fs::create_dir(&dir)?;
    assert!(avd_old(&ini, &dir, "")?);
    assert!(!avd_old(&ini, &dir, "-avd example")?);
    fs::write(dir.join("device.lock"), "")?;
    assert!(!avd_old(&ini, &dir, "")?);
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&dir, &link)?;
    assert!(!avd_old(&ini, &link, "")?);
    Ok(())
}
