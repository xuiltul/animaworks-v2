// This job never accepts a path from the caller. Only the immediate children
// of the designated scratch directory are candidates, never the root itself.
use super::*;
use std::time::{Duration, SystemTime};
const TTL: Duration = Duration::from_secs(8 * 86400); // find -mtime +7
fn owned(m: &fs::Metadata, dev: u64) -> bool {
    m.dev() == dev && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0
}
fn eligible(path: &Path, dev: u64, now: SystemTime, depth: usize) -> Result<bool> {
    let m = path.symlink_metadata()?;
    if depth > 64
        || !owned(&m, dev)
        || !now
            .duration_since(m.modified()?)
            .is_ok_and(|age| age >= TTL)
    {
        return Ok(false);
    }
    if m.is_file() {
        return Ok(depth > 0 && m.nlink() == 1);
    }
    if !m.is_dir() {
        return Ok(false);
    }
    for child in fs::read_dir(path)? {
        if !eligible(&child?.path(), dev, now, depth + 1)? {
            return Ok(false);
        }
    }
    Ok(true)
}
fn sweep(root: &Path, now: SystemTime, apply: bool) -> Result<(usize, usize)> {
    let meta = match root.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        m => m?,
    };
    let dev = root.parent().context("parent")?.metadata()?.dev();
    ensure!(meta.is_dir() && owned(&meta, dev), "unsafe review root");
    let lock = fs::File::open(root)?;
    lock.try_lock()?;
    let mut count = 0;
    let mut kept = 0;
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        let m = path.symlink_metadata()?;
        if !m.is_dir() || !eligible(&path, dev, now, 0)? {
            kept += 1;
            continue;
        }
        if apply {
            ensure!(
                root.symlink_metadata()?.ino() == meta.ino()
                    && path.symlink_metadata()?.ino() == m.ino()
                    && eligible(&path, dev, now, 0)?,
                "review changed"
            );
            fs::remove_dir_all(&path)?;
            ensure!(!path.try_exists()?, "removal unconfirmed");
        }
        count += 1;
    }
    Ok((count, kept))
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    let apply = args == ["--apply"];
    ensure!(apply || args == ["--dry-run"], "explicit mode required");
    ensure!(cfg == &json!({"days":7}), "fixed review policy");
    let (n, k) = sweep(Path::new("/tmp/pr-review"), SystemTime::now(), apply)?;
    println!(
        "REVIEW_TTL {}={n} retained={k}",
        if apply { "removed" } else { "candidates" }
    );
    Ok(())
}
#[test]
fn only_stale_owned_subtrees() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("reviews");
    let now = SystemTime::now();
    let old = now - TTL - Duration::from_secs(60);
    assert_eq!(sweep(&root, now, true)?, (0, 0));
    fs::create_dir(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let child = root.join("old");
    fs::create_dir(&child)?;
    fs::set_permissions(&child, fs::Permissions::from_mode(0o700))?;
    let data = child.join("file");
    fs::write(&data, b"example")?;
    fs::set_permissions(&data, fs::Permissions::from_mode(0o600))?;
    fs::File::open(&child)?.set_modified(old)?;
    assert_eq!(sweep(&root, now, true)?, (0, 1));
    fs::File::open(&data)?.set_modified(old)?;
    symlink(tmp.path(), root.join("link"))?;
    fs::File::open(&root)?.set_modified(old)?;
    assert_eq!(sweep(&root, now, false)?, (1, 1));
    assert!(data.exists());
    assert_eq!(sweep(&root, now, true)?, (1, 1));
    assert!(root.is_dir() && root.join("link").is_symlink() && !child.exists());
    assert!(sweep(&root.join("link"), now, true).is_err());
    Ok(())
}
