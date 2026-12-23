//! v1 system scheduler markers (`server/supervisor/_mgr_scheduler.py:27-56`).
//!
//! Markers live in `DATA/run/` and contain a Python `datetime.isoformat()`
//! timestamp with no trailing newline. Keeping the file names and format makes
//! Rust and v1 able to read each other's markers during rollback.

use crate::rt::state::{format_iso, now_local, parse_iso_aware};
use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset};
use std::fs;
use std::path::{Path, PathBuf};

/// `_MARKER_DIR_NAME` (`_mgr_scheduler.py:27`).
pub const MARKER_DIR_NAME: &str = "run";
/// Marker written by housekeeping / catch-up (`_mgr_scheduler.py:393,413`).
pub const LAST_HOUSEKEEPING_MARKER: &str = "last_housekeeping";

/// Path of the marker directory (`_marker_dir`, creating nothing).
pub fn marker_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(MARKER_DIR_NAME)
}

/// Path of a marker file under `DATA/run/`.
pub fn marker_path(data_dir: &Path, marker_name: &str) -> PathBuf {
    marker_dir(data_dir).join(marker_name)
}

/// Create the marker directory like v1 `_marker_dir` and return its path.
pub fn ensure_marker_dir(data_dir: &Path) -> Result<PathBuf> {
    let dir = marker_dir(data_dir);
    fs::create_dir_all(&dir).with_context(|| format!("create marker dir {}", dir.display()))?;
    Ok(dir)
}

/// Port of `_read_marker`: read ISO-8601 timestamp, returning `None` on any
/// missing/unparseable marker.
pub fn read_marker(marker_path: &Path) -> Option<DateTime<FixedOffset>> {
    let raw = fs::read_to_string(marker_path).ok()?;
    parse_iso_aware(raw.trim())
}

/// Port of `_write_marker`: write `ts.isoformat()` (no trailing newline).
/// Creates the parent directory so callers do not have to use `_marker_dir`.
pub fn write_marker(marker_path: &Path, ts: Option<DateTime<FixedOffset>>) -> Result<()> {
    let ts = ts.unwrap_or_else(now_local);
    if let Some(parent) = marker_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create marker dir {}", parent.display()))?;
    }
    fs::write(marker_path, format_iso(&ts))
        .with_context(|| format!("write marker {}", marker_path.display()))
}

/// Port of `mark_job_done` with an injected timestamp, off the async loop.
pub async fn mark_job_done_at(
    data_dir: &Path,
    marker_name: &str,
    ts: Option<DateTime<FixedOffset>>,
) -> Result<()> {
    let path = marker_path(data_dir, marker_name);
    tokio::task::spawn_blocking(move || write_marker(&path, ts))
        .await
        .context("marker write task failed")?
}

