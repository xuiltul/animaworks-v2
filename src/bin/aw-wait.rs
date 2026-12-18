// Local caller only. This launcher is deliberately outside the cron tool registry.
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::OsString,
    fs,
    io::Write,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn owned_dir(path: &Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
        "unsafe job directory"
    );
    Ok(())
}

fn root(exe: &Path) -> Result<PathBuf> {
    let run = exe.parent().context("installation directory")?;
    ensure!(
        run.ends_with("run"),
        "install under the agent's run directory"
    );
    let home = run.parent().context("agent directory")?;
    owned_dir(home)?;
    let mut p = home.to_owned();
    for name in ["state", "jobs"] {
        p.push(name);
        if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&p) {
            ensure!(
                e.kind() == std::io::ErrorKind::AlreadyExists,
                "cannot create job directory"
            );
        }
        owned_dir(&p)?;
    }
    Ok(p)
}

fn worker(dir: &Path, argv: &[OsString]) -> Result<()> {
    owned_dir(dir)?;
    let tmp = dir.join("tmp");
    let mut marker = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let status = Command::new(&argv[0]).args(&argv[1..]).status();
    let code = match status {
        Ok(s) => s
            .code()
            .unwrap_or_else(|| 128 + s.signal().unwrap_or_default()),
        Err(e) => {
            eprintln!("command could not start: {e}");
            if e.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            }
        }
    };
    writeln!(marker, "{code}")?;
    marker.sync_all()?;
    fs::rename(tmp, dir.join("exit"))?;
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    ensure!(!args.is_empty(), "usage: aw-wait COMMAND [ARG ...]");
    let exe = env::current_exe()?;
    let base = root(&exe)?;
    if args[0] == "--worker" {
        ensure!(args.len() >= 3, "missing command");
        let id = args[1].to_str().context("job id")?;
        ensure!(
            id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid job id"
        );
        let dir = base.join(id);
        ensure!(!dir.join("exit").try_exists()?, "job already finished");
        return worker(&dir, &args[2..]);
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let dir = base.join(&id);
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let log = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join("output"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("--worker")
        .arg(&id)
        .args(args)
        .stdin(Stdio::null())
        .stderr(log.try_clone()?)
        .stdout(log);
    // SAFETY: setsid is async-signal-safe. No allocation in the child hook.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let _detached = cmd.spawn()?;
    let until = chrono::Utc::now() + chrono::Duration::hours(6);
    println!(
        "{}",
        serde_json::json!({"kind":"external","ref":format!("job:{id}"),"until":until.to_rfc3339_opts(chrono::SecondsFormat::Micros,false)})
    );
    Ok(())
}
