use super::*;
use chrono::Datelike;
use regex::Regex;
use std::io::{Read, Seek, SeekFrom};
fn elapsed(s: &str) -> Option<i64> {
    let (days, time) = s.split_once('-').unwrap_or(("0", s));
    let values = time
        .split(':')
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if !(2..=3).contains(&values.len()) {
        return None;
    }
    Some(days.parse::<i64>().ok()? * 86400 + values.iter().fold(0, |a, n| a * 60 + n))
}
fn log_stamp(text: &str, t: DateTime<FixedOffset>) -> Result<Option<i64>> {
    let re = Regex::new(r"(?m)^(\w{3} +\d+ \d\d:\d\d:\d\d) \S+ .*Client connected: [^\[\s]+")?;
    let Some(m) = re.captures_iter(text).last() else {
        return Ok(None);
    };
    let parse = |y| DateTime::parse_from_str(&format!("{y} {} +0900", &m[1]), "%Y %b %d %T %z");
    let mut stamp = parse(t.year())?;
    if stamp > t + chrono::Duration::days(1) {
        stamp = parse(t.year() - 1)?
    }
    Ok(Some(stamp.timestamp()))
}
pub(super) fn command(bin: &str, args: &[&str]) -> Result<String> {
    let mut c = tokio::process::Command::new(bin);
    c.args(args);
    remote::block(host::probe(
        c,
        if bin == "/usr/bin/xcrun" { 180 } else { 30 },
    ))
}
fn human() -> Result<bool> {
    let front = command("/usr/bin/lsappinfo", &["front"])?;
    ensure!(!front.trim().is_empty(), "unknown foreground");
    let info = command(
        "/usr/bin/lsappinfo",
        &["info", "-only", "name", front.trim()],
    )?;
    ensure!(!info.trim().is_empty(), "unknown foreground");
    if !info.contains("\"Simulator\"") {
        return Ok(false);
    }
    let data = command("/usr/sbin/ioreg", &["-c", "IOHIDSystem"])?;
    let n = Regex::new(r#""HIDIdleTime" = (\d+)"#)?
        .captures(&data)
        .context("unknown user activity")?[1]
        .parse::<u64>()?;
    Ok(n < 900_000_000_000)
}
#[derive(Default)]
struct Activity {
    app: bool,
    tool: bool,
    count: usize,
    uptime: Option<i64>,
}
fn activity(text: &str) -> Result<Activity> {
    let re = Regex::new(r"(^|/)(xcodebuild|idb_companion|appium|maestro)(\s|$)|\bsimctl\b")?;
    let mut a = Activity::default();
    for line in text.lines() {
        let mut f = line.split_whitespace();
        let Some(pid) = f.next() else { continue };
        if pid.parse::<u32>().ok() == Some(std::process::id()) {
            continue;
        }
        let time = f.next().context("etime")?;
        let app = line
            .trim_end()
            .ends_with("/Simulator.app/Contents/MacOS/Simulator");
        let sim = line.contains("launchd_sim") && line.contains("/CoreSimulator/Devices/");
        if sim || app {
            a.app |= app;
            a.count += usize::from(sim);
            let n = elapsed(time).context("invalid uptime")?;
            a.uptime = Some(a.uptime.unwrap_or(n).min(n))
        }
        a.tool |= re.is_match(line)
    }
    Ok(a)
}
fn processes() -> Result<Activity> {
    activity(&command("/bin/ps", &["-Ao", "pid=,etime=,args="])?)
}
fn latest_use(cfg: &Value, t: DateTime<FixedOffset>) -> Result<i64> {
    let mut log = fs::File::open(path(cfg, "simlog")?)?;
    log.seek(SeekFrom::Start(
        log.metadata()?.len().saturating_sub(4_000_000),
    ))?;
    let mut buf = vec![];
    log.read_to_end(&mut buf)?;
    let stamp = log_stamp(&String::from_utf8_lossy(&buf), t)?
        .context("cannot verify simulator activity")?;
    Ok(stamp)
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    let apply = args == ["--apply"];
    ensure!(apply || args.is_empty(), "unexpected arguments");
    ensure!(
        !apply || (cfg.get("as_of").is_none() && cfg.get("fixture").is_none()),
        "live clock required"
    );
    let skip = path(cfg, "skip")?;
    if skip.try_exists()? {
        return Ok(());
    }
    let p = path(cfg, "state")?;
    let t = now(cfg)?;
    let a = processes()?;
    let save = |v: &Value| -> Result<()> {
        if apply {
            fs::create_dir_all(p.parent().context("state parent")?)?;
            atomic(&p, &serde_json::to_vec(v)?)?
        }
        Ok(())
    };
    let Some(age) = a.uptime else {
        return save(&json!({}));
    };
    if a.tool || human()? {
        return save(&json!({"last_tool_seen":t.timestamp()}));
    }
    let last = audit::load(&p)?["last_tool_seen"]
        .as_f64()
        .unwrap_or_default() as i64;
    let stamp = latest_use(cfg, t)?;
    let idle = age.min(t.timestamp() - last.max(stamp));
    if idle < 10800 {
        return Ok(());
    }
    if !apply {
        println!("SIM_IDLE count={} seconds={idle}", a.count);
        return Ok(());
    }
    let current = processes()?;
    if current.tool
        || human()?
        || skip.try_exists()?
        || current.count != a.count
        || current.app != a.app
        || latest_use(cfg, now(cfg)?)? > stamp
        || audit::load(&p)?["last_tool_seen"]
            .as_f64()
            .unwrap_or_default() as i64
            > last
        || current.uptime.is_none_or(|v| v < 10800)
    {
        return Ok(());
    }
    let result = command("/usr/bin/xcrun", &["simctl", "shutdown", "all"]);
    if a.app && result.is_ok() {
        let _ = command(
            "/usr/bin/osascript",
            &["-e", "tell application \"Simulator\" to quit"],
        );
    }
    std::thread::sleep(std::time::Duration::from_secs(5));
    let left = processes()?;
    let ok = result.is_ok() && left.count == 0 && !left.app;
    let code = if ok { "SIM_REAPED" } else { "SIM_REAP_FAILED" };
    let line = format!("{code} count={} left={} idle={idle}", a.count, left.count);
    println!("{line}");
    host::append(cfg, path(cfg, "log")?, &line)?;
    ensure!(ok, "simulator shutdown incomplete");
    save(&json!({}))
}
#[test]
fn year_boundary_and_busy_tools() -> Result<()> {
    assert_eq!(elapsed("1-01:03:10"), Some(90190));
    let t = parse_time("2026-01-01T00:03:00+09:00")?;
    assert_eq!(
        log_stamp("Dec 31 23:59:00 host test Client connected: tool[1]", t)?,
        Some(t.timestamp() - 240)
    );
    let a = activity(
        "0 02:20:00 launchd_sim /CoreSimulator/Devices/test\n0 1:00 /bin/xcodebuild test",
    )?;
    assert!(a.tool);
    assert_eq!(a.count, 1);
    Ok(())
}
