// Offline migration audit. Do not export command lines, arguments, or paths.
use crate::{commands, data};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};

fn classify(command: &str) -> &'static str {
    let Some(words) = shlex::split(command) else {
        return "review";
    };
    let direct = |args: &[String]| {
        args.first().is_some_and(|v| v.ends_with("/libexec/aw-job"))
            && args.len() >= 3
            && args
                .iter()
                .all(|a| !a.contains([';', '|', '&', '>', '<', '`', '$', '\n']))
    };
    let env_wrapper = words.len() >= 8
        && words[0] == "/usr/bin/env"
        && words[1].split_once('=').is_some_and(|(k, v)| {
            k == "BEEPER_ACCESS_TOKEN"
                && v.starts_with("op://")
                && v.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_/:.-".contains(&c))
        })
        && words[2].ends_with("/opsa")
        && words[3] == "run"
        && words[4] == "--"
        && direct(&words[5..])
        && words[6] == "beeper";
    if env_wrapper
        || direct(&words)
        || words.first().is_some_and(|v| v.ends_with("/opsa"))
            && words.get(1).is_some_and(|v| v == "run")
            && words.get(2).is_some_and(|v| v.starts_with("--env-file="))
            && words.get(3).is_some_and(|v| v == "--")
            && direct(&words[4..])
    {
        return "aw-job";
    }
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
    let mut coverage = BTreeMap::new();
    for row in &jobs {
        if row["class"] == "model-review" {
            continue;
        }
        let key = match row["route"].as_str() {
            Some("disabled") => "disabled",
            Some("denied" | "blocked") => "blocked",
            Some("native") => "bound",
            Some("original") if row["class"] == "aw-job" => "direct",
            _ => "remaining",
        };
        *coverage.entry(key).or_insert(0usize) += 1;
    }
    Ok(json!({"counts":counts,"total":jobs.len(),"commands":coverage,"jobs":jobs}))
}

// Look back across a completed observation window. A zero exit is evidence
// of execution only. The operator still has to verify the business result.
pub fn observe(root: &Path) -> Result<()> {
    use chrono::{Duration, Local};
    use std::io::{BufRead, BufReader};
    let now = Local::now();
    let cutoff = now - Duration::minutes(10);
    let mut out = Vec::new();
    for p in data::profiles(root)?.values() {
        let mut by_day = BTreeMap::new();
        for (index, j) in data::jobs(p)?.iter().enumerate() {
            if j.kind != "command" {
                continue;
            }
            let timer = j.timer()?;
            let mut slots = timer.after(&cutoff);
            let Some(start) = slots.next_back() else {
                anyhow::bail!("missing slot")
            };
            let end = timer
                .after(&start)
                .next()
                .map_or(cutoff, |n| n.min(start + Duration::minutes(10)));
            let mut runs = 0;
            let mut good = 0;
            let mut changed = 0;
            let mut invalid = 0;
            let mut day = start.date_naive();
            while day <= (end - Duration::milliseconds(1)).date_naive() {
                if let std::collections::btree_map::Entry::Vacant(e) = by_day.entry(day) {
                    let file = p.dir.join(format!("activity_log/{day}.jsonl"));
                    let mut events = Vec::new();
                    let mut errors = 0;
                    if file.try_exists()? {
                        anyhow::ensure!(
                            file.is_file() && file.canonicalize()? == file,
                            "invalid history path"
                        );
                        for line in BufReader::new(fs::File::open(file)?).lines() {
                            let line = line?;
                            if !line.contains("cron_executed") {
                                continue;
                            }
                            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                                errors += 1;
                                continue;
                            };
                            if v["type"] != "cron_executed" {
                                continue;
                            }
                            let Some(stamp) = v["ts"]
                                .as_str()
                                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                            else {
                                errors += 1;
                                continue;
                            };
                            events.push((stamp, v));
                        }
                    } else {
                        errors += 1
                    }
                    e.insert((events, errors));
                }
                let (events, errors) = &by_day[&day];
                invalid += errors;
                for (stamp, v) in events {
                    let meta = &v["meta"];
                    if *stamp < start || *stamp >= end || meta["task_name"] != j.name {
                        continue;
                    }
                    if meta.get("command").is_none() && meta["status"].is_string() {
                        continue;
                    }
                    if meta["command"] != j.command {
                        changed += 1;
                        continue;
                    }
                    runs += 1;
                    if meta["exit_code"] == 0 {
                        good += 1
                    }
                }
                day += Duration::days(1);
            }
            out.push(json!({"digest":commands::digest(&p.name,j),"number":index+1,"enabled":p.enabled,"start":start.to_rfc3339(),"end":end.to_rfc3339(),"next":j.next(),"runs":runs,"exit_zero":good,"changed":changed,"invalid":invalid,"review":"pending"}));
        }
    }
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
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
        assert_eq!(
            classify(
                "/usr/bin/env BEEPER_ACCESS_TOKEN=op://v/i/f /opt/opsa run -- /opt/libexec/aw-job beeper cfg"
            ),
            "aw-job"
        );
        assert_ne!(
            classify(
                "/usr/bin/env BEEPER_ACCESS_TOKEN=op://v/i/f /opt/opsa run -- /opt/libexec/aw-job beeper cfg && true"
            ),
            "aw-job"
        );
        assert_eq!(
            classify("/opt/opsa run --env-file=/a -- /opt/libexec/aw-job mail-sheet cfg --apply"),
            "aw-job"
        );
        assert_ne!(classify("echo /opt/libexec/aw-job x cfg"), "aw-job");
        assert_ne!(
            classify("/opt/libexec/aw-job x cfg && python old.py"),
            "aw-job"
        );
    }
}
