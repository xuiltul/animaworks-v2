use super::*;
use chrono::{Datelike, Timelike, Weekday};
use github::{api, valid};
use regex::Regex;

pub(super) fn latest(data: &Value) -> Result<(&str, &str)> {
    let re = Regex::new(r"^refs/heads/Release/0\.(\d+)$")?;
    let (_, branch, item) = data
        .as_array()
        .context("refs")?
        .iter()
        .filter_map(|r| {
            let branch = r["ref"].as_str()?;
            Some((
                re.captures(branch)?[1].parse::<u64>().ok()?,
                branch.strip_prefix("refs/heads/")?,
                r,
            ))
        })
        .max_by_key(|v| v.0)
        .context("release branch")?;
    let sha = field(&item["object"], "sha")?;
    ensure!(
        sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid sha"
    );
    Ok((branch, sha))
}
pub(super) fn migrated(cfg: &Value, repo: &str) -> Result<String> {
    let refs = api(&format!("repos/{repo}/git/matching-refs/heads/Release/0."))?;
    let (branch, sha) = latest(&refs)?;
    let key = field(cfg, "key_path")?;
    for component in key.split('/') {
        valid(component)?;
    }
    let data = api(&format!("repos/{repo}/contents/{key}?ref={sha}"))?;
    let mut child = tokio::process::Command::new("git");
    child
        .env_remove("GH_TOKEN")
        .args(["hash-object", "--"])
        .arg(path(cfg, "public_key")?);
    let oid = remote::block(host::probe(child, 10))?;
    ensure!(field(&data, "sha")? == oid.trim(), "release key mismatch");
    Ok(format!("{branch} {sha}"))
}
fn requests(cfg: &Value, repo: &str) -> Result<Vec<String>> {
    let who = valid(field(cfg, "assignee")?)?;
    let title = field(cfg, "title")?;
    let re = Regex::new(r"/actions/runs/(\d+)")?;
    let mut lines = vec![];
    for issue in events::pages(
        &format!("repos/{repo}/issues?state=open&assignee={who}"),
        None,
    )? {
        if issue["title"] != title || issue.get("pull_request").is_some() {
            continue;
        }
        let n = issue["number"].as_u64().context("issue number")?;
        let comments = events::pages(&format!("repos/{repo}/issues/{n}/comments"), None)?;
        if comments.iter().any(|v| {
            v["user"]["login"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(who))
        }) {
            continue;
        }
        let url = field(&issue, "html_url")?;
        let Some(cap) = std::iter::once(&issue)
            .chain(&comments)
            .find_map(|e| re.captures(e["body"].as_str()?))
        else {
            lines.push(format!("- #{n} run 番号なし {url}"));
            continue;
        };
        let run = &cap[1];
        let r = api(&format!("repos/{repo}/actions/runs/{run}"))?;
        if r["status"] == "completed" {
            continue;
        }
        let created = parse_time(field(&issue, "created_at")?)?.with_timezone(&jst());
        let left = 60 - (now(cfg)? - created).num_minutes();
        let actor = r["triggering_actor"]["login"]
            .as_str()
            .or_else(|| r["actor"]["login"].as_str())
            .unwrap_or("?");
        lines.push(format!(
            "- #{n} run={run} branch={} sha={} actor={actor} 依頼 {} JST 残り {left} 分 {url}",
            field(&r, "head_branch")?,
            field(&r, "head_sha")?.chars().take(10).collect::<String>(),
            created.format("%m/%d %R")
        ))
    }
    Ok(lines)
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let t = now(cfg)?;
    let p = path(cfg, "marker")?;
    let repo = github::repo(cfg)?;
    if !p.try_exists()? {
        let expected = valid(field(cfg, "assignee")?)?;
        ensure!(
            github::gh(&["api", "user"])?["login"]
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case(expected)),
            "unexpected approval monitor account"
        );
        if t.weekday() == Weekday::Tue
            && t.hour() >= 5
            && t.minute() == 0
            && cfg.get("as_of").is_none()
            && let Ok(line) = migrated(cfg, &repo)
        {
            atomic(&p, line.as_bytes())?;
        } else {
            let errors = path(cfg, "errors")?;
            match requests(cfg, &repo) {
                Ok(rows) => {
                    if errors.try_exists()? {
                        fs::remove_file(errors)?
                    }
                    if !rows.is_empty() {
                        println!(
                            "Terraform apply 承認待ち {} 件\n{}",
                            rows.len(),
                            rows.join("\n")
                        );
                        return Ok(());
                    }
                }
                Err(_) => {
                    let n = if errors.try_exists()? {
                        fs::read_to_string(&errors)?
                            .trim()
                            .parse::<u64>()?
                            .saturating_add(1)
                    } else {
                        1
                    };
                    atomic(&errors, n.to_string().as_bytes())?;
                    if n == 3 || n % 12 == 0 {
                        println!("TFA_ERROR 承認の依頼を {n} 回続けて確認できません");
                        return Ok(());
                    }
                }
            }
        }
    }
    println!("TFA_NONE");
    Ok(())
}
#[test]
fn numeric_release_only() -> Result<()> {
    let refs = json!([{"ref":"refs/heads/Release/0.9"},{"ref":"refs/heads/Release/0.12","object":{"sha":"a".repeat(40)}},{"ref":"refs/heads/Release/0.13-old"}]);
    assert_eq!(latest(&refs)?.0, "Release/0.12");
    Ok(())
}
