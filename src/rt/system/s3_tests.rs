//! S3 golden and behavioral tests: orphans, permissions integrity, activity
//! log rotation, initiative evaluation, and the scheduler wiring. All cases
//! operate on temporary DATA trees.

use super::initiatives::{
    GithubStateLookup, MAX_GITHUB_LOOKUPS, evaluate_initiatives, gh_issue_state, github_links,
    iter_enabled_animas, verdict_from_github_states,
};
use super::{Jobs, activity_rotation, orphans, permissions};
use crate::rt::state;
use chrono::{DateTime, FixedOffset, NaiveDate};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::cmp::Reverse;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration as StdDuration, UNIX_EPOCH};

#[derive(Debug, Deserialize)]
struct Spec {
    fixed_clock_local: String,
    fixed_epoch: f64,
    archive_timestamp: String,
    gh_filter: String,
    cases: Vec<SpecCase>,
}

#[derive(Debug, Deserialize)]
struct SpecCase {
    name: String,
    kind: String,
    setup: Setup,
    age_threshold_s: Option<f64>,
    permissions_action: Option<String>,
    edit_content: Option<String>,
    rotation: Option<RotationSpec>,
    fake_gh_script: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Setup {
    dirs: Vec<DirSpec>,
    files: Vec<FileSpec>,
}

#[derive(Debug, Deserialize)]
struct DirSpec {
    path: String,
    mtime_offset: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct FileSpec {
    path: String,
    content: String,
    mtime_offset: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RotationSpec {
    mode: String,
    max_size_mb: i64,
    max_file_size_mb: i64,
    max_age_days: i64,
}

#[derive(Debug, Deserialize)]
struct ExpectedFile {
    cases: Vec<ExpectedCase>,
}

#[derive(Debug, Deserialize)]
struct ExpectedCase {
    name: String,
    returns: Value,
    gh_calls: Vec<String>,
    snapshot: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
struct SnapshotEntry {
    kind: String,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
}

struct EnvVarGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: OsString) -> Self {
        let previous = env::var_os(key);
        // SAFETY: tests that mutate process environment hold TEST_ENV_LOCK.
        unsafe {
            env::set_var(key, value);
        }
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        // SAFETY: the guard is dropped while the same TEST_ENV_LOCK is held.
        unsafe {
            match self.previous.take() {
                Some(value) => env::set_var(self.key, value),
                None => env::remove_var(self.key),
            }
        }
    }
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/system/jobs_s3")
}

fn parse_clock(text: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(text).expect("valid fixed clock")
}

fn set_mtime(path: &Path, timestamp: f64) {
    let modified = UNIX_EPOCH + StdDuration::from_secs_f64(timestamp.max(0.0));
    let file = fs::File::open(path).expect("open for mtime");
    file.set_times(fs::FileTimes::new().set_modified(modified))
        .expect("set mtime");
}

fn write_tree(root: &Path, setup: &Setup, fixed_epoch: f64) -> PathBuf {
    let data_dir = root.join("data");
    fs::create_dir_all(&data_dir).expect("create data dir");
    for dir in &setup.dirs {
        fs::create_dir_all(data_dir.join(&dir.path)).expect("create setup dir");
    }
    for file in &setup.files {
        let path = data_dir.join(&file.path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create file parent");
        }
        fs::write(&path, file.content.as_bytes()).expect("write setup file");
    }
    for file in &setup.files {
        if let Some(offset) = file.mtime_offset {
            set_mtime(&data_dir.join(&file.path), fixed_epoch + offset);
        }
    }
    let mut dirs: Vec<&DirSpec> = setup.dirs.iter().collect();
    dirs.sort_by_key(|dir| Reverse(Path::new(&dir.path).components().count()));
    for dir in dirs {
        if let Some(offset) = dir.mtime_offset {
            set_mtime(&data_dir.join(&dir.path), fixed_epoch + offset);
        }
    }
    data_dir
}

fn write_fake_gh(root: &Path, script: &str) -> PathBuf {
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).expect("create bin dir");
    let gh = bin_dir.join("gh");
    fs::write(&gh, script.as_bytes()).expect("write fake gh");
    let mut perms = fs::metadata(&gh).expect("gh metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&gh, perms).expect("chmod fake gh");
    bin_dir
}

fn read_gh_calls(root: &Path) -> Vec<String> {
    let log = root.join("gh_calls.log");
    match fs::read_to_string(log) {
        Ok(text) => text.lines().map(str::to_string).collect(),
        Err(_) => Vec::new(),
    }
}

fn snapshot_tree(root: &Path) -> Vec<SnapshotEntry> {
    let mut entries = Vec::new();
    collect_snapshot(root, root, &mut entries);
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    entries
}

fn collect_snapshot(root: &Path, current: &Path, entries: &mut Vec<SnapshotEntry>) {
    let mut children: Vec<PathBuf> = fs::read_dir(current)
        .expect("read snapshot dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .collect();
    children.sort();
    for path in children {
        let rel = path
            .strip_prefix(root)
            .expect("snapshot path under root")
            .to_string_lossy()
            .into_owned();
        let metadata = fs::symlink_metadata(&path).expect("snapshot metadata");
        if metadata.is_dir() {
            entries.push(SnapshotEntry {
                kind: "dir".to_string(),
                path: rel,
                content: None,
            });
            collect_snapshot(root, &path, entries);
        } else if metadata.is_file() {
            let content = fs::read_to_string(&path).expect("snapshot file utf8");
            entries.push(SnapshotEntry {
                kind: "file".to_string(),
                path: rel,
                content: Some(content),
            });
        }
    }
}

fn canonical(value: &Value) -> String {
    state::serialize_json(value, None, false)
}

fn run_fixture_case(
    case: &SpecCase,
    spec: &Spec,
    fixed: DateTime<FixedOffset>,
) -> (Value, Vec<String>, Vec<SnapshotEntry>) {
    let tmp = tempfile::tempdir().expect("temp dir");
    let root = tmp.path();
    let data_dir = write_tree(root, &case.setup, spec.fixed_epoch);
    match case.kind.as_str() {
        "orphan" => {
            let threshold = case.age_threshold_s.expect("orphan threshold");
            let results = orphans::detect_orphan_animas(&data_dir.join("animas"), threshold, fixed);
            let value = json!({"detect": results});
            (value, Vec::new(), snapshot_tree(&data_dir))
        }
        "permissions" => {
            let path = data_dir.join("permissions.global.json");
            let cache = permissions::GlobalPermissionsCache::load(&path).expect("load permissions");
            match case
                .permissions_action
                .as_deref()
                .expect("permissions action")
            {
                "intact" => {}
                "edited" => {
                    fs::write(
                        &path,
                        case.edit_content
                            .as_deref()
                            .expect("edit content")
                            .as_bytes(),
                    )
                    .expect("edit permissions");
                }
                "deleted" => {
                    fs::remove_file(&path).expect("delete permissions");
                }
                other => panic!("unknown permissions action: {other}"),
            }
            let intact = cache.check_integrity();
            let value = json!({"intact": intact});
            (value, Vec::new(), snapshot_tree(&data_dir))
        }
        "rotation" => {
            let params = case.rotation.as_ref().expect("rotation parameters");
            let rotated = activity_rotation::rotate_all(
                &data_dir.join("animas"),
                &params.mode,
                params.max_size_mb,
                params.max_file_size_mb,
                params.max_age_days,
                fixed.date_naive(),
            );
            let value = json!({"rotated": rotated});
            (value, Vec::new(), snapshot_tree(&data_dir))
        }
        "initiatives" => {
            let bin_dir = write_fake_gh(
                root,
                case.fake_gh_script.as_deref().expect("fake gh script"),
            );
            let old_path = env::var_os("PATH").unwrap_or_default();
            let mut path_value = bin_dir.into_os_string();
            path_value.push(":");
            path_value.push(old_path);
            let _path_guard = EnvVarGuard::set("PATH", path_value);
            let call_log = root.join("gh_calls.log");
            let _log_guard = EnvVarGuard::set("GH_CALL_LOG", call_log.into_os_string());

            let animas_dir = data_dir.join("animas");
            let targets = iter_enabled_animas(&animas_dir);
            let enabled: Vec<String> = targets.iter().map(|(name, _)| name.clone()).collect();
            let lookup: &GithubStateLookup = &gh_issue_state;
            let now_fn = || spec.fixed_clock_local.clone();
            let mut evaluation = Map::new();
            for (name, anima_dir) in &targets {
                let counts =
                    evaluate_initiatives(anima_dir, Some(lookup), MAX_GITHUB_LOOKUPS, &now_fn)
                        .expect("evaluate initiatives");
                evaluation.insert(
                    name.clone(),
                    serde_json::to_value(counts).expect("counts json"),
                );
            }
            let value = json!({
                "enabled_animas": enabled,
                "evaluation": Value::Object(evaluation),
            });
            let calls = read_gh_calls(root);
            (value, calls, snapshot_tree(&data_dir))
        }
        other => panic!("unknown fixture kind: {other}"),
    }
}

#[test]
fn golden_system_jobs_s3_matches_v1_byte_for_byte() {
    let _env_guard = crate::rt::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fixture = fixture_dir();
    let spec: Spec =
        serde_json::from_str(&fs::read_to_string(fixture.join("spec.json")).expect("read S3 spec"))
            .expect("parse S3 spec");
    let expected: ExpectedFile = serde_json::from_str(
        &fs::read_to_string(fixture.join("expected.json")).expect("read S3 expected"),
    )
    .expect("parse S3 expected");
    let fixed = parse_clock(&spec.fixed_clock_local);

    assert_eq!(expected.cases.len(), spec.cases.len());
    for (case, expected_case) in spec.cases.iter().zip(expected.cases.iter()) {
        assert_eq!(case.name, expected_case.name);
        let (actual_returns, actual_calls, actual_snapshot) = run_fixture_case(case, &spec, fixed);

        assert_eq!(
            canonical(&actual_returns),
            canonical(&expected_case.returns),
            "returns mismatch for {}",
            case.name
        );
        assert_eq!(
            actual_calls, expected_case.gh_calls,
            "gh calls mismatch for {}",
            case.name
        );
        let actual_snapshot_value = serde_json::to_value(&actual_snapshot).expect("snapshot json");
        assert_eq!(
            canonical(&actual_snapshot_value),
            canonical(&expected_case.snapshot),
            "snapshot mismatch for {}",
            case.name
        );
        if case.kind == "orphan" {
            let expected_archive = format!("archive/orphans/nontrivial_{}", spec.archive_timestamp);
            assert!(
                actual_snapshot
                    .iter()
                    .any(|entry| entry.kind == "dir" && entry.path == expected_archive),
                "fixed archive timestamp missing in {}",
                case.name
            );
        }
        if !actual_calls.is_empty() {
            assert!(
                actual_calls
                    .iter()
                    .all(|line| line.contains(&spec.gh_filter)),
                "fake gh filter mismatch in {}",
                case.name
            );
        }
    }
}

#[test]
fn github_helpers_and_injected_lookup_cap_match_v1() {
    let links = github_links(&[
        "see https://github.com/acme/widget/issues/12 and https://github.com/acme/widget/pull/7"
            .to_string(),
        "again https://github.com/acme/widget/issues/12".to_string(),
        "not a link".to_string(),
    ]);
    assert_eq!(
        links,
        vec![
            (
                "acme".to_string(),
                "widget".to_string(),
                "issues".to_string(),
                12
            ),
            (
                "acme".to_string(),
                "widget".to_string(),
                "pull".to_string(),
                7
            ),
        ]
    );
    let states = vec![
        ("pull".to_string(), Some("closed".to_string())),
        ("issues".to_string(), Some("open".to_string())),
    ];
    assert_eq!(verdict_from_github_states(&states), Some("rejected"));
    let accepted = vec![
        ("pull".to_string(), Some("closed".to_string())),
        ("issues".to_string(), Some("closed_completed".to_string())),
    ];
    assert_eq!(verdict_from_github_states(&accepted), Some("accepted"));
    let silent = vec![("issues".to_string(), Some("closed".to_string()))];
    assert_eq!(verdict_from_github_states(&silent), None);

    let tmp = tempfile::tempdir().expect("temp dir");
    let anima_dir = tmp.path().join("animas").join("alpha");
    fs::create_dir_all(anima_dir.join("state")).expect("create state");
    let mut ledger = String::new();
    for index in 0..(MAX_GITHUB_LOOKUPS + 1) {
        let id = format!("ini-{index}");
        ledger.push_str(&format!(
            "{}\n",
            json!({
                "ts": "2025-12-01T00:00:00+09:00",
                "op": "open",
                "id": id,
                "objective": "capped",
            })
        ));
        ledger.push_str(&format!(
            "{}\n",
            json!({
                "ts": "2025-12-02T00:00:00+09:00",
                "op": "step",
                "id": id,
                "step": "link",
                "artifacts": ["https://github.com/acme/widget/issues/1"],
            })
        ));
    }
    fs::write(anima_dir.join("state").join("initiatives.jsonl"), ledger).expect("write ledger");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_lookup = Arc::clone(&calls);
    let lookup = move |_: &str, _: &str, _: &str, _: u64| -> Option<String> {
        calls_for_lookup.fetch_add(1, Ordering::SeqCst);
        None
    };
    let lookup_ref: &GithubStateLookup = &lookup;
    let counts = evaluate_initiatives(&anima_dir, Some(lookup_ref), MAX_GITHUB_LOOKUPS, &|| {
        "2026-01-02T03:04:05+09:00".to_string()
    })
    .expect("evaluate capped");
    assert_eq!(calls.load(Ordering::SeqCst), MAX_GITHUB_LOOKUPS);
    assert_eq!(counts["unchanged"], (MAX_GITHUB_LOOKUPS + 1) as i64);
}

#[test]
fn rotation_size_and_bloated_backup_match_v1() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let log_dir = tmp.path().join("activity_log");
    fs::create_dir_all(&log_dir).expect("create log dir");
    fs::write(log_dir.join("2026-01-01.jsonl"), "abc").expect("write old");
    fs::write(log_dir.join("2026-01-02.jsonl"), "defgh").expect("write today");
    let today = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
    let result =
        activity_rotation::rotate_logs(&log_dir, "size", 0, 0, 7, today).expect("size rotation");
    assert_eq!(result.deleted_files, 1);
    assert_eq!(result.freed_bytes, 3);
    assert_eq!(result.bloated_rotated_files, 0);
    assert!(!log_dir.join("2026-01-01.jsonl").exists());
    assert!(log_dir.join("2026-01-02.jsonl").exists());

    let bloated_dir = tmp.path().join("bloated_log");
    fs::create_dir_all(&bloated_dir).expect("create bloated dir");
    let bloated = bloated_dir.join("2026-01-01.jsonl");
    let file = fs::File::create(&bloated).expect("create bloated file");
    file.set_len(1024 * 1024 + 1).expect("sparse bloated file");
    fs::write(
        bloated_dir.join("2026-01-01.jsonl.bloated.bak"),
        "existing backup",
    )
    .expect("existing backup");
    let result = activity_rotation::rotate_logs(&bloated_dir, "size", 0, 1, 7, today)
        .expect("bloated rotation");
    assert_eq!(result.bloated_rotated_files, 1);
    assert_eq!(result.bloated_bytes, 1024 * 1024 + 1);
    assert_eq!(result.deleted_files, 0);
    assert!(!bloated.exists());
    assert_eq!(
        fs::read_to_string(bloated_dir.join("2026-01-01.jsonl.bloated.bak")).expect("old backup"),
        "existing backup"
    );
    assert_eq!(
        fs::metadata(bloated_dir.join("2026-01-01.jsonl.bloated.1.bak"))
            .expect("new backup")
            .len(),
        1024 * 1024 + 1
    );
}

#[test]
fn orphan_cleanup_boundary_and_missing_config_unregister() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let data_dir = tmp.path().join("data");
    let archive = data_dir.join("archive").join("orphans");
    let exact = archive.join("exact_30d");
    let older = archive.join("older_31d");
    fs::create_dir_all(&exact).expect("exact archive");
    fs::create_dir_all(&older).expect("older archive");
    let fixed = parse_clock("2026-01-02T03:04:05+09:00");
    let epoch = fixed.timestamp() as f64;
    set_mtime(&exact, epoch - 30.0 * 86400.0);
    set_mtime(&older, epoch - 30.0 * 86400.0 - 1.0);
    let removed = orphans::cleanup_orphan_archives(&data_dir, 30, fixed);
    assert_eq!(removed, 1);
    assert!(exact.is_dir());
    assert!(!older.exists());
    assert!(!orphans::unregister_anima_from_config(&data_dir, "ghost"));
}

#[test]
fn orphan_pass_stops_on_undecodable_identity_like_v1() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let animas = tmp.path().join("data").join("animas");
    let fixed = parse_clock("2026-01-02T03:04:05+09:00");
    let old = fixed.timestamp() as f64 - 3600.0;
    // "aaa" sorts first and has an IDENTITY.md that is not UTF-8; "bbb" is a real orphan.
    let bad = animas.join("aaa");
    fs::create_dir_all(bad.join("episodes")).expect("bad anima");
    fs::write(bad.join("IDENTITY.md"), [0xff_u8, 0xfe, 0x00]).expect("bad identity");
    let orphan = animas.join("bbb");
    fs::create_dir_all(orphan.join("episodes")).expect("orphan");
    set_mtime(&bad, old);
    set_mtime(&orphan, old);
    let results = orphans::detect_orphan_animas(&animas, 300.0, fixed);
    assert!(results.is_empty());
    assert!(bad.join("IDENTITY.md").is_file());
    assert!(orphan.is_dir(), "v1 raises before reaching later entries");
}

