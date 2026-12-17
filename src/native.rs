// An operator can replace a legacy command without rewriting cron.md or
// changing the dispatch key shared by the two schedulers.
use crate::{
    commands,
    data::{Job, Profile},
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    process::Command,
};

fn private(path: &Path, max: u64) -> Result<Vec<u8>> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file()
            && m.mode() & 0o077 == 0
            && m.uid() == unsafe { libc::geteuid() }
            && m.len() <= max,
        "invalid native file"
    );
    let mut bytes = vec![];
    f.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= max, "oversized native file");
    Ok(bytes)
}

fn resolve(dir: &Path, id: &str) -> Result<Option<(String, String)>> {
    let allow = dir.join("native.allow");
    let file = dir.join("native").join(format!("{id}.json"));
    let mut selected = None;
    if allow.try_exists()? {
        ensure!(allow.canonicalize()? == allow, "unsafe native list");
        let list = String::from_utf8(private(&allow, 1 << 20)?)?;
        for line in list.lines().filter(|s| !s.trim().is_empty()) {
            let (digest, pin) = line.split_once(' ').context("invalid native approval")?;
            ensure!(
                [digest, pin]
                    .iter()
                    .all(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit())),
                "invalid native approval"
            );
            if digest == id {
                ensure!(
                    selected.replace(pin.to_owned()).is_none(),
                    "duplicate approval"
                )
            }
        }
    }
    let Some(pin) = selected else {
        ensure!(
            !dir.join("native-only").try_exists()? && !file.is_symlink() && !file.try_exists()?,
            "missing native approval"
        );
        return Ok(None);
    };
    ensure!(file.canonicalize()? == file, "unsafe native job");
    let bytes = private(&file, 1 << 20)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == pin,
        "native job changed"
    );
    let v: serde_json::Value = serde_json::from_slice(&bytes)?;
    ensure!(
        v["digest"] == id
            && v["config"].is_object()
            && v["config"].get("fixture").is_none()
            && v["config"].get("as_of").is_none()
            && v["args"]
                .as_array()
                .is_some_and(|a| a.iter().all(|x| x.is_string())),
        "invalid native job"
    );
    let tool = v["tool"].as_str().context("tool")?;
    ensure!(crate::data::valid(tool), "invalid tool name");
    Ok(Some((pin, tool.into())))
}

pub fn command(root: &Path, p: &Profile, j: &Job) -> Result<Option<Command>> {
    let dir = root.join("run/cron-v2");
    let id = commands::digest(&p.name, j);
    let Some((pin, tool)) = resolve(&dir, &id)? else {
        return Ok(None);
    };
    crate::policy::command(p, &format!("aw-job {tool}"))?;
    let bin = std::env::current_exe()?.with_file_name("aw-job");
    let m = bin.symlink_metadata()?;
    ensure!(
        m.is_file()
            && m.mode() & 0o022 == 0
            && (m.uid() == 0 || m.uid() == unsafe { libc::geteuid() }),
        "unsafe tool executable"
    );
    let mut cmd = Command::new(bin);
    cmd.arg("--bound")
        .arg(dir.join("native").join(format!("{id}.json")))
        .arg(pin);
    Ok(Some(cmd))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn approval_is_bound_to_exact_job_and_config() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().canonicalize()?;
        let id = "a".repeat(64);
        let f = dir.join(format!("native/{id}.json"));
        assert!(resolve(&dir, &id)?.is_none());
        fs::create_dir(dir.join("native"))?;
        let data =
            serde_json::json!({"digest":id,"config":{},"tool":"freshness","args":[]}).to_string();
        let put = |path: &Path, text: &str| -> Result<()> {
            use std::io::Write;
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)?
                .write_all(text.as_bytes())?;
            Ok(())
        };
        put(&f, &data)?;
        assert!(resolve(&dir, &id).is_err());
        put(
            &dir.join("native.allow"),
            &format!("{id} {:x}", Sha256::digest(&data)),
        )?;
        assert_eq!(resolve(&dir, &id)?.unwrap().1, "freshness");
        put(&f, "{}")?;
        assert!(resolve(&dir, &id).is_err());
        fs::remove_file(f)?;
        assert!(resolve(&dir, &id).is_err());
        put(&dir.join("native-only"), "")?;
        assert!(resolve(&dir, &"b".repeat(64)).is_err());
        Ok(())
    }
}
