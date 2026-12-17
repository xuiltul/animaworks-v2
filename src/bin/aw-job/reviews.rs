use super::*;
use github::{gh, valid};
use std::collections::BTreeSet;
pub(super) fn projects<T: Send>(
    cfg: &Value,
    job: impl Fn(&str) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let repos = cfg["projects"].as_array().context("projects")?;
    ensure!((1..=16).contains(&repos.len()), "invalid projects");
    valid(field(cfg, "organization")?)?;
    std::thread::scope(|s| {
        let handles = repos
            .iter()
            .map(|v| s.spawn(|| job(valid(v.as_str().context("project")?)?)))
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|h| h.join().map_err(|_| anyhow::anyhow!("project worker"))?)
            .collect()
    })
}
const FIELDS: &str = r#"number url isDraft headRefOid author{login} labels(first:20){nodes{name}}
 reviews(last:40,author:$reviewer){nodes{state submittedAt commit{oid} body}}
 commits(last:1){nodes{commit{committedDate checkSuites(first:40){nodes{createdAt}}
 statusCheckRollup{state contexts(first:100){nodes{__typename
 ... on CheckRun{name status conclusion completedAt}
 ... on StatusContext{context state createdAt}}}}}}}"#;
fn pulls(cfg: &Value, repo: &str, since: Option<&str>) -> Result<Vec<Value>> {
    let owner = field(cfg, "organization")?;
    let reviewer = field(cfg, "reviewer")?;
    let mut out = vec![];
    let mut after = String::new();
    for _ in 0..100 {
        let (route, args) = if let Some(date) = since {
            (
                "search(type:ISSUE,query:$key,first:25,after:$after){pageInfo{hasNextPage endCursor} nodes{... on PullRequest{FIELDS}}}",
                format!("repo:{owner}/{repo} is:pr is:merged merged:>={date}"),
            )
        } else {
            (
                "repository(owner:$owner,name:$key){pullRequests(states:[OPEN],first:25,after:$after){pageInfo{hasNextPage endCursor} nodes{FIELDS}}}",
                repo.to_string(),
            )
        };
        let extra = if since.is_none() {
            ",$owner:String!"
        } else {
            ""
        };
        let query = format!(
            "query=query($key:String!,$reviewer:String!,$after:String{extra}){{{}}}",
            route.replace("FIELDS", FIELDS)
        );
        let key = format!("key={args}");
        let who = format!("reviewer={reviewer}");
        let org = format!("owner={owner}");
        let cursor = format!("after={after}");
        let mut args = vec!["api", "graphql", "-f", &query, "-f", &key, "-f", &who];
        if since.is_none() {
            args.extend(["-f", &org])
        }
        if !after.is_empty() {
            args.extend(["-f", &cursor])
        }
        let r = gh(&args)?;
        ensure!(r["errors"].is_null(), "graphql errors");
        let c = if since.is_some() {
            &r["data"]["search"]
        } else {
            &r["data"]["repository"]["pullRequests"]
        };
        out.extend(
            c["nodes"]
                .as_array()
                .context("pulls")?
                .iter()
                .filter(|v| !v.is_null())
                .cloned(),
        );
        let page = &c["pageInfo"];
        if !page["hasNextPage"].as_bool().context("page")? {
            ensure!(since.is_none() || out.len() < 1000, "search limit");
            return Ok(out);
        }
        after = field(page, "endCursor")?.into();
    }
    anyhow::bail!("too many pages")
}
fn nodes(v: &Value) -> impl Iterator<Item = &Value> {
    v["nodes"].as_array().into_iter().flatten()
}
fn date(v: &Value) -> Option<DateTime<FixedOffset>> {
    parse_time(v.as_str()?).ok()
}
fn contains(list: &Value, s: &str) -> bool {
    list.as_array().is_some_and(|a| a.iter().any(|x| x == s))
}
fn facts(cfg: &Value, p: &Value) -> Result<(Option<&'static str>, String, Option<i64>)> {
    let head = field(p, "headRefOid")?;
    let commit = &p["commits"]["nodes"][0]["commit"];
    let pushed = nodes(&commit["checkSuites"])
        .filter_map(|x| date(&x["createdAt"]))
        .min()
        .or_else(|| date(&commit["committedDate"]));
    let roll = &commit["statusCheckRollup"];
    let mut done = None;
    let mut running = false;
    let mut failures = BTreeSet::new();
    for c in nodes(&roll["contexts"]) {
        done = done.max(date(&c["completedAt"]).or_else(|| date(&c["createdAt"])));
        running |= c["__typename"] == "CheckRun" && c["status"] != "COMPLETED";
        if matches!(
            c["conclusion"].as_str().or_else(|| c["state"].as_str()),
            Some(
                "FAILURE"
                    | "TIMED_OUT"
                    | "CANCELLED"
                    | "ACTION_REQUIRED"
                    | "STARTUP_FAILURE"
                    | "ERROR"
            )
        ) {
            failures.insert(
                c["name"]
                    .as_str()
                    .or_else(|| c["context"].as_str())
                    .context("check")?,
            );
        }
    }
    let draft = p["isDraft"].as_bool().context("draft")?;
    let ci = if roll.is_null() {
        "none".into()
    } else if roll["state"] == "SUCCESS" {
        "green".into()
    } else if running || matches!(roll["state"].as_str(), Some("PENDING" | "EXPECTED")) {
        "pending".into()
    } else if draft
        && !failures.is_empty()
        && failures.iter().all(|s| contains(&cfg["draft_gates"], s))
    {
        "draft-gate".into()
    } else {
        format!(
            "red:{}",
            failures.into_iter().take(3).collect::<Vec<_>>().join(",")
        )
    };
    let ok = matches!(ci.as_str(), "green" | "none" | "draft-gate");
    let mut fresh = nodes(&p["reviews"])
        .filter(|x| x["commit"]["oid"] == head)
        .filter_map(|x| Some((date(&x["submittedAt"])? - pushed?, x)))
        .filter(|(d, _)| *d > chrono::Duration::zero())
        .collect::<Vec<_>>();
    fresh.sort_by_key(|x| x.0);
    let author = p["author"]["login"].as_str().unwrap_or("ghost");
    let team = contains(&cfg["team"], author);
    let rule = if author == field(cfg, "reviewer")? {
        None
    } else if let Some((_, last)) = fresh.last() {
        let body = last["body"].as_str().unwrap_or("");
        (last["state"] == "COMMENTED"
            && ok
            && done > date(&last["submittedAt"])
            && !body.trim_start().starts_with("## 仮承認")
            && body
                .chars()
                .take(300)
                .collect::<String>()
                .contains(field(cfg, "signature")?))
        .then_some("R2")
    } else if !team && !draft {
        Some("R1")
    } else if team && ok {
        Some("R3")
    } else {
        None
    };
    Ok((rule, ci, fresh.first().map(|x| x.0.num_seconds())))
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    let since = match args {
        [] => None,
        [k, n] if k == "--latency" => {
            let days = n.parse::<i64>()?;
            ensure!((1..=365).contains(&days), "invalid days");
            Some(
                (now(cfg)? - chrono::Duration::days(days))
                    .format("%F")
                    .to_string(),
            )
        }
        _ => anyhow::bail!("unexpected arguments"),
    };
    let reviewer = valid(field(cfg, "reviewer")?)?;
    ensure!(
        gh(&["api", "user"])?["login"]
            .as_str()
            .is_some_and(|login| login.eq_ignore_ascii_case(reviewer)),
        "wrong reviewer"
    );
    let hold = path(cfg, "hold")?;

    let held = if since.is_none() && hold.try_exists()? {
        fs::read_to_string(hold)?
    } else {
        String::new()
    };
    let mut lines = projects(cfg, |repo| {
        let mut rows = vec![];
        let mut waits = vec![];
        let mut missing = 0;
        for p in pulls(cfg, repo, since.as_deref())? {
            let (tag, ci, delay) = facts(cfg, &p)?;
            let num = p["number"].as_u64().context("number")?;
            let id = format!("{repo}#{num}");
            let head = field(&p, "headRefOid")?;
            let author = p["author"]["login"].as_str().unwrap_or("ghost");
            if since.is_some() {
                if let Some(n) = delay {
                    waits.push((n, num, author.to_owned()))
                } else {
                    missing += 1
                }
            } else if let Some(tag) = tag
                && !held.lines().any(|l| {
                    let mut f = l.split('\t').map(str::trim);
                    f.next() == Some(&id) && f.next() == Some(head)
                })
            {
                let labels = nodes(&p["labels"])
                    .filter_map(|v| v["name"].as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                rows.push(format!(
                    "{tag} {id} head={head} author={author} draft={} ci={ci} labels={} {}",
                    if p["isDraft"] == true { "yes" } else { "no" },
                    if labels.is_empty() { "-" } else { &labels },
                    field(&p, "url")?
                ));
            }
        }
        if since.is_some() {
            waits.sort_by(|a, b| b.cmp(a));
            let n = waits.len();
            let detail = if n == 0 {
                format!("merge {missing} 本・最後の HEAD へのレビューなし {missing} 本")
            } else {
                let slow = waits
                    .iter()
                    .take(3)
                    .map(|(s, num, a)| format!("#{num}（{:.1}h・{a}）", *s as f64 / 3600.))
                    .collect::<Vec<_>>()
                    .join("・");
                format!(
                    "{n} 本・中央値 {:.1}h・最大 {:.1}h・最後の HEAD へのレビューなし {missing} 本・遅い順 {slow}",
                    (waits[n / 2].0 + waits[(n - 1) / 2].0) as f64 / 7200.,
                    waits[0].0 as f64 / 3600.
                )
            };
            rows.push(format!("- {repo}: {detail}"));
        }
        Ok(rows)
    })?
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    if let Some(d) = since {
        println!(
            "レビュー待ち時間（{d} 以降に merge・最後の HEAD の push から {reviewer} の最初のレビューまで）"
        )
    } else {
        lines.sort()
    }
    if lines.is_empty() {
        println!("REVIEW_QUEUE_EMPTY")
    } else {
        println!("{}", lines.join("\n"))
    }
    Ok(())
}
#[test]
fn fresh_review_requires_same_commit_after_push() -> Result<()> {
    let c = json!({"team":["team"],"reviewer":"review","signature":"signed"});
    let mut p = json!({"author":{"login":"team"},"headRefOid":"new","isDraft":false,"commits":{"nodes":[{"commit":{"committedDate":"2026-01-01T10:00:00Z"}}]},"reviews":{"nodes":[{"commit":{"oid":"old"},"submittedAt":"2026-01-01T11:00:00Z"}]}});
    assert_eq!(facts(&c, &p)?.0, Some("R3"));
    p["reviews"]["nodes"][0]["commit"]["oid"] = json!("new");
    let result = facts(&c, &p)?;
    assert_eq!(result.0, None);
    assert_eq!(result.2, Some(3600));
    Ok(())
}
