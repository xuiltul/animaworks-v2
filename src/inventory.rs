// Offline migration audit. Do not export command lines, arguments, or paths.
use crate::{commands, data};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};

fn classify(command: &str) -> &'static str {
    let Some(words) = shlex::split(command) else {
        return "review";
    };
    let mut script = false;
    for word in words {
        let token =
            word.trim_matches(|c: char| matches!(c, ';' | '(' | ')' | '|' | '&' | '"' | '\''));
        let base = token.rsplit('/').next().unwrap_or_default();
        if base.ends_with(".py")
            || base.ends_with(".pyw")
            || base.starts_with("python")
            || matches!(
                base,
                "uv" | "uvx" | "pip" | "pip3" | "poetry" | "animaworks" | "animaworks-tool"
            )
        {
            return "python-or-v1";
        }
        script |= base.ends_with(".sh") || matches!(base, "sh" | "zsh" | "bash" | "source");
    }
    if script { "shell-review" } else { "review" }
}

pub fn inspect(root: &Path) -> Result<Value> {
    let dir = root.join("run/cron-v2");
    let approved = fs::read_to_string(dir.join("approved")).unwrap_or_default();
    let mut counts = BTreeMap::new();
    let mut jobs = vec![];
    for p in data::profiles(root)?.values() {
        for (i, j) in data::jobs(p)?.iter().enumerate() {
            let class = if j.kind == "command" {
                classify(&j.command)
            } else {
                "model-review"
            };
            *counts.entry(class).or_insert(0usize) += 1;
            let digest = commands::digest(&p.name, j);
            let route = if !p.enabled {
                "disabled"
            } else if j.kind == "llm" {
                "model"
            } else if crate::policy::command(p, &j.command).is_err() {
                "denied"
            } else {
                match crate::native::command(root, p, j) {
                    Ok(Some(_)) => "native",
                    Ok(None) => "original",
                    Err(_) => "blocked",
                }
            };
            jobs.push(json!({"route":route,"owner":p.name,"number":i+1,"class":class,"approved":approved.lines().any(|s|s==digest),"valid_schedule":j.timer().is_ok()}));
        }
    }
    Ok(json!({"counts":counts,"total":jobs.len(),"jobs":jobs}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_review() {
        assert_eq!(
            classify("cd example && /usr/bin/python3 hello"),
            "python-or-v1"
        );
        assert_eq!(classify("'/a b/run.py' --help"), "python-or-v1");
        assert_eq!(classify("bash check.sh"), "shell-review");
        assert_eq!(classify("printf hello"), "review");
    }
}