#[test]
fn orphan_detection_never_removes_a_symlinked_anima_dir() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let data = tmp.path().join("data");
    let animas = data.join("animas");
    let target = tmp.path().join("elsewhere");
    fs::create_dir_all(target.join("episodes")).expect("target");
    fs::create_dir_all(&animas).expect("animas");
    let link = animas.join("linked");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    fs::write(data.join("config.json"), "{\"animas\": {\"linked\": {}}}\n").expect("config");
    let fixed = parse_clock("2026-01-02T03:04:05+09:00");
    set_mtime(&target, fixed.timestamp() as f64 - 3600.0);
    let results = orphans::detect_orphan_animas(&animas, 300.0, fixed);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].action, "skipped");
    assert!(link.is_symlink());
    assert!(target.join("episodes").is_dir());
    let config = fs::read_to_string(data.join("config.json")).expect("config");
    assert!(
        config.contains("linked"),
        "a refused removal keeps the config entry"
    );
}

#[tokio::test]
async fn scheduler_startup_permissions_cache_is_taken_once() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).expect("create data");
    fs::write(data_dir.join("config.json"), "{}\n").expect("write config");
    let permissions_path = data_dir.join("permissions.global.json");
    let original = "{\"version\": 1, \"commands\": {\"deny\": []}}\n";
    fs::write(&permissions_path, original).expect("write permissions");

    let jobs = Jobs::for_data_dir(&data_dir);
    let shared_cache = Arc::clone(&jobs.permissions_cache);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(true);
    let fixed = parse_clock("2026-01-02T03:04:05+09:00");
    super::run_with_clock(data_dir.clone(), shutdown_rx, jobs, move || fixed)
        .await
        .expect("run scheduler startup");
    drop(shutdown_tx);

    let hash = fs::read_to_string(data_dir.join("run").join("permissions_global.sha256"))
        .expect("startup hash");
    assert_eq!(hash.len(), 64);
    assert!(hash.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert!(!hash.ends_with('\n'));

    // Edit after scheduler start: the job must restore the startup snapshot
    // rather than reading the edited file into the cache.
    fs::write(&permissions_path, "not json\n").expect("edit after startup");
    let job = permissions::configured_job(&data_dir, shared_cache);
    job().await.expect("permissions integrity job");
    assert_eq!(
        fs::read_to_string(&permissions_path).expect("restored permissions"),
        original
    );
}

