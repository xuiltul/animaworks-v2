//! S1 system scheduler frame: cron scheduling, catch-up, markers, and activity
//! schedule tick, ported from v1 `server/supervisor/_mgr_scheduler.py`.
//!
//! S2+ job bodies are injected through [`Jobs`]; defaults only log
//! `"not ported yet"` and succeed. Shared housekeeping/workspace-sweep lock and
//! the `last_housekeeping` marker are handled here like v1.

pub mod activity_rotation;
pub mod activity_schedule;
pub mod enclave_delivery;
pub mod external_tasks;
pub mod housekeeping;
pub mod initiatives;
pub mod markers;
pub mod org_sync;
pub mod orphans;
pub mod permissions;
pub mod schedule;

#[cfg(test)]
mod s3_tests;

use crate::rt::config::Config;
use crate::rt::state;
use crate::rt::system::schedule::{JobId, SystemSchedule};
use anyhow::Result;
use chrono::{DateTime, Duration, FixedOffset};
use indexmap::IndexMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::sync::{Mutex, watch};

/// Boxed async job result used by injected system jobs.
pub type JobFuture = Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>;
/// Boxed async job function (`Jobs` field type).
pub type JobFn = Box<dyn Fn() -> JobFuture + Send + Sync + 'static>;

/// System job implementations: the five v1 system cron jobs (S1/S2), the two app.py interval
/// jobs (orphan detection, permissions integrity; S3) and the external task collector (S3b).
pub struct Jobs {
    pub housekeeping: JobFn,
    pub activity_log_rotation: JobFn,
    pub workspace_sweep: JobFn,
    pub initiative_evaluation: JobFn,
    pub external_tasks: JobFn,
    pub orphan_detection: JobFn,
    pub permissions_integrity: JobFn,
    pub permissions_cache: permissions::SharedPermissionsCache,
}

impl Default for Jobs {
    fn default() -> Self {
        Self::for_data_dir(&crate::rt::paths::data_dir())
    }
}

impl Jobs {
    /// Build the jobs bound to an explicit `data_dir` (the server passes its DATA; tests pass
    /// a temp dir so no job can touch the real data).
    pub fn for_data_dir(data_dir: &Path) -> Self {
        let permissions_cache = Arc::new(std::sync::Mutex::new(None));
        Self {
            housekeeping: housekeeping::configured_job(data_dir),
            activity_log_rotation: activity_rotation::configured_job(data_dir),
            workspace_sweep: housekeeping::configured_workspace_sweep_job(data_dir),
            initiative_evaluation: initiatives::configured_job(data_dir),
            external_tasks: external_tasks::configured_job(data_dir),
            orphan_detection: orphans::configured_job(data_dir),
            permissions_integrity: permissions::configured_job(
                data_dir,
                Arc::clone(&permissions_cache),
            ),
            permissions_cache,
        }
    }
}

fn noop_job(name: &'static str) -> JobFn {
    Box::new(move || {
        Box::pin(async move {
            eprintln!("{name}: not ported yet");
            Ok::<(), anyhow::Error>(())
        })
    })
}

/// Run the system scheduler until `shutdown` becomes true.
pub async fn run(data_dir: PathBuf, shutdown: watch::Receiver<bool>, jobs: Jobs) -> Result<()> {
    run_with_clock(data_dir, shutdown, jobs, state::now_local).await
}

