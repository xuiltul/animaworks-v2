use super::*;
use chrono::Duration;
use github::{api, gh, valid};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
fn latest(data: &Value) -> Result<BTreeMap<String, Value>> {
    let mut out = BTreeMap::<String, Value>::new();
    for r in data["workflow_runs"].as_array().context("workflow runs")? {
        if r["head_branch"] != "main"
            || !matches!(
                r["event"].as_str(),
                Some("push" | "schedule" | "workflow_dispatch" | "dynamic")
            )
            || r["event"] == "dynamic" && !field(r, "name")?.contains("CodeQL")
            || !matches!(
                r["conclusion"].as_str(),
                Some(
                    "success"
                        | "failure"
                        | "timed_out"
                        | "action_required"
                        | "startup_failure"
                        | "stale"
                )
            )
        {
            continue;
        }
        let wid = r["workflow_id"].as_u64().context("workflow")?.to_string();
        let key = |v: &Value| {
            (
                v["created_at"].as_str().unwrap_or("").to_owned(),
                v["id"].as_u64(),
            )
        };
        if out.get(&wid).is_none_or(|old| key(r) > key(old)) {
            out.insert(wid, r.clone());
        }
    }
    Ok(out)
}
fn stage(mins: i64, manual: bool) -> i64 {
    match mins {
        ..20 => 0,
        20..60 => 1,
        _ => 2 + (mins - 60) / if manual { 1440 } else { 180 },
    }
}
fn merge_workflow(
    rows: &mut BTreeMap<String, Value>,
    id: &str,
    data: &Value,
    tracked: bool,
) -> Result<()> {
    rows.extend(latest(data)?);
    ensure!(
        !tracked || rows.contains_key(id),
        "missing tracked workflow"
    );
    Ok(())
}
fn check(cfg: &Value, repo: &str, old: &Value) -> Result<(Value, Vec<String>)> {
    let prefix = format!("repos/{}/{repo}/actions", field(cfg, "organization")?);
    let mut rows = latest(&api(&format!("{prefix}/runs?branch=main&per_page=100"))?)?;
    let main = field(&cfg["workflows"], repo)?;
    for id in std::iter::once(main).chain(
        old["red"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys().map(String::as_str)),
    ) {
        if !rows.contains_key(id) {
            let id = valid(id)?;
            merge_workflow(
                &mut rows,
                id,
                &api(&format!(
                    "{prefix}/workflows/{id}/runs?branch=main&per_page=15"
                ))?,
                old["red"].get(id).is_some(),
            )?;
        }
    }
    let t = now(cfg)?;
    let mut lines = vec![];
    let mut red = json!({});
    for (id, r) in &rows {
        let prev = &old["red"][id];
        let url = field(r, "html_url")?;
        if r["conclusion"] == "success" {
            if !prev.is_null() {
                lines.push(format!("復旧確認 {repo} {id} {url} 旧run {}", prev["id"]))
            }
            continue;
        }
        let since = prev["since"].as_str().unwrap_or(field(r, "updated_at")?);
        let minutes = (t - parse_time(since)?).num_minutes();
        let entry = json!({"id":r["id"],"attempt":r["run_attempt"],"since":since,"stage":stage(minutes,r["event"]=="workflow_dispatch")});
        if &entry != prev {
            lines.push(format!(
                "{repo} main {} workflow={id} {} {minutes}分 {url} {}",
                field(r, "event")?,
                field(r, "conclusion")?,
                if minutes >= 60 {
                    "60分超・担当者と照合"
                } else {
                    "直ちに切り分け"
                }
            ))
        }
        red[id] = entry;
    }
    Ok((
        json!({"checked":t.to_rfc3339(),"red":red,"observed":rows.keys().collect::<Vec<_>>()}),
        lines,
    ))
}
fn ci(cfg: &Value, state: &Path) -> Result<()> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(state.join("ci.lock"))?;
    lock.lock()?;
    let file = state.join("ci.json");
    let mut prev = audit::load(&file)?;
    let results = reviews::projects(cfg, |repo| {
        Ok((repo.to_owned(), check(cfg, repo, &prev[repo])))
    })?;
    let mut lines = vec![];
    for (repo, r) in results {
        match r {
            Ok((row, msgs)) => {
                prev[&repo] = row;
                lines.extend(msgs)
            }
            Err(_) => lines.push(format!("監視失敗 {repo} 前回状態を維持。再照合する")),
        }
    }
    atomic(&file, &serde_json::to_vec(&prev)?)?;
    println!(
        "{}",
        if lines.is_empty() {
            "FLOW_OK".into()
        } else {
            lines.join("\n")
        }
    );
    Ok(())
}
type Candidate = (u8, String, String, String);
#[derive(Default)]
struct Board {
    active: Vec<String>,
    waiting: Vec<Candidate>,
    history: Vec<u8>,
    waits: BTreeMap<String, usize>,
}
fn choose(mut b: Board) -> Vec<String> {
    let mut busy = b.active.iter().cloned().collect::<BTreeSet<_>>();
    let mut ids = vec![];
    for _ in b.active.len()..3 {
        let owed = b.history.len() >= 4 && !b.history.iter().rev().take(4).any(|v| *v == 2);
        let Some((idx, _)) =
            b.waiting
                .iter()
                .enumerate()
                .min_by_key(|(_, (lvl, ts, key, repo))| {
                    (
                        *lvl != 0,
                        owed && *lvl != 2,
                        *lvl,
                        busy.contains(repo),
                        ts,
                        key,
                    )
                })
        else {
            break;
        };
        let (level, _, key, repo) = b.waiting.swap_remove(idx);
        ids.push(key);
        busy.insert(repo);
        b.history.push(level)
    }
    ids
}
fn priority(heading: &str) -> u8 {
    match heading.chars().next() {
        Some('高') => 0,
        Some('中') => 1,
        Some('低') => 2,
        _ => 3,
    }
}
fn board(cfg: &Value, state: &Path, save: bool) -> Result<Board> {
    let agent = field(cfg, "agent")?;
    let repos = cfg["projects"]
        .as_array()
        .context("projects")?
        .iter()
        .map(|s| s.as_str().context("name"))
        .collect::<Result<Vec<_>>>()?;
    ensure!(repos.len() == 3, "expected three projects");
    let priorities = [field(cfg, "manual")?, repos[1], repos[2], repos[0]];
    let p = state.join("slot-ids.json");
    let mut known = audit::load(&p)?;
    let mut order = BTreeMap::new();
    let mut level = 1u8;
    for line in fs::read_to_string(path(cfg, "order")?)?.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            level = priority(heading);
        }
        if level > 2 || !line.starts_with('|') || line.contains("~~") {
            continue;
        }
        let f = line.split('|').collect::<Vec<_>>();
        if f.len() < 4 {
            continue;
        }
        let key = f[2].trim().split('（').next().unwrap_or_default();
        let repo = priorities
            .iter()
            .find(|r| f[3].contains(**r))
            .copied()
            .unwrap_or("?");
        order.insert(key.to_owned(), (level, repo.to_owned()));
    }
    for (k, v) in known.as_object().context("slot ids")? {
        order
            .entry(k.clone())
            .or_insert(serde_json::from_value(v.clone())?);
    }
    let db = rusqlite::Connection::open_with_flags(
        path(cfg, "database")?,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut st=db.prepare("select task_id,entry_json,ready or coalesce(length(current_attempt),0)>0 from tasks where archived=0 and anima=?")?;
    let mut rows = st.query([agent])?;
    let mut b = Board::default();
    while let Some(r) = rows.next()? {
        let key = r.get::<_, String>(0)?;
        let v: Value = serde_json::from_str(&r.get::<_, String>(1)?)?;
        if !matches!(
            v["status"].as_str(),
            Some("pending" | "in_progress" | "running")
        ) {
            continue;
        }
        let w = &v["meta"]["waiting_for"];
        let text = w["ref"].as_str().unwrap_or("");
        let (lvl, mut repo) = order.get(&key).cloned().unwrap_or((1, "?".into()));
        if r.get::<_, bool>(2)? {
            if order.contains_key(&key)
                || key.starts_with("impl-")
                || v["meta"].get(field(cfg, "marker")?).is_some()
            {
                b.active.push(repo)
            }
        } else if text.starts_with("実装枠:") {
            if repo == "?" {
                let desc = format!("{} {text}", v["summary"]);
                for (pat, name) in cfg["patterns"]
                    .as_array()
                    .context("patterns")?
                    .iter()
                    .zip(&repos)
                    .rev()
                {
                    if Regex::new(pat.as_str().context("pattern")?)?.is_match(&desc) {
                        repo = name.to_string();
                        break;
                    }
                }
            }
            known[&key] = json!([lvl, repo]);
            b.waiting.push((lvl, field(&v, "ts")?.into(), key, repo))
        } else {
            let mut kind = w["kind"].as_str().unwrap_or("他");
            for label in ["実機", "人", "CI", "レビュー"] {
                if Regex::new(&format!("(?i){}", field(&cfg["waits"], label)?))?.is_match(text) {
                    kind = label;
                    break;
                }
            }
            *b.waits.entry(kind.into()).or_default() += 1;
        }
    }
    let mut stmt=db.prepare("select task_id,min(started_at) as s from task_attempts where anima=? and started_at>=? group by task_id order by s")?;
    for item in stmt.query_map([agent, field(cfg, "since")?], |r| r.get::<_, String>(0))? {
        let k = item?;
        if let Some(v) = order.get(&k) {
            b.history.push(v.0)
        } else if k.starts_with("impl-") {
            b.history.push(1)
        }
    }
    if save {
        atomic(&p, &serde_json::to_vec(&known)?)?
    }
    Ok(b)
}
fn daily(cfg: &Value, state: &Path, b: Board) -> Result<()> {
    let t = now(cfg)?;
    let ci = audit::load(&state.join("ci.json"))?;
    let team = valid(field(cfg, "team")?)?;
    let branch = format!("{}/", field(cfg, "agent")?);
    let stale = b
        .waiting
        .iter()
        .filter(|x| parse_time(&x.1).is_ok_and(|d| t - d > Duration::days(7)))
        .count();
    println!(
        "{} 実装中・投入済み {} 枠待ち {} 登録7日超 {stale} 待ち {:?} 初回実行 {} うち低 {} 直近5件の低 {}",
        t.format("%FT%R%:z"),
        b.active.len(),
        b.waiting.len(),
        b.waits,
        b.history.len(),
        b.history.iter().filter(|v| **v == 2).count(),
        b.history.iter().rev().take(5).filter(|v| **v == 2).count()
    );
    let since = |days| {
        (t - Duration::days(days))
            .with_timezone(&Utc)
            .format("%FT%TZ")
            .to_string()
    };
    for line in reviews::projects(cfg, |repo| {
        let full = format!("{}/{repo}", field(cfg, "organization")?);
        let ids = ci[repo]["red"]
            .as_object()
            .into_iter()
            .flat_map(|x| x.values().map(|v| v["id"].to_string()))
            .collect::<Vec<_>>();
        let mut s = format!(
            "{repo} 監視時刻 {} main失敗run [{}]",
            ci[repo]["checked"].as_str().unwrap_or("未取得"),
            ids.join(", ")
        );
        match api(&format!(
            "repos/{full}/pulls?state=all&sort=created&direction=desc&per_page=100"
        )) {
            Ok(v) => {
                for p in v.as_array().context("pulls")? {
                    if t - parse_time(field(p, "created_at")?)? < Duration::days(1)
                        && field(&p["head"], "ref")?.starts_with(&branch)
                        && p["user"]["login"] != team
                    {
                        s += &format!(
                            " 作成数の外数・{branch}ブランチ別名義（要照合） #{}",
                            p["number"]
                        )
                    }
                }
            }
            Err(_) => s += " 名義照合の取得失敗",
        }
        for (label, q) in [
            (
                "作成",
                format!("is:pr author:{team} created:>={}", since(1)),
            ),
            (
                "merge",
                format!("is:pr author:{team} merged:>={}", since(1)),
            ),
            (
                "7日更新なし",
                format!("is:issue is:open assignee:{team} updated:<{}", since(7)),
            ),
        ] {
            let v = gh(&[
                "api",
                "-X",
                "GET",
                "search/issues",
                "-f",
                &format!("q=repo:{full} {q}"),
                "-f",
                "per_page=1",
            ]);
            s += &format!(
                " {label} {}",
                match v {
                    Ok(d) if d["incomplete_results"] == false => d["total_count"].to_string(),
                    Ok(_) => "不完全".into(),
                    Err(_) => "取得失敗".into(),
                }
            )
        }
        Ok(s)
    })? {
        println!("{line}")
    }
    Ok(())
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.len() == 1, "expected mode");
    let state = path(cfg, "state")?;
    match args[0].as_str() {
        "drafts" | "cohort" => drafts::run(cfg, &state, &args[0]),
        "ci" => {
            fs::create_dir_all(&state)?;
            ci(cfg, &state)
        }
        "daily" => daily(cfg, &state, board(cfg, &state, false)?),
        "slots" => {
            fs::create_dir_all(&state)?;
            let b = board(cfg, &state, true)?;
            let active = b.active.len();
            let count = b.waiting.len();
            let selected = choose(b);
            if active > 3 {
                println!("実装枠超過。新規投入を停止 {active}")
            } else if selected.is_empty() {
                println!("FLOW_OK")
            } else {
                println!(
                    "稼働・投入済み {active} 候補 {count} 今回の再開候補 {}",
                    selected.join(" ")
                )
            }
            Ok(())
        }
        _ => anyhow::bail!("invalid mode"),
    }
}
#[test]
fn priority_and_reminders() {
    assert_eq!(priority("低（後日）"), 2);
    assert_eq!(priority("対象外"), 3);
    let b = Board {
        history: vec![1; 4],
        waiting: vec![
            (1, "1".into(), "normal".into(), "A".into()),
            (2, "2".into(), "low".into(), "B".into()),
            (0, "3".into(), "high".into(), "A".into()),
        ],
        ..Board::default()
    };
    assert_eq!(choose(b), ["high", "low", "normal"]);
    assert_eq!(stage(240, false), 3);
    assert_eq!(stage(240, true), 2)
}

#[test]
fn missing_optional_workflow_preserves_other_results_but_tracked_failure_requires_evidence() {
    let mut rows = BTreeMap::from([("other".into(), json!({"id":7}))]);
    let data = json!({"workflow_runs":[{"head_branch":"main","event":"push","conclusion":null}]});
    assert!(merge_workflow(&mut rows, "123", &data, false).is_ok());
    assert!(merge_workflow(&mut rows, "123", &data, true).is_err());
    assert_eq!(rows["other"]["id"], 7);
}