#[tokio::test]
async fn jobs_for_data_dir_orphan_and_rotation_use_temp_tree() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let data_dir = tmp.path().join("data");
    let orphan_dir = data_dir.join("animas").join("trivial");
    fs::create_dir_all(&orphan_dir).expect("create orphan");
    fs::write(
        data_dir.join("config.json"),
        "{\"animas\": {\"trivial\": {}}}\n",
    )
    .expect("write config");
    let old = std::time::SystemTime::now() - StdDuration::from_secs(600);
    let dir_handle = fs::File::open(&orphan_dir).expect("open orphan dir");
    dir_handle
        .set_times(fs::FileTimes::new().set_modified(old))
        .expect("old orphan mtime");
    let jobs = Jobs::for_data_dir(&data_dir);
    (jobs.orphan_detection)().await.expect("orphan job");
    assert!(!orphan_dir.exists());
    let config: Value = serde_json::from_str(
        &fs::read_to_string(data_dir.join("config.json")).expect("read config"),
    )
    .expect("parse config");
    assert!(config["animas"].get("trivial").is_none());

    let rotation_data = tmp.path().join("rotation_data");
    let log_dir = rotation_data
        .join("animas")
        .join("alpha")
        .join("activity_log");
    fs::create_dir_all(&log_dir).expect("create rotation log dir");
    fs::write(
        rotation_data.join("config.json"),
        "{\"activity_log\": {\"rotation_mode\": \"time\", \"max_age_days\": 0}}\n",
    )
    .expect("write rotation config");
    fs::write(log_dir.join("2000-01-01.jsonl"), "old\n").expect("write old log");
    let jobs = Jobs::for_data_dir(&rotation_data);
    (jobs.activity_log_rotation)().await.expect("rotation job");
    assert!(!log_dir.join("2000-01-01.jsonl").exists());
}

