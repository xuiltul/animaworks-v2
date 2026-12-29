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
/// What the AVD lock check asks of the host: `Live` reads the Mac, tests answer from a script.
trait Holders {
    /// False only when kill(pid, 0) says no such process.
    fn alive(&self, pid: i32) -> bool;
    fn processes(&self) -> Result<String>;
    fn devices(&self) -> Result<String>;
    /// lsof on the AVD folder: exit code, stdout, stderr.
    fn openers(&self, dir: &Path) -> Result<(Option<i32>, String, String)>;
    fn free(&self, port: u16) -> bool;
}
struct Live<'a>(&'a Value);
impl Holders for Live<'_> {
    fn alive(&self, pid: i32) -> bool {
        let sent = unsafe { libc::kill(pid, 0) };
        sent == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    fn processes(&self) -> Result<String> {
        let mut ps = Command::new("/bin/ps");
        ps.args(["-axo", "comm="]);
        remote::block(host::probe(ps, 12))
    }
    fn devices(&self) -> Result<String> {
        probe(self.0, "platform-tools/adb", &["devices"], 12)
    }
    fn openers(&self, dir: &Path) -> Result<(Option<i32>, String, String)> {
        let mut lsof = Command::new("/usr/sbin/lsof");
        lsof.args(["-w", "-t", "+D"])
            .arg(dir)
            .kill_on_drop(true)
            .stdin(Stdio::null());
        let r = remote::block(async move {
            Ok(tokio::time::timeout(std::time::Duration::from_secs(12), lsof.output()).await??)
        })?;
        Ok((
            r.status.code(),
            String::from_utf8_lossy(&r.stdout).into(),
            String::from_utf8_lossy(&r.stderr).into(),
        ))
    }
    fn free(&self, port: u16) -> bool {
        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
    }
}
/// The lock as one read: a regular file of ours, 1–20 bytes, with its identity and mtime.
fn snap(lock: &Path) -> Result<(u64, u64, i64, i64, Vec<u8>)> {
    use std::io::Read;
    let st = fs::symlink_metadata(lock)?;
    ensure!(
        st.file_type().is_file()
            && st.uid() == unsafe { libc::getuid() }
            && (1..=20).contains(&st.len()),
        "lock"
    );
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(lock)?;
    let mut text = vec![];
    (&f).take(21).read_to_end(&mut text)?;
    let again = f.metadata()?;
    ensure!(
        (again.dev(), again.ino()) == (st.dev(), st.ino()) && text.len() as u64 == st.len(),
        "lock"
    );
    Ok((st.dev(), st.ino(), st.mtime(), st.mtime_nsec(), text))
}
/// The lock's PID when it holds nothing else: `[1-9][0-9]{0,9}`, an optional NUL, then whitespace.
fn lock_pid(text: &[u8]) -> Option<i32> {
    let n = text.iter().take_while(|b| b.is_ascii_digit()).count();
    let rest = text[n..].strip_prefix(b"\0").unwrap_or(&text[n..]);
    if !(1..=10).contains(&n)
        || text[0] == b'0'
        || !rest.iter().all(|b| b" \t\n\r\x0b\x0c".contains(b))
    {
        return None;
    }
    std::str::from_utf8(&text[..n]).ok()?.parse().ok()
}
/// True when there is no lock,
/// or when nothing can still own it. Any conflict, unreadable value, unknown state or change of
/// the lock keeps it "locked". The lock is never removed here.
fn clear(lock: &Path, host: &dyn Holders) -> Result<bool> {
    match fs::symlink_metadata(lock) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e.into()),
        Ok(_) => (),
    }
    let stale = || -> Result<bool> {
        let first = snap(lock)?;
        let Some(pid) = lock_pid(&first.4) else {
            return Ok(false);
        };
        if host.alive(pid) {
            return Ok(false);
        }
        let ps = host.processes()?;
        let procs: Vec<&str> = ps
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if procs.is_empty()
            || procs.iter().any(|p| {
                let name = p.rsplit('/').next().unwrap_or_default();
                name.starts_with("qemu") || name.starts_with("emulator")
            })
        {
            return Ok(false);
        }
        let adb = host.devices()?;
        let mut rows = adb.lines();
        if !rows
            .next()
            .is_some_and(|r| r.starts_with("List of devices"))
            || rows.any(|r| r.starts_with("emulator-"))
        {
            return Ok(false);
        }
        let (code, out, err) = host.openers(lock.parent().context("lock")?)?;
        if code != Some(1) || !out.trim().is_empty() || !err.trim().is_empty() {
            return Ok(false);
        }
        if ![5598, 5599].into_iter().all(|p| host.free(p)) {
            return Ok(false);
        }
        Ok(!host.alive(pid) && snap(lock)? == first)
    };
    Ok(stale().unwrap_or(false))
}
/// Someone runs 5598 by hand: the mark sits next to the pause mark. Anything but a clear
/// "no such file" (a broken symlink, an unreadable folder) counts as the mark being there.
fn manual(cfg: &Value) -> Result<bool> {
    let mark = path(cfg, "pause")?.with_file_name("sora-5598.manual");
    Ok(!matches!(fs::symlink_metadata(mark),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound))
}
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
    let lock = path(cfg, "avds")?.join(format!("{avd}.avd/hardware-qemu.ini.lock"));
    if !clear(&lock, &Live(cfg))? {
        return Ok("locked".into());
    }
    for port in [5598, 5599] {
        std::net::TcpListener::bind(("127.0.0.1", port))?;
    }
    if manual(cfg)? {
        return Ok("manual".into());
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
    let paused = path(cfg, "pause")?.try_exists()?;
    let eligible = allowed(apply, busy, gb, paused);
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
    if gb >= 16 && !paused && out["android"] == avd && Regex::new("(?i)API ?34")?.is_match(&text) {
        // While sora works, or 5598 is run by hand, only look at 5598: never boot, never alert.
        let start = eligible && !manual(cfg)?;
        out["adb_probe_only"] = json!(!start);
        let mut status =
            adb(cfg, start && t - boot >= 1800).unwrap_or_else(|_| "probe-failed".into());
        if status == "launched" {
            boot = t;
            status = "starting".into()
        }
        if start
            && status != SERIAL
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
#[test]
fn only_a_lock_nothing_can_own_lets_the_avd_boot() {
    use std::os::unix::fs::PermissionsExt;
    struct Script {
        alive: Vec<i32>,
        ps: Option<String>,
        adb: Option<String>,
        lsof: (Option<i32>, String, String),
        busy: Option<u16>,
        during: Option<Box<dyn Fn()>>,
        reborn: bool,
        asked: std::cell::Cell<u32>,
    }
    impl Holders for Script {
        fn alive(&self, pid: i32) -> bool {
            self.asked.set(self.asked.get() + 1);
            self.alive.contains(&pid) || (self.reborn && self.asked.get() > 1)
        }
        fn processes(&self) -> Result<String> {
            self.ps.clone().context("ps failed")
        }
        fn devices(&self) -> Result<String> {
            self.adb.clone().context("adb failed")
        }
        fn openers(&self, _: &Path) -> Result<(Option<i32>, String, String)> {
            if let Some(f) = &self.during {
                f()
            }
            Ok(self.lsof.clone())
        }
        fn free(&self, port: u16) -> bool {
            self.busy != Some(port)
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let avd = tmp.path().join("test_api34.avd");
    fs::create_dir(&avd).unwrap();
    let lock = avd.join("hardware-qemu.ini.lock");
    let l = lock.clone();
    let write = move |s: &[u8]| fs::write(&l, s).unwrap();
    let w = write.clone();
    let line = |s: &str| Some(s.to_string());
    type Setup = Box<dyn Fn(&mut Script)>;
    let cases: Vec<(&str, bool, Setup)> = vec![
        ("古いロック", true, Box::new(|_| ())),
        (
            "古いロック（改行つき）",
            true,
            Box::new(move |_| w(b"77777\0\n")),
        ),
        (
            "ロックなし",
            true,
            Box::new({
                let l = lock.clone();
                move |_| fs::remove_file(&l).unwrap()
            }),
        ),
        (
            "PID 生存",
            false,
            Box::new({
                let w = write.clone();
                move |s| {
                    w(b"4242");
                    s.alive.push(4242)
                }
            }),
        ),
        (
            "PID 権限外（1）",
            false,
            Box::new({
                let w = write.clone();
                move |_| w(b"1")
            }),
        ),
        (
            "空のロック",
            false,
            Box::new({
                let w = write.clone();
                move |_| w(b"")
            }),
        ),
        (
            "PID が数字でない",
            false,
            Box::new({
                let w = write.clone();
                move |_| w(b"abc")
            }),
        ),
        (
            "PID の頭が 0",
            false,
            Box::new({
                let w = write.clone();
                move |_| w(b"077777")
            }),
        ),
        (
            "PID が大きすぎる",
            false,
            Box::new({
                let w = write.clone();
                move |_| w(b"9999999999")
            }),
        ),
        (
            "PID のほかに文字",
            false,
            Box::new({
                let w = write.clone();
                move |_| w(b"77777 x")
            }),
        ),
        (
            "symlink",
            false,
            Box::new({
                let l = lock.clone();
                move |_| {
                    fs::remove_file(&l).unwrap();
                    std::os::unix::fs::symlink("/nonexistent", &l).unwrap()
                }
            }),
        ),
        (
            "フォルダ",
            false,
            Box::new({
                let l = lock.clone();
                move |_| {
                    fs::remove_file(&l).unwrap();
                    fs::create_dir(&l).unwrap()
                }
            }),
        ),
        (
            "読取不能",
            false,
            Box::new({
                let l = lock.clone();
                move |_| fs::set_permissions(&l, fs::Permissions::from_mode(0o000)).unwrap()
            }),
        ),
        (
            "qemu 稼働",
            false,
            Box::new(move |s| s.ps = line("/x/qemu-system-aarch64-headless\n")),
        ),
        (
            "emulator 稼働",
            false,
            Box::new(move |s| s.ps = line("/x/emulator/emulator\n")),
        ),
        ("ps 空", false, Box::new(move |s| s.ps = line(""))),
        ("ps 失敗", false, Box::new(|s| s.ps = None)),
        (
            "adb 別ポート",
            false,
            Box::new(move |s| s.adb = line("List of devices attached\nemulator-5574\tdevice\n")),
        ),
        (
            "adb 別ポート offline",
            false,
            Box::new(move |s| s.adb = line("List of devices attached\nemulator-5574\toffline\n")),
        ),
        (
            "adb 出力不明",
            false,
            Box::new(move |s| s.adb = line("x\n")),
        ),
        ("adb 失敗", false, Box::new(|s| s.adb = None)),
        (
            "保持者あり",
            false,
            Box::new(|s| s.lsof = (Some(0), "123\n".into(), String::new())),
        ),
        (
            "lsof 警告",
            false,
            Box::new(|s| s.lsof = (Some(1), String::new(), "denied".into())),
        ),
        (
            "lsof 異常終了",
            false,
            Box::new(|s| s.lsof = (None, String::new(), String::new())),
        ),
        ("5598 使用中", false, Box::new(|s| s.busy = Some(5598))),
        ("5599 使用中", false, Box::new(|s| s.busy = Some(5599))),
        (
            "途中でロック変化",
            false,
            Box::new({
                let w = write.clone();
                move |s| {
                    let w = w.clone();
                    s.during = Some(Box::new(move || w(b"77777 ")))
                }
            }),
        ),
        (
            "途中でロック消滅",
            false,
            Box::new({
                let l = lock.clone();
                move |s| {
                    let l = l.clone();
                    s.during = Some(Box::new(move || fs::remove_file(&l).unwrap()))
                }
            }),
        ),
        ("途中で PID が現れる", false, Box::new(|s| s.reborn = true)),
    ];
    for (name, want, setup) in cases {
        let gone = |p: &Path| match fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => fs::remove_dir(p).unwrap(),
            Ok(_) => fs::remove_file(p).unwrap(),
            Err(_) => (),
        };
        gone(&lock);
        write(b"77777\0");
        let mut s = Script {
            alive: vec![std::process::id() as i32, 1],
            ps: line("/sbin/launchd\n/usr/bin/foo\n"),
            adb: line("List of devices attached\n43081X\tdevice\n"),
            lsof: (Some(1), String::new(), String::new()),
            busy: None,
            during: None,
            reborn: false,
            asked: Default::default(),
        };
        setup(&mut s);
        let hooked = s.during.is_some();
        let before = (fs::symlink_metadata(&lock).is_ok(), fs::read(&lock).ok());
        assert_eq!(clear(&lock, &s).unwrap(), want, "{name}");
        if !hooked {
            let after = (fs::symlink_metadata(&lock).is_ok(), fs::read(&lock).ok());
            assert_eq!(before, after, "{name}: the lock was touched");
        }
        let _ = fs::set_permissions(&lock, fs::Permissions::from_mode(0o600));
    }
}
#[test]
fn a_pid_is_gone_only_when_the_host_says_so() {
    let live = Live(&Value::Null);
    assert!(live.alive(std::process::id() as i32));
    assert!(live.alive(1), "pid 1 exists even when it is not ours");
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id() as i32;
    child.wait().unwrap();
    assert!(!live.alive(pid));
}