/// Port of `_mark_job_done`: record completion time without touching the disk
/// on the async loop.
pub async fn mark_job_done(data_dir: &Path, marker_name: &str) -> Result<()> {
    mark_job_done_at(data_dir, marker_name, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::state::parse_iso_aware;
    use serde_json::Value;
    use std::path::PathBuf;

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("rt")
            .join("system")
    }

    fn fixed_timestamp() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456+09:00").expect("fixed timestamp")
    }

    #[test]
    fn marker_round_trip_with_v1_written_file() {
        let root = fixture_root();
        let v1_marker = root.join("data").join("run").join("last_housekeeping");
        let markers_json = root.join("expected").join("markers.json");
        let expected_text = fs::read_to_string(&markers_json).expect("read markers golden");
        let expected: Value = serde_json::from_str(&expected_text).expect("parse markers golden");
        let expected_iso = expected["last_housekeeping"].as_str().expect("iso string");
        let raw_fixture = fs::read_to_string(&v1_marker).expect("read v1 marker");
        assert_eq!(raw_fixture, expected_iso);
        assert_eq!(expected["marker_text"].as_str().unwrap(), raw_fixture);

        let parsed = read_marker(&v1_marker).expect("parse v1 marker");
        assert_eq!(parsed, parse_iso_aware(expected_iso).unwrap());
        assert_eq!(parsed, fixed_timestamp());
        assert_eq!(format_iso(&parsed), raw_fixture);
    }

    #[test]
    fn marker_paths_and_invalid_markers() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(marker_dir(dir.path()), dir.path().join(MARKER_DIR_NAME));
        assert_eq!(
            marker_path(dir.path(), LAST_HOUSEKEEPING_MARKER),
            dir.path().join(MARKER_DIR_NAME).join("last_housekeeping")
        );
        let created = ensure_marker_dir(dir.path()).unwrap();
        assert_eq!(created, marker_dir(dir.path()));
        assert!(created.is_dir());
        let missing = marker_path(dir.path(), LAST_HOUSEKEEPING_MARKER);
        assert!(read_marker(&missing).is_none());

        let invalid = dir.path().join("run").join("invalid");
        fs::create_dir_all(invalid.parent().unwrap()).unwrap();
        fs::write(&invalid, "not-a-timestamp").unwrap();
        assert!(read_marker(&invalid).is_none());

        let trimmed = dir.path().join("run").join("trimmed");
        fs::write(&trimmed, "  2026-01-02T03:04:05+09:00\n").unwrap();
        assert_eq!(
            read_marker(&trimmed),
            Some(DateTime::parse_from_rfc3339("2026-01-02T03:04:05+09:00").unwrap())
        );
    }

    #[test]
    fn write_marker_matches_v1_bytes_and_creates_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = marker_path(dir.path(), LAST_HOUSEKEEPING_MARKER);
        write_marker(&path, Some(fixed_timestamp())).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        let fixture = fs::read_to_string(
            fixture_root()
                .join("data")
                .join("run")
                .join("last_housekeeping"),
        )
        .unwrap();
        assert_eq!(written, fixture);
        assert_eq!(read_marker(&path), Some(fixed_timestamp()));
    }

    #[tokio::test]
    async fn mark_job_done_creates_marker_dir_and_uses_injected_ts() {
        let dir = tempfile::tempdir().unwrap();
        mark_job_done_at(
            dir.path(),
            LAST_HOUSEKEEPING_MARKER,
            Some(fixed_timestamp()),
        )
        .await
        .unwrap();
        let path = marker_path(dir.path(), LAST_HOUSEKEEPING_MARKER);
        assert!(path.is_file());
        assert_eq!(read_marker(&path), Some(fixed_timestamp()));

        let other = tempfile::tempdir().unwrap();
        mark_job_done(other.path(), "other_job").await.unwrap();
        let other_path = marker_path(other.path(), "other_job");
        let parsed = read_marker(&other_path).expect("current marker parses");
        assert!(parsed.offset().local_minus_utc() == 9 * 3600);
    }

    #[test]
    fn v1_read_marker_parses_rust_written_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = marker_path(dir.path(), LAST_HOUSEKEEPING_MARKER);
        write_marker(&path, Some(fixed_timestamp())).unwrap();
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("scripts")
            .join("golden")
            .join("system_markers.py");
        let v1_root = std::env::var("ANIMAWORKS_V1_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/Users/user/dev/animaworks"));
        let python = v1_root.join(".venv").join("bin").join("python");
        assert!(
            python.is_file(),
            "v1 venv python not found at {}",
            python.display()
        );
        let output = std::process::Command::new(&python)
            .arg(&script)
            .arg("verify-marker")
            .arg(&path)
            .current_dir(&v1_root)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run v1 marker verifier");
        assert!(
            output.status.success(),
            "v1 verifier failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let verified = String::from_utf8(output.stdout).unwrap();
        let verified = verified.trim();
        assert_eq!(verified, fixed_timestamp().to_rfc3339());
        assert_eq!(verified, fs::read_to_string(&path).unwrap());
    }
}