#[test]
fn jobs_for_data_dir_initiative_job_runs_same_fake_gh_command() {
    let _env_guard = crate::rt::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let tmp = tempfile::tempdir().expect("temp dir");
    let data_dir = tmp.path().join("data");
    let anima_dir = data_dir.join("animas").join("alpha");
    fs::create_dir_all(anima_dir.join("state")).expect("create anima state");
    fs::write(anima_dir.join("IDENTITY.md"), "# Alpha\n").expect("identity");
    fs::write(anima_dir.join("status.json"), "{}\n").expect("status");
    let ledger = format!(
        "{}\n{}\n",
        json!({
            "ts": "2025-12-01T00:00:00+09:00",
            "op": "open",
            "id": "ini-job",
            "objective": "Job wiring",
        }),
        json!({
            "ts": "2025-12-02T00:00:00+09:00",
            "op": "step",
            "id": "ini-job",
            "step": "link",
            "artifacts": ["https://github.com/acme/widget/issues/2"],
        })
    );
    fs::write(anima_dir.join("state").join("initiatives.jsonl"), ledger).expect("write ledger");
    let bin_dir = write_fake_gh(
        tmp.path(),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GH_CALL_LOG\"\nprintf '%s\\n' '{\"state\":\"closed\",\"state_reason\":\"completed\",\"merged_at\":null}'\n",
    );
    let old_path = env::var_os("PATH").unwrap_or_default();
    let mut path_value = bin_dir.into_os_string();
    path_value.push(":");
    path_value.push(old_path);
    let _path_guard = EnvVarGuard::set("PATH", path_value);
    let _log_guard = EnvVarGuard::set(
        "GH_CALL_LOG",
        tmp.path().join("gh_calls.log").into_os_string(),
    );

    let jobs = Jobs::for_data_dir(&data_dir);
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime
        .block_on((jobs.initiative_evaluation)())
        .expect("initiative job");

    let ledger_text = fs::read_to_string(anima_dir.join("state").join("initiatives.jsonl"))
        .expect("read appended ledger");
    assert!(
        ledger_text
            .lines()
            .last()
            .is_some_and(|line| line.contains("\"id\": \"ini-job\"")
                && line.contains("\"verdict\": \"accepted\"")
                && line.contains("\"source\": \"github\"")),
        "appended initiative evaluation missing: {ledger_text}"
    );
    let calls = read_gh_calls(tmp.path());
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains("repos/acme/widget/issues/2"));
}
