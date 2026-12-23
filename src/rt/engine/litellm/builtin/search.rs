//! Grep / Glob tools ported from v1 `core/tooling/handler_files.py`.
use super::{ToolContext, arg_str, error_result};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const GREP_MAX_MATCHES: usize = 200;
const GLOB_MAX_ENTRIES: usize = 500;

fn matches_recursive_pattern(relative: &Path, pattern: &str) -> bool {
    if pattern.is_empty() {
        return true;
    }
    let rel = relative.to_string_lossy();
    if crate::rt::engine::litellm::config::glob_match(&rel, pattern) {
        return true;
    }
    let mut p = pattern.to_string();
    while let Some(rest) = p.strip_prefix("**/") {
        p = rest.to_string();
        if crate::rt::engine::litellm::config::glob_match(&rel, &p) {
            return true;
        }
    }
    if !pattern.contains('/')
        && let Some(name) = relative.file_name().and_then(|n| n.to_str())
    {
        return crate::rt::engine::litellm::config::glob_match(name, pattern);
    }
    false
}

fn collect_tree(root: &Path, pattern: &str, ctx: &ToolContext<'_>, out: &mut Vec<PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let candidate = entry.path();
            if ctx.check_file(&candidate, false).is_some() {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                dirs.push(candidate.clone());
            }
            let Ok(rel) = candidate.strip_prefix(root) else {
                continue;
            };
            if pattern.is_empty() || matches_recursive_pattern(rel, pattern) {
                out.push(candidate);
            }
        }
        dirs.sort();
        for dir in dirs.into_iter().rev() {
            stack.push(dir);
        }
    }
}

pub fn grep(ctx: &ToolContext<'_>, args: &Value) -> String {
    let pattern_str = arg_str(args, "pattern");
    if pattern_str.is_empty() {
        return error_result(
            "InvalidArguments",
            "pattern is required",
            None,
            "Provide a regex pattern to search for",
        );
    }
    let regex = match regex::Regex::new(pattern_str) {
        Ok(r) => r,
        Err(e) => {
            return error_result(
                "InvalidArguments",
                &format!("Invalid regex: {e}"),
                None,
                "Use a valid Python regex pattern",
            );
        }
    };
    let path_str = arg_str(args, "path");
    let search_path = if path_str.is_empty() {
        ctx.anima_dir.to_path_buf()
    } else {
        ctx.resolve_path(path_str)
    };
    if let Some(err) = ctx.check_file(&search_path, false) {
        return err;
    }
    if !search_path.exists() {
        return error_result(
            "FileNotFound",
            &format!("Path not found: {}", search_path.display()),
            None,
            "Use list_directory to find the correct path",
        );
    }
    let glob_pattern = arg_str(args, "glob");
    let files: Vec<PathBuf> = if search_path.is_file() {
        vec![search_path.clone()]
    } else {
        let mut found = Vec::new();
        collect_tree(&search_path, glob_pattern, ctx, &mut found);
        found
    };
    let mut matches: Vec<String> = Vec::new();
    let mut hit_limit = false;
    'outer: for fpath in files {
        if !fpath.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&fpath) else {
            continue;
        };
        if bytes.iter().take(2048).any(|b| *b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (idx, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                let rel = if search_path.is_dir() {
                    fpath
                        .strip_prefix(&search_path)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| fpath.display().to_string())
                } else {
                    fpath
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| fpath.display().to_string())
                };
                matches.push(format!("{rel}:{}: {}", idx + 1, line.trim_end()));
                if matches.len() >= GREP_MAX_MATCHES {
                    hit_limit = true;
                    break 'outer;
                }
            }
        }
    }
    if matches.is_empty() {
        return format!("No matches for pattern '{pattern_str}'");
    }
    let mut result = matches.join("\n");
    if hit_limit && matches.len() == GREP_MAX_MATCHES {
        result.push_str(&format!("\n(truncated at {GREP_MAX_MATCHES} matches)"));
    }
    result
}

