//! Tests for v1 `core/tasks/board/housekeeping.py` parity.
use crate::rt::board::housekeeping::cleanup_taskboard_stale_artifacts;
use crate::rt::board::tests_support::{fixture, submit};
use anyhow::Result;
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::time::{Duration, SystemTime};

fn set_old_mtime(path: &std::path::Path, secs: u64) -> Result<()> {
    File::open(path)?.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))?;
    Ok(())
}

#[test]
fn housekeeping_skips_when_animas_dir_missing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let result = cleanup_taskboard_stale_artifacts(tmp.path(), 1, 2, 3);
    assert_eq!(result.len(), 1);
    assert_eq!(result["skipped"], json!(true));
    Ok(())
}

#[test]
fn housekeeping_cleans_stale_background_and_current_state_like_v1() -> Result<()> {
    let f = fixture()?;
    let root = &f.root;
    let today = chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();

    // alpha has an old current_state but an active canonical task, so it is kept.
    submit(&f.board, "alpha", "active-task")?;
    let alpha_state = root.join("animas/alpha/state");
    fs::create_dir_all(&alpha_state)?;
    fs::write(alpha_state.join("current_state.md"), "working on active\n")?;
    set_old_mtime(&alpha_state.join("current_state.md"), 1)?;

    // alpha's background task markers: one stale running, three non-stale/invalid.
    let bg = alpha_state.join("background_tasks");
    fs::create_dir_all(&bg)?;
    fs::write(
        bg.join("stale.json"),
        r#"{"status":"running","created_at":1}"#,
    )?;
    fs::write(
        bg.join("fresh.json"),
        r#"{"status":"running","created_at":4102444800.0}"#,
    )?;
    fs::write(bg.join("done.json"), r#"{"status":"done","created_at":1}"#)?;
    fs::write(
        bg.join("bad.json"),
        r#"{"status":"running","created_at":"not-a-number"}"#,
    )?;
    fs::write(bg.join("invalid.json"), "not json")?;
    fs::write(bg.join("array.json"), "[]")?;

    // beta has stale non-idle current_state and no active task -> archived.
    let beta_state = root.join("animas/beta/state");
    fs::create_dir_all(&beta_state)?;
    fs::write(beta_state.join("current_state.md"), "working notes\n")?;
    set_old_mtime(&beta_state.join("current_state.md"), 1)?;
    let beta_episodes = root.join("animas/beta/episodes");
    fs::create_dir_all(&beta_episodes)?;
    let episode_path = beta_episodes.join(format!("{today}.md"));
    fs::write(&episode_path, format!("# {today}\n\nold entry\n"))?;

    // gamma has stale idle state -> skipped_idle; delta has fresh state -> ignored.
    let gamma_state = root.join("animas/gamma/state");
    fs::create_dir_all(&gamma_state)?;
    fs::write(gamma_state.join("current_state.md"), "status: idle\n")?;
    set_old_mtime(&gamma_state.join("current_state.md"), 1)?;
    let delta_state = root.join("animas/delta/state");
    fs::create_dir_all(&delta_state)?;
    fs::write(delta_state.join("current_state.md"), "fresh notes\n")?;

    let result = cleanup_taskboard_stale_artifacts(root, 1, 2, 3);
    assert_eq!(
        result,
        serde_json::Map::from_iter([
            ("background_running_deleted".to_string(), json!(1)),
            ("background_errors".to_string(), json!(0)),
            ("current_state_archived".to_string(), json!(1)),
            ("current_state_active_visible".to_string(), json!(1)),
            ("current_state_skipped_idle".to_string(), json!(1)),
            ("current_state_changed".to_string(), json!(0)),
            ("current_state_errors".to_string(), json!(0)),
        ])
    );
    assert!(!bg.join("stale.json").exists());
    assert!(bg.join("fresh.json").exists());
    assert!(bg.join("done.json").exists());
    assert!(bg.join("bad.json").exists());
    assert!(bg.join("invalid.json").exists());
    assert!(bg.join("array.json").exists());
    assert_eq!(
        fs::read_to_string(alpha_state.join("current_state.md"))?,
        "working on active\n"
    );
    assert_eq!(
        fs::read_to_string(beta_state.join("current_state.md"))?,
        "status: idle\n"
    );
    assert_eq!(
        fs::read_to_string(&episode_path)?,
        format!(
            "# {today}\n\nold entry\n\n## Working notes archived by TaskBoard housekeeping\n\nworking notes\n"
        )
    );
    assert!(beta_episodes.join(format!("{today}.md.lock")).exists());
    assert!(beta_state.join(".current_state.lock").exists());
    assert_eq!(
        fs::read_to_string(gamma_state.join("current_state.md"))?,
        "status: idle\n"
    );
    assert_eq!(
        fs::read_to_string(delta_state.join("current_state.md"))?,
        "fresh notes\n"
    );

    // beta now has idle state and is skipped on a second run; no new episode entry.
    let second = cleanup_taskboard_stale_artifacts(root, 1, 2, 3);
    assert_eq!(second["current_state_archived"], json!(0));
    assert_eq!(second["current_state_skipped_idle"], json!(1));
    assert_eq!(second["background_running_deleted"], json!(0));
    assert_eq!(
        fs::read_to_string(&episode_path)?,
        format!(
            "# {today}\n\nold entry\n\n## Working notes archived by TaskBoard housekeeping\n\nworking notes\n"
        )
    );
    Ok(())
}

#[test]
fn housekeeping_missing_db_archives_and_empty_state_is_idle() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let state = root.join("animas/no-db/state");
    fs::create_dir_all(&state)?;
    fs::write(state.join("current_state.md"), "notes\n")?;
    set_old_mtime(&state.join("current_state.md"), 1)?;
    // Missing task DB reads as no active tasks in v1, so the stale state is archived.
    let result = cleanup_taskboard_stale_artifacts(root, 1, 1, 1);
    assert_eq!(result["current_state_active_visible"], json!(0));
    assert_eq!(result["current_state_archived"], json!(1));
    assert_eq!(
        fs::read_to_string(state.join("current_state.md"))?,
        "status: idle\n"
    );

    // A blank state file is skipped as idle regardless of DB.
    fs::write(state.join("current_state.md"), " \n\t\n")?;
    set_old_mtime(&state.join("current_state.md"), 1)?;
    let result = cleanup_taskboard_stale_artifacts(root, 1, 1, 1);
    assert_eq!(result["current_state_skipped_idle"], json!(1));
    assert_eq!(
        fs::read_to_string(state.join("current_state.md"))?,
        " \n\t\n"
    );

    // A writable DB with no active task allows archiving while holding locks.
    fs::create_dir_all(root.join("shared"))?;
    let board = crate::rt::board::store::Board::open(root.to_path_buf().as_path())?;
    assert!(board.database_path().exists());
    fs::write(state.join("current_state.md"), "archive me\n")?;
    set_old_mtime(&state.join("current_state.md"), 1)?;
    let result = cleanup_taskboard_stale_artifacts(root, 1, 1, 1);
    assert_eq!(result["current_state_archived"], json!(1));
    assert_eq!(
        fs::read_to_string(state.join("current_state.md"))?,
        "status: idle\n"
    );
    Ok(())
}

