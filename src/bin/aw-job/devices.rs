use super::*;
use regex::Regex;
use std::os::unix::fs::FileTypeExt;
use std::process::Stdio;
use tokio::process::Command;
fn record(cfg: &Value, reason: &str) -> Result<()> {
    let now = Utc::now().with_timezone(&jst());
    let mut f = fs::OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path(cfg, "audit")?)?;
    writeln!(
        f,
        "- {}〜{}（JST） | Mac | {} | {}",
        now.format("%F %R"),
        (now + chrono::Duration::minutes(5)).format("%R"),
        reason,
        field(cfg, "operator")?
    )?;
    f.sync_all()?;
    Ok(())
}
fn probe(cfg: &Value, bin: &str, args: &[&str], limit: u64) -> Result<String> {
    let sdk = path(cfg, "sdk")?;
    let mut cmd = Command::new(sdk.join(bin));
    cmd.args(args)
        .env("ANDROID_HOME", &sdk)
        .env("ANDROID_SDK_ROOT", &sdk)
        .env("JAVA_HOME", path(cfg, "java")?);
    remote::block(async {
        use tokio::io::AsyncWriteExt;
        let mut child = cmd
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut input) = child.stdin.take() {
            let _ = input.write_all(b"no\n").await;
        }
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(limit),
            child.wait_with_output(),
        )
        .await??;
        ensure!(result.status.success(), "device command failed");
        Ok(String::from_utf8(result.stdout)?)
    })
}
fn ios(cfg: &Value, repair: bool) -> Result<String> {
    let name = field(cfg, "ios")?;
    let model = "com.apple.CoreSimulator.SimDeviceType.iPad-mini-A17-Pro";
    let sim = |a: &[&str], n| probe(cfg, "/usr/bin/xcrun", a, n);
    let list = || -> Result<Vec<Value>> {
        let v: Value =
            serde_json::from_str(&sim(&["simctl", "list", "devices", "available", "-j"], 12)?)?;
        Ok(v["devices"]
            .as_object()
            .context("devices")?
            .values()
            .filter_map(Value::as_array)
            .flatten()
            .filter(|d| d["name"] == name)
            .cloned()
            .collect())
    };
    let mut devices = list()?;
    if devices.is_empty() && repair {
        record(cfg, "専用 iOS シミュレーター作成")?;
        let id = sim(
            &[
                "simctl",
                "create",
                name,
                model,
                "com.apple.CoreSimulator.SimRuntime.iOS-26-4",
            ],
            30,
        )?;
        devices = list()?;
        ensure!(
            devices.len() == 1 && devices[0]["udid"] == id.trim(),
            "ambiguous"
        )
    }
    if devices.len() != 1 {
        return Ok("missing-or-duplicate".into());
    }
    let d = &devices[0];
    if d["deviceTypeIdentifier"] != model {
        return Ok("unexpected-device".into());
    }
    let id = field(d, "udid")?;
    uuid::Uuid::parse_str(id)?;
    if d["state"] == "Shutdown" && repair {
        record(cfg, "専用 iOS シミュレーター起動")?;
        sim(&["simctl", "boot", id], 30)?;
        sim(&["simctl", "bootstatus", id], 75)?;
        let after = list()?;
        ensure!(after.len() == 1 && after[0]["udid"] == id, "ambiguous");
        return Ok(format!("{} {id}", field(&after[0], "state")?));
    }
    Ok(format!("{} {id}", field(d, "state")?))
}
fn android(cfg: &Value, repair: bool) -> Result<String> {
    let name = github::valid(field(cfg, "avd")?)?;
    let base = path(cfg, "avds")?;
    let dir = base.join(format!("{name}.avd"));
    let ini = base.join(format!("{name}.ini"));
    if !path(cfg, "sdk")?
        .join("system-images/android-34/google_apis/arm64-v8a/system.img")
        .is_file()
    {
        return Ok("image-missing".into());
    }
    if repair && !dir.try_exists()? && !ini.try_exists()? && !dir.is_symlink() && !ini.is_symlink()
    {
        record(cfg, "専用 Android 仮想端末作成")?;
        probe(
            cfg,
            "cmdline-tools/latest/bin/avdmanager",
            &[
                "create",
                "avd",
                "-n",
                name,
                "-k",
                "system-images;android-34;google_apis;arm64-v8a",
                "-d",
                "pixel_tablet",
            ],
            45,
        )?;
    }
    Ok(if ini.is_file()
        && !dir.is_symlink()
        && fs::read_to_string(dir.join("config.ini"))
            .is_ok_and(|s| s.contains("android-34/google_apis/arm64-v8a"))
    {
        name
    } else {
        "missing-or-mismatch"
    }
    .into())
}
const SERIAL: &str = "emulator-5598";
fn adb(cfg: &Value, launch: bool) -> Result<String> {
    let avd = github::valid(field(cfg, "avd")?)?;
    let run = |a: &[&str]| probe(cfg, "platform-tools/adb", a, 12);
    let devices = run(&["devices"])?;
    if let Some(row) = devices
        .lines()
        .find(|l| l.starts_with(&format!("{SERIAL}\t")))
    {
        if row != format!("{SERIAL}\tdevice") {
            return Ok("offline".into());
        }
        if run(&["-s", SERIAL, "emu", "avd", "name"])?.lines().next() != Some(avd) {
            return Ok("port-busy".into());
        }
        if run(&["-s", SERIAL, "shell", "getprop", "ro.build.version.sdk"])?.trim() != "34" {
            return Ok("wrong-api".into());
        }
        return Ok(
            if run(&["-s", SERIAL, "shell", "getprop", "sys.boot_completed"])?.trim() == "1" {
                SERIAL
            } else {
                "starting"
            }
            .into(),
        );
    }
    if !launch {
        return Ok("absent".into());
    }
    if path(cfg, "avds")?
        .join(format!("{avd}.avd/hardware-qemu.ini.lock"))
        .try_exists()?
    {
        return Ok("locked".into());
    }
    for port in [5598, 5599] {
        std::net::TcpListener::bind(("127.0.0.1", port))?;
    }
    record(cfg, "専用 Android 仮想端末起動")?;
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new(path(cfg, "sdk")?.join("emulator/emulator"))
        .process_group(0)
        .args([
            "-avd",
            avd,
            "-port",
            "5598",
            "-no-window",
            "-no-audio",
            "-no-snapshot",
            "-no-boot-anim",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok("launched".into())
}
fn tasks(cfg: &Value) -> Result<(usize, Vec<String>)> {
    let db = rusqlite::Connection::open_with_flags(
        path(cfg, "database")?,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut st=db.prepare("select ready or coalesce(length(current_attempt),0)>0, entry_json from tasks where anima=? and archived=0")?;
    let mut rows = st.query([field(cfg, "agent")?])?;
    let pattern =
        Regex::new("(?i)Colima|16GB|検証枠|列[ABC]空き|CoreSimulator|専用AVD|API ?34|simctl")?;
    let mut busy = 0;
    let mut refs = vec![];
    while let Some(row) = rows.next()? {
        let v: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let w = &v["meta"]["waiting_for"];
        if row.get::<_, bool>(0)? || v["status"] == "in_progress" {
            busy += 1
        } else if v["status"] == "pending"
            && w["kind"] == "external"
            && let Some(s) = w["ref"].as_str().filter(|s| pattern.is_match(s))
        {
            refs.push(s.to_string())
        }
    }
    Ok((busy, refs))
}
async fn usage(cfg: &Value, t: i64) -> Result<()> {
    let mut ps = Command::new("/bin/ps");
    ps.args(["-axo", "comm="]);
    let mut vm = Command::new("/usr/local/bin/prlctl");
    vm.args(["list", "-a", "-o", "status"]);
    let mut docker = Command::new(path(cfg, "docker")?);
    docker.args([
        "--host",
        &format!("unix://{}", path(cfg, "socket")?.display()),
        "ps",
        "--format",
        "{{.State}}",
    ]);
    let (p, v, d) = tokio::join!(
        host::probe(ps, 5),
        host::probe(vm, 5),
        host::probe(docker, 5)
    );
    let mut counts = Value::Null;
    if let Ok(text) = p {
        for k in [
            "node",
            "php",
            "dotnet",
            "xcodebuild",
            "emulator",
            "qemu-system-aarch64",
            "qemu-system-aarch64-headless",
            "Simulator",
            "watchman",
            "Runner.Listener",
            "Runner.Worker",
        ] {
            counts[k] = json!(
                text.lines()
                    .filter(|s| Path::new(s.trim()).file_name().is_some_and(|n| n == k))
                    .count()
            )
        }
    }
    let running = |v: Result<String>| {
        v.ok()
            .map(|s| s.lines().filter(|s| s.trim() == "running").count())
    };
    atomic(
        &path(cfg, "usage")?,
        &serde_json::to_vec(
            &json!({"ts":t,"processes":counts,"running_vms":running(v),"running_containers":running(d)}),
        )?,
    )
}
fn allowed(apply: bool, busy: usize, gb: i64, paused: bool) -> bool {
    apply && busy == 0 && gb >= 16 && !paused
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    let output = path(cfg, "host")?;
    let prefix = field(cfg, "prefix")?;
    if args.is_empty() {
        if output.try_exists()? {
            println!("{}", fs::read_to_string(output)?)
        } else {
            println!("{prefix}_NO_REPORT")
        }
        return Ok(());
    }
    let apply = args == ["--scheduled", "--apply"];
    ensure!(apply || args == ["--scheduled"], "unexpected arguments");
    ensure!(
        cfg.get("as_of").is_none() && cfg.get("fixture").is_none(),
        "live clock required"
    );
    let lock = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path(cfg, "lock")?)?;
    match lock.try_lock() {
        Ok(()) => (),
        Err(fs::TryLockError::WouldBlock) => {
            println!("{prefix}_OK");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    }
    let last = audit::load(&output)?;
    let t = now(cfg)?.timestamp();
    let (busy, refs) = tasks(cfg)?;
    let text = refs.join("\n");
    let (src, gb) = remote::block(host::capacity(cfg))?;
    let mut out = json!({"ts":t,"source":src,"availableGiB":gb,"busy":busy,"waiting":refs.len()});
    let mut issues = vec![];
    if !refs.is_empty() && gb < 16 {
        issues.push("capacity")
    }
    if audit::load(&path(cfg, "status")?)?["background_worker_pool_size"] != 8 {
        issues.push("pool")
    }
    let available = allowed(true, busy, gb, path(cfg, "pause")?.try_exists()?);
    let eligible = apply && available;
    let need_ios = Regex::new("(?i)iOS|CoreSimulator|simctl|iPad")?.is_match(&text);
    let avd = field(cfg, "avd")?;
    type Probe = fn(&Value, bool) -> Result<String>;
    for (key, probe, needed, ok) in [
        ("ios", ios as Probe, need_ios, "Booted "),
        (
            "android",
            android as Probe,
            Regex::new("(?i)API ?34|Android|AVD")?.is_match(&text),
            avd,
        ),
    ] {
        let stamp = format!("{key}_attempt");
        let mut attempt = last[&stamp].as_i64().unwrap_or_default();
        let mut value = probe(cfg, false);
        if eligible
            && needed
            && value.as_ref().is_ok_and(|s| !s.starts_with(ok))
            && t - attempt >= 1800
        {
            attempt = t;
            value = probe(cfg, true)
        }
        let s = value.unwrap_or_else(|_| "probe-failed".into());
        if needed && !s.starts_with(ok) {
            issues.push(key)
        }
        out[key] = json!(s);
        out[stamp] = json!(attempt)
    }
    let service = path(cfg, "service")?
        .metadata()
        .is_ok_and(|m| m.file_type().is_socket());
    out["ios_service"] = json!(service);
    if !service && need_ios {
        issues.push("ios-service")
    }
    let mut boot = last["boot_attempt"].as_i64().unwrap_or_default();
    if available && out["android"] == avd && Regex::new("(?i)API ?34")?.is_match(&text) {
        let mut status =
            adb(cfg, eligible && t - boot >= 1800).unwrap_or_else(|_| "probe-failed".into());
        if status == "launched" {
            boot = t;
            status = "starting".into()
        }
        if status != SERIAL
            && (!matches!(status.as_str(), "starting" | "offline") || t - boot >= 300)
        {
            issues.push("adb")
        }
        out["adb"] = json!(status)
    }
    out["boot_attempt"] = json!(boot);
    let idle = if busy == 0 && !refs.is_empty() {
        last["idle_since"].as_i64().filter(|n| *n > 0).unwrap_or(t)
    } else {
        0
    };
    out["idle_since"] = json!(idle);
    if idle > 0 && t - idle >= 900 {
        issues.push("idle")
    }
    let prev = last["alert"].as_i64().unwrap_or_default();
    let alert = !issues.is_empty() && (last["issues"] != json!(issues) || t - prev >= 3600);
    out["issues"] = json!(issues);
    out["alert"] = json!(if alert { t } else { prev });
    atomic(&output, &serde_json::to_vec(&out)?)?;
    let _ = remote::block(usage(cfg, t));
    if alert {
        println!("{prefix}_CHECK {}", issues.join(" "))
    } else {
        println!("{prefix}_OK")
    }
    Ok(())
}
#[test]
fn repair_gate() {
    assert!(allowed(true, 0, 16, false));
    for p in [
        (false, 0, 16, false),
        (true, 1, 16, false),
        (true, 0, -1, false),
        (true, 0, 15, false),
        (true, 0, 16, true),
    ] {
        assert!(!allowed(p.0, p.1, p.2, p.3))
    }
}
