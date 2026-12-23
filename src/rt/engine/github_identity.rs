//! Port of v1 `core/execution/github_identity.py:1-162`.
//!
//! Injects `GH_TOKEN` from `gh auth token -u <account>` when an anima or its
//! company is mapped in `config.github_identities`.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

pub(crate) const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
struct CachedToken {
    token: String,
    expires_at: Instant,
}

fn cache() -> &'static Mutex<HashMap<String, CachedToken>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedToken>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Resolve the configured GitHub account for `anima_dir`.
///
/// Order matches v1 `_resolve_account`: `anima:<name>` override, then company
/// mapping from `status.json`.
pub(crate) fn resolve_account(anima_dir: &Path, identities: &[(String, String)]) -> Option<String> {
    if let Some(name) = anima_dir.file_name() {
        let key = format!("anima:{}", name.to_string_lossy());
        if let Some(account) = identities
            .iter()
            .find(|(k, _)| k == &key)
            .and_then(|(_, value)| normalize_account(value))
        {
            return Some(account);
        }
    }
    let company = read_anima_company(anima_dir)?;
    identities
        .iter()
        .find(|(k, _)| k == &company)
        .and_then(|(_, value)| normalize_account(value))
}

fn normalize_account(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Port of v1 `read_anima_company`: read `status.json` `company`, treating
/// unreadable/missing files or non-object JSON as unassigned.
pub(crate) fn read_anima_company(anima_dir: &Path) -> Option<String> {
    crate::policy::codex_status_company(anima_dir)
}

/// Resolve `{"GH_TOKEN": token}` using the process-wide v1-style cache.
///
/// `search_path` is the PATH from the engine request/env when available; the
/// fake `gh` script in tests is found through it, while production falls back
/// to the process PATH via `Command::new("gh")`.
pub(crate) fn resolve_github_token_env(
    anima_dir: &Path,
    identities: &[(String, String)],
    search_path: Option<&str>,
) -> Vec<(String, String)> {
    let Some(account) = resolve_account(anima_dir, identities) else {
        return Vec::new();
    };
    let gh_binary = locate_gh(search_path);
    let Some(token) = token_for_account_in(cache(), &gh_binary, &account, CACHE_TTL, FETCH_TIMEOUT)
    else {
        return Vec::new();
    };
    vec![("GH_TOKEN".to_string(), token)]
}

/// Load `github_identities` from `data_dir/config.json` without requiring the
/// full config schema (v1 `resolve_github_token_env` tolerates missing/invalid config).
pub(crate) fn identities_from_data_dir(data_dir: &Path) -> Vec<(String, String)> {
    let Ok(text) = fs::read_to_string(data_dir.join("config.json")) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(object) = value.get("github_identities").and_then(Value::as_object) else {
        return Vec::new();
    };
    object
        .iter()
        .filter_map(|(key, value)| value.as_str().map(|raw| (key.clone(), raw.to_string())))
        .collect()
}

fn locate_gh(search_path: Option<&str>) -> PathBuf {
    if let Some(raw) = search_path {
        for dir in raw.split(':').filter(|part| !part.is_empty()) {
            let candidate = Path::new(dir).join("gh");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("gh")
}

fn token_for_account_in(
    cache: &Mutex<HashMap<String, CachedToken>>,
    gh_binary: &Path,
    account: &str,
    ttl: Duration,
    timeout: Duration,
) -> Option<String> {
    let now = Instant::now();
    {
        let entries = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = entries.get(account)
            && now < cached.expires_at
            && !cached.token.is_empty()
        {
            return Some(cached.token.clone());
        }
    }

    let token = fetch_gh_token(gh_binary, account, timeout)?;
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    entries.insert(
        account.to_string(),
        CachedToken {
            token: token.clone(),
            expires_at: Instant::now() + ttl,
        },
    );
    Some(token)
}

fn fetch_gh_token(gh_binary: &Path, account: &str, timeout: Duration) -> Option<String> {
    let mut child = Command::new(gh_binary)
        .args(["auth", "token", "-u", account])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = reader.join().unwrap_or_default();
                if !status.success() {
                    return None;
                }
                let token = text.trim();
                if token.is_empty() {
                    return None;
                }
                return Some(token.to_string());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // Do not join the reader: a grandchild of `gh` can keep the pipe open past
                    // the kill, and joining would block for as long as it lives. The detached
                    // thread ends when the pipe closes.
                    drop(reader);
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

/// Injectable resolver mirroring v1's per-module cache for unit tests.
#[cfg(test)]
pub(crate) struct GithubIdentity {
    gh_binary: PathBuf,
    ttl: Duration,
    timeout: Duration,
    cache: Mutex<HashMap<String, CachedToken>>,
}

#[cfg(test)]
impl GithubIdentity {
    fn new(gh_binary: impl Into<PathBuf>) -> Self {
        Self {
            gh_binary: gh_binary.into(),
            ttl: CACHE_TTL,
            timeout: FETCH_TIMEOUT,
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn resolve_token_env(
        &self,
        anima_dir: &Path,
        identities: &[(String, String)],
    ) -> Vec<(String, String)> {
        let Some(account) = resolve_account(anima_dir, identities) else {
            return Vec::new();
        };
        let Some(token) = token_for_account_in(
            &self.cache,
            &self.gh_binary,
            &account,
            self.ttl,
            self.timeout,
        ) else {
            return Vec::new();
        };
        vec![("GH_TOKEN".to_string(), token)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn anima_dir(root: &Path, company: Option<&str>) -> PathBuf {
        let anima = root.join("animas").join("natsume");
        fs::create_dir_all(&anima).unwrap();
        let status = match company {
            Some(company) => serde_json::json!({ "company": company }).to_string(),
            None => "{}".to_string(),
        };
        fs::write(anima.join("status.json"), status).unwrap();
        anima
    }

    fn fake_gh(root: &Path, name: &str, body: &str) -> PathBuf {
        let script = root.join(name);
        fs::write(&script, body).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    }

    fn script_with_log(log: &Path, output: &str) -> String {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nprintf '%s\\n' '{}'\n",
            log.display(),
            output
        )
    }

    #[test]
    fn injects_token_for_company_mapping_and_uses_v1_args() {
        let tmp = tempfile::tempdir().unwrap();
        let anima = anima_dir(tmp.path(), Some("fs"));
        let log = tmp.path().join("gh.log");
        let gh = fake_gh(
            tmp.path(),
            "gh",
            &script_with_log(&log, "gho_test_token_value_not_real"),
        );
        let resolver = GithubIdentity::new(gh);
        let env = resolver.resolve_token_env(
            &anima,
            &[("fs".to_string(), "animaworks-dev-team".to_string())],
        );
        assert_eq!(
            env,
            vec![(
                "GH_TOKEN".to_string(),
                "gho_test_token_value_not_real".to_string()
            )]
        );
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            "auth\ntoken\n-u\nanimaworks-dev-team\n"
        );
    }

    #[test]
    fn empty_identities_skip_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let anima = anima_dir(tmp.path(), Some("fs"));
        let log = tmp.path().join("gh.log");
        let gh = fake_gh(tmp.path(), "gh", &script_with_log(&log, "token"));
        let resolver = GithubIdentity::new(gh);
        assert!(resolver.resolve_token_env(&anima, &[]).is_empty());
        assert!(!log.exists());
    }

    #[test]
    fn gh_failure_or_empty_token_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let anima = anima_dir(tmp.path(), Some("fs"));
        let fail = fake_gh(tmp.path(), "gh-fail", "#!/bin/sh\nexit 1\n");
        let identities = [("fs".to_string(), "team".to_string())];
        assert!(
            GithubIdentity::new(fail)
                .resolve_token_env(&anima, &identities)
                .is_empty()
        );
        let empty = fake_gh(tmp.path(), "gh-empty", "#!/bin/sh\nprintf '  \\n'\n");
        assert!(
            GithubIdentity::new(empty)
                .resolve_token_env(&anima, &identities)
                .is_empty()
        );
    }

    #[test]
    fn missing_or_invalid_company_skips_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let anima = anima_dir(tmp.path(), None);
        let log = tmp.path().join("gh.log");
        let gh = fake_gh(tmp.path(), "gh", &script_with_log(&log, "token"));
        let resolver = GithubIdentity::new(gh);
        let identities = [("fs".to_string(), "team".to_string())];
        assert!(resolver.resolve_token_env(&anima, &identities).is_empty());
        assert!(!log.exists());

        fs::write(anima.join("status.json"), "{broken").unwrap();
        assert!(resolver.resolve_token_env(&anima, &identities).is_empty());
        fs::write(anima.join("status.json"), "[]").unwrap();
        assert!(resolver.resolve_token_env(&anima, &identities).is_empty());
    }

    #[test]
    fn timeout_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let anima = anima_dir(tmp.path(), Some("fs"));
        let gh = fake_gh(
            tmp.path(),
            "gh-slow",
            "#!/bin/sh\nsleep 60\nprintf 'token\\n'\n",
        );
        let resolver = GithubIdentity::new(gh).with_timeout(Duration::from_millis(50));
        let identities = [("fs".to_string(), "team".to_string())];
        let started = Instant::now();
        assert!(resolver.resolve_token_env(&anima, &identities).is_empty());
        // The bound only guards that the resolver returns on its timeout instead of waiting
        // for the 60 s child; spawning a process can itself be slow on a loaded machine.
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn token_cached_within_ttl_and_refreshes_after_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let anima = anima_dir(tmp.path(), Some("fs"));
        let log = tmp.path().join("gh.log");
        let gh = fake_gh(tmp.path(), "gh", &script_with_log(&log, "cached_token"));
        let identities = [("fs".to_string(), "team".to_string())];
        let resolver = GithubIdentity::new(gh);
        let first = resolver.resolve_token_env(&anima, &identities);
        let second = resolver.resolve_token_env(&anima, &identities);
        assert_eq!(first, second);
        assert_eq!(first[0].1, "cached_token");
        assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 4);

        let tmp2 = tempfile::tempdir().unwrap();
        let anima2 = anima_dir(tmp2.path(), Some("fs"));
        let log2 = tmp2.path().join("gh.log");
        let gh2 = fake_gh(tmp2.path(), "gh", &script_with_log(&log2, "fresh"));
        let expired = GithubIdentity::new(gh2).with_ttl(Duration::ZERO);
        assert!(!expired.resolve_token_env(&anima2, &identities).is_empty());
        assert!(!expired.resolve_token_env(&anima2, &identities).is_empty());
        assert_eq!(fs::read_to_string(log2).unwrap().lines().count(), 8);
    }

    #[test]
    fn per_anima_override_takes_priority_and_company_is_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let anima = anima_dir(tmp.path(), Some("fs"));
        let log = tmp.path().join("gh.log");
        let gh = fake_gh(tmp.path(), "gh", &script_with_log(&log, "reviewer_token"));
        let resolver = GithubIdentity::new(gh);
        let env = resolver.resolve_token_env(
            &anima,
            &[
                ("fs".to_string(), "animaworks-dev-team".to_string()),
                (
                    "anima:natsume".to_string(),
                    "animaworks-reviewer".to_string(),
                ),
            ],
        );
        assert_eq!(env[0].1, "reviewer_token");
        assert!(
            fs::read_to_string(&log)
                .unwrap()
                .ends_with("animaworks-reviewer\n")
        );

        let log2 = tmp.path().join("gh2.log");
        let gh2 = fake_gh(tmp.path(), "gh2", &script_with_log(&log2, "company_token"));
        let resolver2 = GithubIdentity::new(gh2);
        let env2 = resolver2.resolve_token_env(
            &anima,
            &[
                ("fs".to_string(), "animaworks-dev-team".to_string()),
                (
                    "anima:sumire".to_string(),
                    "animaworks-reviewer".to_string(),
                ),
            ],
        );
        assert_eq!(env2[0].1, "company_token");
        assert!(
            fs::read_to_string(&log2)
                .unwrap()
                .ends_with("animaworks-dev-team\n")
        );
    }

    #[test]
    fn global_resolver_locates_fake_gh_on_search_path() {
        let tmp = tempfile::tempdir().unwrap();
        let anima = anima_dir(tmp.path(), Some("fs"));
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let log = tmp.path().join("gh.log");
        fake_gh(&bin, "gh", &script_with_log(&log, "path_token"));
        let account = format!("cyc2-path-{}", tmp.path().display());
        let env = resolve_github_token_env(
            &anima,
            &[("fs".to_string(), account.clone())],
            Some(&bin.to_string_lossy()),
        );
        assert_eq!(
            env,
            vec![("GH_TOKEN".to_string(), "path_token".to_string())]
        );
        assert!(
            fs::read_to_string(&log)
                .unwrap()
                .ends_with(&format!("{account}\n"))
        );
    }
}