async fn run_with_clock<F>(
    data_dir: PathBuf,
    mut shutdown: watch::Receiver<bool>,
    jobs: Jobs,
    clock: F,
) -> Result<()>
where
    F: Fn() -> DateTime<FixedOffset> + Send + Sync + 'static,
{
    let clock = Arc::new(clock);
    let jobs = Arc::new(jobs);
    let housekeeping_lock = Arc::new(Mutex::new(()));

    // v1 startup: capture permissions.global.json once as the scheduler starts
    // (server/app.py `gp_cache.load` before periodic jobs). Missing/malformed
    // files are non-fatal here unlike v1's server startup exit, so temp-DATA
    // scheduler runs without the file can still proceed.
    match permissions::GlobalPermissionsCache::load_from_data_dir(&data_dir) {
        Ok(cache) => {
            let mut slot = jobs
                .permissions_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(cache);
        }
        Err(err) => {
            eprintln!("system scheduler: permissions cache load failed: {err:#}");
        }
    }

    // v1 startup: apply the activity schedule immediately.
    let startup_now = clock();
    let startup_hhmm = startup_now.format("%H:%M").to_string();
    let tick_dir = data_dir.clone();
    let tick_result = tokio::task::spawn_blocking(move || {
        activity_schedule::apply_activity_schedule_tick(&tick_dir, Some(&startup_hhmm))
    })
    .await;
    match tick_result {
        Ok(Ok(update)) => {
            if update.activity_level_changed {
                eprintln!(
                    "system scheduler: activity level changed to {}",
                    update.config.activity_level
                );
            }
        }
        Ok(Err(err)) => eprintln!("system scheduler: activity schedule tick failed: {err:#}"),
        Err(err) => eprintln!("system scheduler: activity schedule task failed: {err}"),
    }

    let config = match crate::rt::config::load_config(Some(data_dir.as_path())) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("system scheduler: load_config failed, using defaults: {err:#}");
            // v1 falls back to section defaults for rotation/housekeeping but
            // its initiative setup skips entirely when config load fails.
            let mut defaults = Config::default();
            defaults.heartbeat.initiative_evaluation_enabled = false;
            defaults
        }
    };
    let schedule = SystemSchedule::from_config(&config);
    let external_interval = if config.external_tasks.enabled {
        Some(StdDuration::from_secs(
            (config.external_tasks.interval_minutes.max(1) as u64) * 60,
        ))
    } else {
        None
    };

    // v1 spawns external collection immediately on startup (non-blocking).
    if external_interval.is_some() && !*shutdown.borrow() {
        spawn_external_tasks_job(Arc::clone(&jobs));
    }

    // v1 spawns catch-up immediately after scheduler start: sleep 90s, then
    // run housekeeping if the marker is missing or older than 36h.
    let catchup_dir = data_dir.clone();
    let catchup_jobs = Arc::clone(&jobs);
    let catchup_lock = Arc::clone(&housekeeping_lock);
    let catchup_clock = Arc::clone(&clock);
    let mut catchup_shutdown = shutdown.clone();
    let catchup = tokio::spawn(async move {
        if wait_or_shutdown(
            StdDuration::from_secs(schedule::CATCHUP_DELAY_SEC),
            &mut catchup_shutdown,
        )
        .await
        {
            return;
        }
        let marker_dir = match markers::ensure_marker_dir(&catchup_dir) {
            Ok(dir) => dir,
            Err(err) => {
                eprintln!("system scheduler: marker dir failed: {err:#}");
                return;
            }
        };
        let marker = markers::read_marker(&marker_dir.join(markers::LAST_HOUSEKEEPING_MARKER));
        let now = catchup_clock();
        if schedule::housekeeping_catchup_due(now, marker) {
            run_housekeeping_job(catchup_dir, catchup_jobs, catchup_lock).await;
        }
    });

    // v1 server lifespan starts the enclave host result delivery loop when the
    // host is not in enclave mode and at least one enclave client is configured.
    let host_delivery = if enclave_delivery::should_start_host_delivery(&config) {
        // v1 passes `app.state.anima_names`: only enabled animas with IDENTITY.md.
        let anima_names = crate::rt::paths::enabled_anima_names_in(&data_dir);
        let shared_dir = data_dir.join("shared");
        let enclaves = config.enclaves.clone();
        let delivery_shutdown = shutdown.clone();
        eprintln!("Enclave host result delivery started");
        Some(tokio::spawn(async move {
            let mut warnings = IndexMap::new();
            enclave_delivery::host_delivery_loop(
                &enclaves,
                &anima_names,
                &shared_dir,
                delivery_shutdown,
                &mut warnings,
                enclave_delivery::HOST_DELIVERY_INTERVAL,
            )
            .await;
        }))
    } else {
        None
    };

    let mut next_fires = schedule.initial_fires(clock());
    let mut next_external =
        external_interval.map(|interval| clock() + Duration::seconds(interval.as_secs() as i64));
    loop {
        if *shutdown.borrow() {
            break;
        }
        let now = clock();
        for entry in schedule.jobs() {
            let Some(scheduled) = next_fires.get(&entry.job).copied() else {
                continue;
            };
            if scheduled > now {
                continue;
            }
            if schedule::should_execute_job(scheduled, now, entry.grace_seconds) {
                dispatch_job(entry.job, &data_dir, &jobs, &housekeeping_lock, &now).await;
            }
            if let Some(next) = entry.next_fire_after(now) {
                next_fires.insert(entry.job, next);
            } else {
                next_fires.remove(&entry.job);
            }
        }

        if let (Some(interval), Some(due)) = (external_interval, next_external)
            && due <= now
        {
            spawn_external_tasks_job(Arc::clone(&jobs));
            next_external = Some(now + Duration::seconds(interval.as_secs() as i64));
        }

        let mut earliest = next_fires.values().copied().min();
        if let Some(ext) = next_external {
            earliest = Some(earliest.map_or(ext, |due| due.min(ext)));
        }
        if let Some(due) = earliest {
            let wait = duration_until(clock(), due);
            if wait_or_shutdown(wait, &mut shutdown).await {
                break;
            }
        } else if wait_for_shutdown(&mut shutdown).await {
            break;
        }
    }

    catchup.abort();
    let _ = catchup.await;
    if let Some(host_delivery) = host_delivery {
        host_delivery.abort();
        let _ = host_delivery.await;
    }
    Ok(())
}