pub fn glob(ctx: &ToolContext<'_>, args: &Value) -> String {
    let pattern = arg_str(args, "pattern");
    if pattern.is_empty() {
        return error_result(
            "InvalidArguments",
            "pattern is required",
            None,
            "Provide a glob pattern (e.g. '**/*.py')",
        );
    }
    let path_str = arg_str(args, "path");
    let dir_path = if path_str.is_empty() {
        ctx.anima_dir.to_path_buf()
    } else {
        ctx.resolve_path(path_str)
    };
    if let Some(err) = ctx.check_file(&dir_path, false) {
        return err;
    }
    if !dir_path.exists() {
        return error_result(
            "FileNotFound",
            &format!("Directory not found: {}", dir_path.display()),
            None,
            "Check the path and try again",
        );
    }
    if !dir_path.is_dir() {
        return error_result(
            "InvalidArguments",
            &format!("Not a directory: {}", dir_path.display()),
            None,
            "Provide a directory path, not a file path",
        );
    }
    let mut items: Vec<PathBuf> = Vec::new();
    collect_tree(&dir_path, pattern, ctx, &mut items);
    items.sort();
    let total = items.len();
    let mut entries = Vec::new();
    for item in items.iter().take(GLOB_MAX_ENTRIES) {
        let suffix = if item.is_dir() { "/" } else { "" };
        let rel = item
            .strip_prefix(&dir_path)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| item.display().to_string());
        entries.push(format!("{rel}{suffix}"));
    }
    if entries.is_empty() {
        return "(empty directory)".to_string();
    }
    let mut result = entries.join("\n");
    if total > GLOB_MAX_ENTRIES {
        result.push_str(&format!(
            "\n(truncated at {GLOB_MAX_ENTRIES} entries, total: {total})"
        ));
    }
    result
}

#[allow(dead_code)]
fn _dedup_check(paths: &[PathBuf]) -> BTreeSet<PathBuf> {
    paths.iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::litellm::config::{Config, ModelConfig};
    use serde_json::json;
    use tempfile::tempdir;

    fn fixture() -> (tempfile::TempDir, Config) {
        let tmp = tempdir().unwrap();
        let data = tmp.path();
        let anima = data.join("animas/alice");
        std::fs::create_dir_all(anima.join("sub")).unwrap();
        std::fs::write(data.join("config.json"), r#"{"credentials":{}}"#).unwrap();
        std::fs::write(
            anima.join("permissions.json"),
            r#"{"commands":{"allow_all":true}}"#,
        )
        .unwrap();
        std::fs::write(anima.join("a.txt"), "alpha\nneedle one\n").unwrap();
        std::fs::write(anima.join("sub/b.txt"), "beta\nneedle two\n").unwrap();
        (tmp, Config::default())
    }

    #[test]
    fn grep_finds_matches_and_glob_relative() {
        let (tmp, cfg) = fixture();
        let anima = tmp.path().join("animas/alice");
        let mc = ModelConfig {
            model: "x".into(),
            ..Default::default()
        };
        let cx = ToolContext {
            anima_dir: &anima,
            data_dir: tmp.path(),
            cwd: &anima,
            config: &cfg,
            model_config: &mc,
            context_window: 128000,
            trigger: "",
            todo: Default::default(),
            runtime_env: crate::rt::engine::run_env::RuntimeEnvContext::from_process_env(),
            request_env: Vec::new(),
        };
        let out = grep(&cx, &json!({"pattern": "needle"}));
        assert_eq!(out, "a.txt:2: needle one\nsub/b.txt:2: needle two");
        let out_g = glob(&cx, &json!({"pattern": "**/*.txt"}));
        assert_eq!(out_g, "a.txt\nsub/b.txt");
        assert!(
            grep(&cx, &json!({"pattern": "["})).contains("\"error_type\":\"InvalidArguments\"")
        );
        assert!(glob(&cx, &json!({"pattern": ""})).contains("\"error_type\":\"InvalidArguments\""));
    }

    #[test]
    fn glob_empty_dir_and_missing_path() {
        let (tmp, cfg) = fixture();
        let anima = tmp.path().join("animas/alice");
        let mc = ModelConfig {
            model: "x".into(),
            ..Default::default()
        };
        let cx = ToolContext {
            anima_dir: &anima,
            data_dir: tmp.path(),
            cwd: &anima,
            config: &cfg,
            model_config: &mc,
            context_window: 128000,
            trigger: "",
            todo: Default::default(),
            runtime_env: crate::rt::engine::run_env::RuntimeEnvContext::from_process_env(),
            request_env: Vec::new(),
        };
        assert_eq!(glob(&cx, &json!({"pattern": "*.md"})), "(empty directory)");
        let out = glob(
            &cx,
            &json!({"pattern": "*", "path": anima.join("nope").to_string_lossy()}),
        );
        assert!(out.contains("Directory not found"));
    }
}
