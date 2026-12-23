//! Real `bridge claim/exec/finish` CLI check on synthetic temp DATA.

use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_animaworks-v2");

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Result<Self> {
        let path = env::temp_dir().join(format!(
            "awcc{}",
            &Uuid::new_v4().simple().to_string()[..14]
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn real_bridge_claim_exec_finish_on_synthetic_data() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().join("data");
    let profile = root.join("animas/test");
    fs::create_dir_all(&profile)?;
    fs::write(profile.join("status.json"), r#"{"model":"test"}"#)?;
    let command = "printf RECEIPT";
    let cron = format!("## smoke\nschedule: * * * * *\ntype: command\ncommand: {command}");
    fs::write(profile.join("cron.md"), cron)?;
    let root = fs::canonicalize(root)?;
    let root_arg = root.to_str().context("root path")?;

    let plan = Command::new(BIN)
        .args(["bridge", "plan", root_arg])
        .output()?;
    assert!(
        plan.status.success(),
        "bridge plan failed: {}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let plan: Value = serde_json::from_slice(&plan.stdout)?;
    let jobs = plan.as_array().context("plan array")?;
    assert_eq!(jobs.len(), 1);
    let digest = jobs[0]["digest"].as_str().context("job digest")?;

    let run_dir = root.join("run/cron-v2");
    fs::create_dir_all(&run_dir)?;
    fs::write(run_dir.join("approved"), format!("{digest}\n"))?;

    let payload = json!({
        "name": "smoke",
        "type": "command",
        "schedule": "* * * * *",
        "command": command,
    })
    .to_string();
    // Avoid crossing a minute boundary while the claim validates the schedule.
    let second = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() % 60;
    if second >= 57 {
        std::thread::sleep(Duration::from_secs(60 - second));
    }

    let claim = Command::new(BIN)
        .args(["bridge", "claim", root_arg, "test"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut claim = claim;
    claim
        .stdin
        .as_mut()
        .context("claim stdin")?
        .write_all(payload.as_bytes())?;
    claim.stdin.take();
    let out = claim.wait_with_output()?;
    assert!(
        out.status.success(),
        "claim failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let claim_id = String::from_utf8(out.stdout)?.trim().to_string();
    assert_eq!(claim_id.len(), 32);
    assert!(claim_id.chars().all(|c| c.is_ascii_alphanumeric()));

    let duplicate = Command::new(BIN)
        .args(["bridge", "claim", root_arg, "test"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut duplicate = duplicate;
    duplicate
        .stdin
        .as_mut()
        .context("duplicate stdin")?
        .write_all(payload.as_bytes())?;
    duplicate.stdin.take();
    let dup_out = duplicate.wait_with_output()?;
    assert!(dup_out.status.success());
    assert_eq!(String::from_utf8(dup_out.stdout)?.trim(), "duplicate");

    let exec = Command::new(BIN)
        .args(["bridge", "exec", root_arg, "test", &claim_id])
        .output()?;
    assert!(
        exec.status.success(),
        "exec failed: {}",
        String::from_utf8_lossy(&exec.stderr)
    );
    assert_eq!(exec.stdout, b"RECEIPT");

    let finish = Command::new(BIN)
        .args(["bridge", "finish", root_arg, &claim_id, "done"])
        .output()?;
    assert!(
        finish.status.success(),
        "finish failed: {}",
        String::from_utf8_lossy(&finish.stderr)
    );
    Ok(())
}