async fn dispatch_job(
    job: JobId,
    data_dir: &Path,
    jobs: &Arc<Jobs>,
    housekeeping_lock: &Arc<Mutex<()>>,
    now: &DateTime<FixedOffset>,
) {
    match job {
        JobId::ActivitySchedule => {
            let dir = data_dir.to_path_buf();
            let hhmm = now.format("%H:%M").to_string();
            let result = tokio::task::spawn_blocking(move || {
                activity_schedule::apply_activity_schedule_tick(&dir, Some(&hhmm))
            })
            .await;
            match result {
                Ok(Ok(update)) => {
                    if update.activity_level_changed {
                        eprintln!(
                            "system scheduler: activity level changed to {}",
                            update.config.activity_level
                        );
                    }
                }
                Ok(Err(err)) => {
                    eprintln!("system scheduler: activity schedule tick failed: {err:#}")
                }
                Err(err) => eprintln!("system scheduler: activity schedule task failed: {err}"),
            }
        }
        JobId::Housekeeping => {
            let dir = data_dir.to_path_buf();
            let jobs = Arc::clone(jobs);
            let lock = Arc::clone(housekeeping_lock);
            tokio::spawn(async move {
                run_housekeeping_job(dir, jobs, lock).await;
            });
        }
        JobId::WorkspaceSweep => {
            let dir = data_dir.to_path_buf();
            let jobs = Arc::clone(jobs);
            let lock = Arc::clone(housekeeping_lock);
            tokio::spawn(async move {
                run_workspace_sweep_job(dir, jobs, lock).await;
            });
        }
        JobId::ActivityLogRotation => {
            let jobs = Arc::clone(jobs);
            tokio::spawn(async move {
                log_job_result(
                    JobId::ActivityLogRotation,
                    (jobs.activity_log_rotation)().await,
                );
            });
        }
        JobId::InitiativeEvaluation => {
            let jobs = Arc::clone(jobs);
            tokio::spawn(async move {
                log_job_result(
                    JobId::InitiativeEvaluation,
                    (jobs.initiative_evaluation)().await,
                );
            });
        }
        JobId::OrphanAnimaDetection => {
            let jobs = Arc::clone(jobs);
            tokio::spawn(async move {
                log_job_result(JobId::OrphanAnimaDetection, (jobs.orphan_detection)().await);
            });
        }
        JobId::GlobalPermissionsIntegrity => {
            let jobs = Arc::clone(jobs);
            tokio::spawn(async move {
                log_job_result(
                    JobId::GlobalPermissionsIntegrity,
                    (jobs.permissions_integrity)().await,
                );
            });
        }
    }
}

fn spawn_external_tasks_job(jobs: Arc<Jobs>) {
    tokio::spawn(async move {
        log_job_result_name("external_tasks", (jobs.external_tasks)().await);
    });
}

fn log_job_result_name(name: &str, result: Result<()>) {
    if let Err(err) = result {
        eprintln!("system scheduler: {name} failed: {err:#}");
    }
}

fn log_job_result(job: JobId, result: Result<()>) {
    if let Err(err) = result {
        eprintln!("system scheduler: {} failed: {err:#}", job.label());
    }
}

async fn run_housekeeping_job(data_dir: PathBuf, jobs: Arc<Jobs>, lock: Arc<Mutex<()>>) {
    let Ok(_guard) = lock.try_lock() else {
        return;
    };
    log_job_result(JobId::Housekeeping, (jobs.housekeeping)().await);
    // v1 marks completion even when the job implementation failed.
    if let Err(err) = markers::mark_job_done(&data_dir, markers::LAST_HOUSEKEEPING_MARKER).await {
        eprintln!("system scheduler: failed to write housekeeping marker: {err:#}");
    }
}

async fn run_workspace_sweep_job(_data_dir: PathBuf, jobs: Arc<Jobs>, lock: Arc<Mutex<()>>) {
    let Ok(_guard) = lock.try_lock() else {
        return;
    };
    log_job_result(JobId::WorkspaceSweep, (jobs.workspace_sweep)().await);
}

