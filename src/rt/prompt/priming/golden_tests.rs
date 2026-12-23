//! Golden tests comparing Rust priming output with v1-generated fixtures.

use chrono::{DateTime, Duration, FixedOffset};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration as StdDuration, UNIX_EPOCH};

use crate::rt::prompt::priming::event_context;

const TRIGGERS: &[&str] = &[
    "",
    "chat",
    "message:yuki",
    "inbox:boss",
    "heartbeat",
    "cron:daily",
    "cron:daily-report",
    "task:t1",
];

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rt")
        .join("priming")
}

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}

fn set_mtime(path: &Path, fixed: DateTime<FixedOffset>, offset_hours: i64) {
    let ts = fixed - Duration::hours(offset_hours);
    let secs = ts.timestamp();
    let system = UNIX_EPOCH + StdDuration::from_secs(secs as u64);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(system).unwrap();
}

#[test]
fn priming_output_matches_v1_golden() {
    let root = fixture_root();
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    copy_tree(&root.join("data"), &data);
    // `*.sqlite3` is gitignored, so the fixture keeps the v1 task board as a SQL dump.
    let board = data.join("shared").join("taskboard.sqlite3");
    let _ = fs::remove_file(&board);
    let dump = fs::read_to_string(data.join("shared").join("taskboard.sql")).unwrap();
    rusqlite::Connection::open(&board)
        .and_then(|conn| conn.execute_batch(&dump))
        .expect("rebuild task board from dump");
    let canonical_data = fs::canonicalize(&data).unwrap();

    let fixed = DateTime::parse_from_rfc3339("2026-01-02T12:00:00+09:00").unwrap();
    for anima_name in ["mika", "sora"] {
        let results = canonical_data
            .join("animas")
            .join(anima_name)
            .join("state")
            .join("task_results");
        set_mtime(
            &results.join(format!("{anima_name}_fresh_top.md")),
            fixed,
            1,
        );
        set_mtime(
            &results.join(format!("{anima_name}_stale_top.md")),
            fixed,
            30,
        );
        let task_id = if anima_name == "mika" {
            "task_mika_done"
        } else {
            "task_sora_done"
        };
        let token = if anima_name == "mika" {
            "tok_mika"
        } else {
            "tok_sora"
        };
        set_mtime(&results.join(task_id).join(format!("{token}.md")), fixed, 2);
    }

    let data_prefix = canonical_data.to_string_lossy().into_owned();
    for anima_name in ["mika", "sora"] {
        let anima_dir = canonical_data.join("animas").join(anima_name);
        for trigger in TRIGGERS {
            let sender = trigger.strip_prefix("message:").unwrap_or("human");
            let actual = event_context(
                &canonical_data,
                &anima_dir,
                trigger,
                "a message from the trigger",
                fixed,
            )
            .unwrap()
            .replace(&data_prefix, "<DATA>");
            let safe_trigger = trigger.replace(':', "_");
            let golden_path = root
                .join("golden")
                .join(format!("{anima_name}__{safe_trigger}.txt"));
            let golden = fs::read_to_string(&golden_path).unwrap_or_else(|e| {
                panic!("read {}: {e}", golden_path.display());
            });
            assert_eq!(
                actual, golden,
                "priming mismatch for anima={anima_name} trigger={trigger:?} sender={sender}"
            );
        }
    }
}