#[test]
fn housekeeping_changed_state_during_lock_acquire_is_counted() -> Result<()> {
    let f = fixture()?;
    let root = &f.root;
    let state_dir = root.join("animas/alpha/state");
    fs::create_dir_all(&state_dir)?;
    let state_path = state_dir.join("current_state.md");
    fs::write(&state_path, "notes\n")?;
    set_old_mtime(&state_path, 1)?;

    // Hold the v1 state lock so the cleanup observes mtime then waits.
    let lock_path = state_dir.join(".current_state.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(&lock_path)?;
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
    assert_eq!(rc, 0);

    let root_clone = root.clone();
    let handle =
        std::thread::spawn(move || cleanup_taskboard_stale_artifacts(&root_clone, 1, 1, 1));
    std::thread::sleep(Duration::from_millis(100));
    fs::write(&state_path, "changed while waiting\n")?;
    // Give it a different stale mtime so only the mtime mismatch path fires.
    set_old_mtime(&state_path, 2)?;
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN) };
    assert_eq!(rc, 0);
    drop(lock_file);
    let result = handle
        .join()
        .map_err(|_| anyhow::anyhow!("housekeeping thread panicked"))?;
    assert_eq!(result["current_state_changed"], json!(1));
    assert_eq!(result["current_state_archived"], json!(0));
    assert_eq!(fs::read_to_string(&state_path)?, "changed while waiting\n");
    Ok(())
}