fn duration_until(now: DateTime<FixedOffset>, target: DateTime<FixedOffset>) -> StdDuration {
    let delta = target.signed_duration_since(now);
    if delta <= Duration::zero() {
        StdDuration::ZERO
    } else {
        delta.to_std().unwrap_or_default()
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) -> bool {
    loop {
        if *shutdown.borrow() {
            return true;
        }
        if shutdown.changed().await.is_err() {
            return true;
        }
    }
}

/// Wait for `duration`, returning true if shutdown happens first.
async fn wait_or_shutdown(duration: StdDuration, shutdown: &mut watch::Receiver<bool>) -> bool {
    let sleep = tokio::time::sleep(duration);
    tokio::pin!(sleep);
    loop {
        if *shutdown.borrow() {
            return true;
        }
        tokio::select! {
            _ = &mut sleep => return false,
            changed = shutdown.changed() => {
                if changed.is_err() {
                    return true;
                }
            }
        }
    }
}

/// Helper for tests and callers that want to run the startup tick directly.
pub fn apply_startup_tick(data_dir: &Path, now: DateTime<FixedOffset>) -> Result<()> {
    let hhmm = now.format("%H:%M").to_string();
    activity_schedule::apply_activity_schedule_tick(data_dir, Some(&hhmm))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::state::format_iso;
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixed_clock() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-02T23:30:00+09:00").unwrap()
    }

    #[tokio::test]
    async fn run_applies_startup_activity_tick_and_exits_when_shutdown_true() {
        let dir = tempfile::tempdir().unwrap();
        let initial = json!({
            "activity_level": 100,
            "activity_schedule": [
                {"start": "00:00", "end": "12:00", "level": 70},
                {"start": "12:00", "end": "00:00", "level": 30}
            ]
        });
        fs::write(
            dir.path().join("config.json"),
            serde_json::to_string_pretty(&initial).unwrap(),
        )
        .unwrap();
        let (_tx, rx) = watch::channel(true);
        let clock_time = fixed_clock();
        run_with_clock(
            dir.path().to_path_buf(),
            rx,
            Jobs::for_data_dir(dir.path()),
            move || clock_time,
        )
        .await
        .unwrap();
        let text = fs::read_to_string(dir.path().join("config.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["activity_level"], 30);
        assert_eq!(format_iso(&fixed_clock()), "2026-01-02T23:30:00+09:00");
    }

    #[tokio::test]
    async fn public_run_exits_immediately_when_already_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let (_tx, rx) = watch::channel(true);
        run(dir.path().to_path_buf(), rx, Jobs::for_data_dir(dir.path()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn startup_tick_helper_matches_run() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.json"),
            r#"{"activity_level":100,"activity_schedule":[{"start":"00:00","end":"12:00","level":70}]}"#,
        )
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-01-02T10:00:00+09:00").unwrap();
        apply_startup_tick(dir.path(), now).unwrap();
        let config =
            crate::rt::config::load_config(dir.path().join("config.json").as_path()).unwrap();
        assert_eq!(config.activity_level, 70);
    }

    #[tokio::test]
    async fn housekeeping_job_marks_completion_and_shares_the_lock() {
        let count = Arc::new(AtomicUsize::new(0));
        let count_hk = Arc::clone(&count);
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs {
            external_tasks: Box::new(|| Box::pin(async { Ok(()) })),
            housekeeping: Box::new(move || {
                let count_hk = Arc::clone(&count_hk);
                Box::pin(async move {
                    count_hk.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }),
            ..Jobs::for_data_dir(dir.path())
        };
        let jobs = Arc::new(jobs);
        let lock = Arc::new(Mutex::new(()));
        run_housekeeping_job(
            dir.path().to_path_buf(),
            Arc::clone(&jobs),
            Arc::clone(&lock),
        )
        .await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(
            markers::read_marker(&markers::marker_path(
                dir.path(),
                markers::LAST_HOUSEKEEPING_MARKER
            ))
            .is_some()
        );

        // Shared lock: sweep or duplicate housekeeping is skipped while held.
        let guard = lock.try_lock().unwrap();
        run_housekeeping_job(
            dir.path().to_path_buf(),
            Arc::clone(&jobs),
            Arc::clone(&lock),
        )
        .await;
        run_workspace_sweep_job(
            dir.path().to_path_buf(),
            Arc::clone(&jobs),
            Arc::clone(&lock),
        )
        .await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop(guard);

        let result = (jobs.external_tasks)().await;
        assert!(result.is_ok());
    }

    #[test]
    fn duration_until_and_auxiliary_helpers() {
        let now = fixed_clock();
        let later = now + Duration::seconds(5);
        assert_eq!(duration_until(now, later), StdDuration::from_secs(5));
        assert_eq!(
            duration_until(now, now - Duration::seconds(1)),
            StdDuration::ZERO
        );
        assert_eq!(schedule::CATCHUP_DELAY_SEC, 90);
    }
}
