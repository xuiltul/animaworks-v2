use super::*;
use github::{gh, valid};
use regex::Regex;
use std::collections::BTreeMap;
fn mentions(body: &str, user: &str) -> bool {
    body.to_lowercase()
        .match_indices(&format!("@{}", user.to_lowercase()))
        .any(|(i, m)| {
            body.to_lowercase()[i + m.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '-' && c != '_')
        })
}
fn open(cfg: &Value) -> Result<Vec<Value>> {
    let org = valid(field(cfg, "organization")?)?;
    let author = valid(field(cfg, "author")?)?;
    let since = (now(cfg)? - chrono::Duration::days(90)).format("%F");
    let mut found = BTreeMap::new();
    for f in ["commenter", "is:pr reviewed-by"] {
        for n in 1..=10 {
            let data = gh(&[
                "api",
                "-X",
                "GET",
                "search/issues",
                "-f",
                &format!("q=org:{org} is:open {f}:{author} updated:>={since}"),
                "-f",
                "per_page=100",
                "-f",
                &format!("page={n}"),
            ])?;
            ensure!(
                data["incomplete_results"] == false
                    && data["total_count"].as_u64().is_some_and(|n| n <= 1000),
                "incomplete search"
            );
            let rows = data["items"].as_array().context("items")?;
            for item in rows {
                found.insert(field(item, "html_url")?.to_string(), item.clone());
            }
            if rows.len() < 100 {
                break;
            }
        }
    }
    Ok(found.into_values().collect())
}
fn pending<'a>(cfg: &Value, rows: &'a [Value]) -> Result<Vec<&'a Value>> {
    let author = field(cfg, "author")?;
    let primary = field(cfg, "recipient")?;
    let team = field(cfg, "team")?;
    let decision = Regex::new(field(cfg, "decision")?)?;
    let mut asks = vec![];
    let mut answered = "";
    for e in rows {
        let user = &e["user"]["login"];
        let text = e["body"].as_str().unwrap_or("");
        let t = field(e, "t")?;
        if user == team
            || user == primary
                && (e["kind"] != "comment"
                    || decision.is_match(&text.chars().take(300).collect::<String>())
                    || mentions(text, author))
        {
            answered = t;
            asks.clear()
        }
        if user == author && t > answered && (mentions(text, primary) || mentions(text, team)) {
            asks.push(e)
        }
    }
    Ok(asks)
}
fn handled(ledger: &[Value], key: &str, id: u64, today: &str) -> bool {
    ledger
        .iter()
        .rev()
        .find(|v| {
            v["key"] == key
                && (v["ask_id"] == id
                    || v["ask_id"].as_str().and_then(|s| s.parse::<u64>().ok()) == Some(id))
        })
        .is_some_and(|v| {
            v["ruling"] != "defer" || v["defer_until"].as_str().unwrap_or("9999") > today
        })
}
fn analyze(cfg: &Value, item: &Value, ledger: &[Value]) -> Result<Option<Value>> {
    let repo = field(item, "repository_url")?
        .split_once("/repos/")
        .context("repository")?
        .1;
    let (org, project) = repo.split_once('/').context("project")?;
    ensure!(
        org == field(cfg, "organization")?,
        "unexpected organization"
    );
    valid(project)?;
    let n = item["number"].as_u64().context("issue number")?;
    let key = format!("{repo}#{n}");
    let pr = item.get("pull_request").is_some();
    let mut rows = vec![];
    for (kind, route) in [
        ("comment", format!("issues/{n}/comments")),
        ("review", format!("pulls/{n}/reviews")),
        ("inline", format!("pulls/{n}/comments")),
    ] {
        if !pr && kind != "comment" {
            continue;
        }
        for mut e in events::pages(&format!("repos/{repo}/{route}"), None)? {
            let time = if kind == "review" {
                "submitted_at"
            } else {
                "created_at"
            };
            if e[time].is_null() {
                continue;
            }
            e["t"] = e[time].clone();
            e["kind"] = json!(kind);
            rows.push(e)
        }
    }
    rows.sort_by_cached_key(|e| e["t"].to_string());
    let asks = pending(cfg, &rows)?;
    let Some(last) = asks.last() else {
        return Ok(None);
    };
    let id = last["id"].as_u64().context("event id")?;
    if handled(ledger, &key, id, &now(cfg)?.format("%F").to_string()) {
        return Ok(None);
    }
    if last["kind"] != "review"
        && last["reactions"]["total_count"]
            .as_u64()
            .unwrap_or_default()
            > 0
    {
        let base = if last["kind"] == "comment" {
            "issues"
        } else {
            "pulls"
        };
        if events::pages(
            &format!("repos/{repo}/{base}/comments/{id}/reactions"),
            None,
        )?
        .iter()
        .any(|e| e["user"]["login"] == cfg["recipient"])
        {
            return Ok(None);
        }
    }
    let other = rows
        .iter()
        .any(|e| e["user"]["login"] == cfg["recipient"] && e["t"].as_str() > asks[0]["t"].as_str());
    let body = asks
        .iter()
        .filter_map(|x| x["body"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut hints = vec![];
    for (k, v) in cfg["hints"].as_object().context("hints")? {
        if Regex::new(&format!("(?i){}", v.as_str().context("pattern")?))?.is_match(&body) {
            hints.push(k.as_str())
        }
    }
    if asks.len() >= 2 && !hints.contains(&"催促") {
        hints.insert(0, "催促")
    }
    let recipient = field(cfg, "recipient")?;
    let directed = asks
        .iter()
        .any(|e| mentions(e["body"].as_str().unwrap_or(""), recipient));
    let mut result = json!({
        "key":key,"repo":repo,"number":n,"kind":if pr{"PR"}else{"Issue"},"draft":item["draft"]==true,
        "title":item["title"],"url":item["html_url"],"author":item["user"]["login"],
        "assignees":item["assignees"].as_array().into_iter().flatten().map(|v|&v["login"]).collect::<Vec<_>>(),
        "labels":item["labels"].as_array().into_iter().flatten().map(|v|&v["name"]).collect::<Vec<_>>(),
        "asks":asks.len(),"first_ask_at":asks[0]["t"],"last_ask_at":last["t"],
        "last_ask":{"id":id,"kind":last["kind"],"url":last["html_url"]},
        "status":if other{cfg["indirect_status"].as_str().unwrap_or("indirect_reply")}else{"waiting"},
        "hidden":null,"hints":hints,
    });
    let flag = cfg["recipient_flag"].as_str().unwrap_or("to_recipient");
    ensure!(
        flag.starts_with("to_") && data_key(flag),
        "invalid recipient flag"
    );
    result[flag] = json!(directed);
    let mut text = format!(
        "# {key} {}\n- URL: {}\n- 状態: {}\n",
        field(item, "title")?,
        field(item, "html_url")?,
        field(&result, "status")?
    );
    text.push_str("\n## 本文（先頭 4000 字）\n");
    quoted(&mut text, item, 4000);
    text.push_str("\n## 直前のやりとり\n");
    let prior = rows
        .iter()
        .filter(|e| {
            let user = e["user"]["login"].as_str().unwrap_or("");
            e["t"].as_str() < asks[0]["t"].as_str()
                && !user.ends_with("[bot]")
                && user != "coderabbitai"
        })
        .rev()
        .take(4)
        .collect::<Vec<_>>();
    for e in prior.into_iter().rev() {
        event(&mut text, e, 1500)?;
    }
    text.push_str("\n## 返事待ちの問い合わせ（全文）\n");
    for e in asks {
        event(&mut text, e, usize::MAX)?;
    }
    if other {
        text.push_str("\n## その後のコメント\n");
        for e in rows.iter().filter(|e| {
            e["user"]["login"] == recipient && e["t"].as_str() > result["first_ask_at"].as_str()
        }) {
            event(&mut text, e, 3000)?;
        }
    }
    result["_thread"] = json!(text);
    Ok(Some(result))
}
fn data_key(s: &str) -> bool {
    s.len() < 80 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
fn quoted(out: &mut String, v: &Value, limit: usize) {
    let body = v["body"]
        .as_str()
        .unwrap_or("")
        .chars()
        .take(limit)
        .collect::<String>();
    let fence = "~".repeat(
        4.max(
            body.lines()
                .map(|l| l.trim_start().chars().take_while(|c| *c == '~').count() + 1)
                .max()
                .unwrap_or(0),
        ),
    );
    out.push_str(&format!("{fence}text\n{}\n{fence}\n", body.trim_end()))
}
fn event(out: &mut String, v: &Value, limit: usize) -> Result<()> {
    let url = field(v, "html_url")?;
    ensure!(
        url.starts_with("https://github.com/") && !url.contains(['\n', '\r']),
        "invalid link"
    );
    let at = parse_time(field(v, "t")?)?.with_timezone(&jst());
    out.push_str(&format!(
        "### {} {} {} id={} {url}\n",
        at.format("%m/%d %H:%M"),
        v["user"]["login"].as_str().unwrap_or("-"),
        field(v, "kind")?,
        v["id"]
    ));
    quoted(out, v, limit);
    Ok(())
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let dir = path(cfg, "output")?;
    let p = path(cfg, "ledger")?;
    let ledger = if p.try_exists()? {
        fs::read_to_string(p)?
            .lines()
            .filter(|s| !s.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<Vec<_>, _>>()?
    } else {
        vec![]
    };
    let mut rows = vec![];
    let issues = open(cfg)?;
    for batch in issues.chunks(8) {
        let result = std::thread::scope(|s| {
            let tasks = batch
                .iter()
                .map(|it| s.spawn(|| analyze(cfg, it, &ledger)))
                .collect::<Vec<_>>();
            tasks
                .into_iter()
                .map(|h| h.join().map_err(|_| anyhow::anyhow!("inbox worker"))?)
                .collect::<Result<Vec<_>>>()
        })?;
        rows.extend(result.into_iter().flatten())
    }
    rows.sort_by_cached_key(|r| {
        (
            std::cmp::Reverse(r["asks"].as_u64()),
            r["first_ask_at"].to_string(),
        )
    });
    let threads = dir.join("threads");
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&threads)?;
    let mut body = String::from("|対象|状態|件数|初回|\n|---|---|---|---|\n");
    for x in &mut rows {
        let filename = threads.join(format!(
            "{}-{}.md",
            field(x, "repo")?.split_once('/').context("repository")?.1,
            x["number"]
        ));
        let text = x
            .as_object_mut()
            .context("row")?
            .remove("_thread")
            .context("thread")?;
        let text = text.as_str().context("thread text")?;
        atomic(&filename, text.as_bytes())?;
        x["thread_file"] = json!(filename);
        body += &format!(
            "|{}|{}|{}|{}|\n",
            field(x, "key")?,
            field(x, "status")?,
            x["asks"],
            field(x, "first_ask_at")?
        );
    }
    atomic(&dir.join("items.json"), &serde_json::to_vec(&rows)?)?;
    atomic(&dir.join("items.md"), body.as_bytes())?;
    if rows.is_empty() {
        println!("OK")
    } else {
        println!(
            "新着あり。{} の一覧と threads/ を確認してください。対象スレッド {} 本、要確認 {} 件",
            dir.join("items.md").display(),
            issues.len(),
            rows.len()
        )
    }
    Ok(())
}
#[test]
fn answers_and_defer() -> Result<()> {
    let cfg = json!({"author":"ask","team":"group","recipient":"owner","decision":"decision"});
    let a = json!({"user":{"login":"ask"},"body":"@Owner check","t":"01"});
    let b = json!({"user":{"login":"owner"},"kind":"comment","body":"@ask-team","t":"02"});
    let c = json!({"user":{"login":"group"},"t":"03"});
    assert_eq!(pending(&cfg, &[a.clone(), b.clone()])?.len(), 1);
    assert!(pending(&cfg, &[a, b, c])?.is_empty());
    let ledger = [json!({"key":"a","ask_id":"1","ruling":"defer","defer_until":"2026-02-02"})];
    assert!(handled(&ledger, "a", 1, "2026-02-01"));
    assert!(!handled(&ledger, "a", 1, "2026-02-02"));
    Ok(())
}

#[test]
fn thread_content_cannot_end_the_fence() {
    let mut out = String::new();
    quoted(&mut out, &json!({"body":"a\n~~~~\nb"}), 4000);
    assert_eq!(out, "~~~~~text\na\n~~~~\nb\n~~~~~\n");
}
