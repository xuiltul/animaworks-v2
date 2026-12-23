//! GitHub external tasks collector ported from v1 `sources/github.py`.
use super::{ExternalTask, SourceError, SourceResult, TaskSource};
use crate::rt::comms::external::env_value;
use chrono::{DateTime, FixedOffset};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PR_PRIORITY: i64 = 90;
const ISSUE_PRIORITY: i64 = 75;
const SEARCH_LIMIT: &str = "30";
const JSON_FIELDS: &str = "number,title,url,createdAt,updatedAt,repository";
const DEFAULT_GH_BIN: &str = "gh";

pub struct GithubSource {
    gh_bin: String,
}

impl GithubSource {
    pub fn new(_data_dir: &Path, env: &BTreeMap<String, String>) -> Self {
        Self {
            gh_bin: env_value(env, "ANIMAWORKS_GH_BIN")
                .unwrap_or_else(|| DEFAULT_GH_BIN.to_string()),
        }
    }

    pub fn with_bin(bin: impl Into<String>) -> Self {
        Self { gh_bin: bin.into() }
    }

    fn run(&self, args: &[&str], timeout: Duration) -> Result<(i32, String, String), String> {
        let mut child = Command::new(&self.gh_bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", self.gh_bin))?;
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if start.elapsed() > timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("{} timed out", self.gh_bin));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(format!("waiting for {} failed: {e}", self.gh_bin)),
            }
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("collecting {} output failed: {e}", self.gh_bin))?;
        let code = output.status.code().unwrap_or(1);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        Ok((code, stdout, stderr))
    }

    fn ensure_gh(&self) -> SourceResult<()> {
        match self.run(&["auth", "status"], Duration::from_secs(10)) {
            Ok((0, _, _)) => Ok(()),
            Ok((_, _, stderr)) => Err(SourceError::credential_missing(format!(
                "gh auth status failed: {}",
                stderr.trim()
            ))),
            Err(err) => Err(SourceError::credential_missing(err)),
        }
    }

    fn run_gh_json(&self, args: &[&str]) -> SourceResult<Vec<Value>> {
        let full: Vec<&str> = std::iter::once("gh").chain(args.iter().copied()).collect();
        // v1 builds argv as ["gh", *args] then calls subprocess.run. Our
        // `self.gh_bin` may be an overridden binary path, so pass args directly.
        let _ = full;
        let (code, stdout, stderr) = self
            .run(args, Duration::from_secs(30))
            .map_err(SourceError::collection_failed)?;
        if code != 0 {
            return Err(SourceError::collection_failed(format!(
                "gh command failed (rc={code}): {}",
                stderr.trim()
            )));
        }
        if stdout.trim().is_empty() {
            return Ok(Vec::new());
        }
        let value: Value = serde_json::from_str(&stdout)
            .map_err(|e| SourceError::collection_failed(format!("gh JSON parse failed: {e}")))?;
        match value {
            Value::Array(items) => Ok(items),
            _ => Err(SourceError::collection_failed(
                "gh returned non-list JSON".to_string(),
            )),
        }
    }

    fn collect_review_prs(&self) -> SourceResult<Vec<ExternalTask>> {
        let args = [
            "search",
            "prs",
            "--review-requested=@me",
            "--state=open",
            "--json",
            JSON_FIELDS,
            "--limit",
            SEARCH_LIMIT,
        ];
        let items = self.run_gh_json(&args)?;
        let mut tasks = Vec::new();
        for item in &items {
            let Some(number) = item.get("number") else {
                continue;
            };
            if number.is_null() {
                continue;
            }
            let repo_name = repo_name(item.get("repository"));
            let repo_id = repo_id_part(item.get("repository"));
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let url = item.get("url").and_then(Value::as_str);
            let created = item
                .get("createdAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| item.get("updatedAt").and_then(Value::as_str))
                .unwrap_or("");
            let updated = item
                .get("updatedAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| item.get("createdAt").and_then(Value::as_str))
                .unwrap_or("");
            tasks.push(ExternalTask {
                id: format!("github-pr-{repo_id}-{}", value_to_display(number)),
                title: format!("{repo_name} #{}: {title}", value_to_display(number)),
                status: "open".to_string(),
                source_type: "github".to_string(),
                source_icon: "github".to_string(),
                source_url: url.map(str::to_string),
                created_at: created.to_string(),
                last_updated_at: updated.to_string(),
                priority: PR_PRIORITY,
            });
        }
        Ok(tasks)
    }

    fn collect_assigned_issues(&self) -> SourceResult<Vec<ExternalTask>> {
        let args = [
            "search",
            "issues",
            "--assignee=@me",
            "--state=open",
            "--json",
            JSON_FIELDS,
            "--limit",
            SEARCH_LIMIT,
        ];
        let items = self.run_gh_json(&args)?;
        let mut tasks = Vec::new();
        for item in &items {
            let Some(number) = item.get("number") else {
                continue;
            };
            if number.is_null() {
                continue;
            }
            let url = item.get("url").and_then(Value::as_str);
            if url.is_some_and(|u| u.contains("/pull/")) {
                continue;
            }
            let repo_name = repo_name(item.get("repository"));
            let repo_id = repo_id_part(item.get("repository"));
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let created = item
                .get("createdAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| item.get("updatedAt").and_then(Value::as_str))
                .unwrap_or("");
            let updated = item
                .get("updatedAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| item.get("createdAt").and_then(Value::as_str))
                .unwrap_or("");
            tasks.push(ExternalTask {
                id: format!("github-issue-{repo_id}-{}", value_to_display(number)),
                title: format!("{repo_name} #{}: {title}", value_to_display(number)),
                status: "open".to_string(),
                source_type: "github".to_string(),
                source_icon: "github".to_string(),
                source_url: url.map(str::to_string),
                created_at: created.to_string(),
                last_updated_at: updated.to_string(),
                priority: ISSUE_PRIORITY,
            });
        }
        Ok(tasks)
    }
}

impl TaskSource for GithubSource {
    fn collect(&self, _now: DateTime<FixedOffset>) -> SourceResult<Vec<ExternalTask>> {
        self.ensure_gh()?;
        let mut tasks = self.collect_review_prs()?;
        tasks.extend(self.collect_assigned_issues()?);
        Ok(tasks)
    }
}

fn value_to_display(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn repo_dict(item: &Value) -> Option<&serde_json::Map<String, Value>> {
    match item {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn repo_name(repo: Option<&Value>) -> String {
    match repo {
        Some(Value::Object(map)) => map
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                map.get("nameWithOwner")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .map(str::to_string)
            .unwrap_or_else(|| "unknown".to_string()),
        Some(Value::String(s)) if !s.is_empty() => s
            .rsplit_once('/')
            .map(|(_, leaf)| leaf.to_string())
            .unwrap_or_else(|| s.clone()),
        _ => "unknown".to_string(),
    }
}

fn repo_id_part(repo: Option<&Value>) -> String {
    let rendered = match repo {
        Some(value @ Value::Object(map)) => {
            let _ = repo_dict(value);
            map.get("nameWithOwner")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    map.get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .map(str::to_string)
        }
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    match rendered {
        Some(text) => text.replace('/', "-"),
        None => "unknown".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_helpers_match_python_fallbacks() {
        assert_eq!(repo_name(None), "unknown");
        let repo = serde_json::json!({"nameWithOwner": "org/team-repo"});
        assert_eq!(repo_name(Some(&repo)), "org/team-repo");
        let repo_str = serde_json::json!("org/team-repo");
        assert_eq!(repo_name(Some(&repo_str)), "team-repo");
        assert_eq!(repo_id_part(Some(&repo)), "org-team-repo");
        let repo2 = serde_json::json!({"name": "simple"});
        assert_eq!(repo_name(Some(&repo2)), "simple");
        assert_eq!(repo_id_part(Some(&repo2)), "simple");
    }
}
