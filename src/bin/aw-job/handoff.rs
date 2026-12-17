use super::*;
use chrono::{Datelike, Duration, NaiveDate, Weekday};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
type Time = DateTime<FixedOffset>;
fn time(v: &Value) -> Option<Time> {
    parse_time(v.as_str()?)
        .ok()
        .map(|t| t.with_timezone(&jst()))
}
fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn values(v: &Value) -> impl DoubleEndedIterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn nodes(v: &Value) -> impl DoubleEndedIterator<Item = &Value> {
    values(&v["nodes"])
}
fn business(cfg: &Value, d: NaiveDate) -> bool {
    !matches!(d.weekday(), Weekday::Sat | Weekday::Sun)
        && !values(&cfg["holidays"]).any(|v| s(v) == d.to_string())
}
fn hours(cfg: &Value, a: Time, b: Time) -> f64 {
    let mut t = a.date_naive().max(b.date_naive() - Duration::days(366));
    let mut secs = 0;
    while t <= b.date_naive() {
        if business(cfg, t) {
            let begin = t
                .and_hms_opt(9, 0, 0)
                .unwrap()
                .and_local_timezone(jst())
                .unwrap();
            secs += (b.min(begin + Duration::hours(10)) - a.max(begin))
                .num_seconds()
                .max(0)
        }
        t += Duration::days(1)
    }
    secs as f64 / 3600.
}
fn interval(c: &Value, t: Time, base: i64) -> i64 {
    let hh = t.format("%R").to_string();
    let level = values(&c["activity_schedule"])
        .find(|v| {
            let a = s(&v["start"]);
            let b = s(&v["end"]);
            let x = hh.as_str();
            if a < b {
                a <= x && x < b
            } else {
                x >= a || x < b
            }
        })
        .and_then(|v| v["level"].as_i64())
        .or_else(|| c["activity_level"].as_i64())
        .unwrap_or(100)
        .clamp(10, 400);
    ((base as f64 * 100. / level as f64).round_ties_even() as i64).max(5)
}
#[derive(Default)]
struct Findings(BTreeMap<String, (String, String, String)>);
impl Findings {
    fn add(&mut self, key: String, agent: &str, item: &str, reason: String) {
        self.0
            .insert(key, (agent.to_owned(), item.to_owned(), reason));
    }
    fn stalled(
        &mut self,
        cfg: &Value,
        key: String,
        agent: &str,
        item: &str,
        reason: &str,
        period: (Time, Time),
    ) {
        let h = hours(cfg, period.0, period.1);
        if h >= 4. {
            self.add(key, agent, item, format!("{reason} {h:.1}営業時間"))
        }
    }
}
fn heartbeat(cfg: &Value, t: Time, out: &mut Findings) -> Result<BTreeSet<String>> {
    let root = path(cfg, "animas")?;
    let c = audit::load(&path(cfg, "config")?)?;
    let mut enabled = BTreeSet::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let d = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type()?.is_dir() || !d.join("status.json").is_file() {
            continue;
        }
        let status = audit::load(&d.join("status.json"))?;
        if status["enabled"] == false {
            continue;
        }
        enabled.insert(name.clone());
        if !d.join("HEARTBEAT.md").is_file() || c["animas"][&name]["heartbeat_enabled"] == false {
            continue;
        }
        let base = status["heartbeat_interval_minutes"]
            .as_i64()
            .filter(|n| (1..=1440).contains(n))
            .or_else(|| c["heartbeat"]["interval_minutes"].as_i64())
            .unwrap_or(30);
        let (mut start, mut end) = (None, None);
        for i in 0..4 {
            let p = d
                .join("activity_log")
                .join(format!("{}.jsonl", t.date_naive() - Duration::days(i)));
            if !p.try_exists()? {
                continue;
            }
            for l in BufReader::new(fs::File::open(p)?).lines() {
                let line = l?;
                if !line.contains("heartbeat_") {
                    continue;
                }
                let Ok(row) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                match s(&row["type"]) {
                    "heartbeat_start" => start = start.max(time(&row["ts"])),
                    "heartbeat_end" => end = end.max(time(&row["ts"])),
                    _ => (),
                }
            }
            if start.is_some() {
                break;
            }
        }
        if let Some(at) = start {
            let gap = (t - at).num_minutes();
            let mut limit = interval(&c, t, base);
            for m in (0..gap.clamp(0, 5760)).step_by(30) {
                limit = limit.max(interval(&c, at + Duration::minutes(m), base))
            }
            if gap >= 2 * limit + 10 {
                out.add(
                    format!("hb:{name}:{}", at.to_rfc3339()),
                    &name,
                    "heartbeat",
                    format!("開始間隔 {limit}分 経過 {gap}分 未終了 {}", end < start),
                )
            }
        } else {
            out.add(
                format!("hb:{name}:none"),
                &name,
                "heartbeat",
                "4日分の開始記録なし".into(),
            )
        }
    }
    Ok(enabled)
}
fn tasks(cfg: &Value, t: Time, enabled: &BTreeSet<String>, out: &mut Findings) -> Result<()> {
    let db = rusqlite::Connection::open_with_flags(
        path(cfg, "database")?,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut q=db.prepare("select anima,task_id,json_extract(entry_json,'$.status'),entry_json,archived,coalesce(length(current_attempt),0) from tasks")?;
    let mut rows = q.query([])?;
    let mut busy = BTreeSet::new();
    let mut pending = vec![];
    let mut states = BTreeMap::new();
    while let Some(r) = rows.next()? {
        let a = r.get::<_, String>(0)?;
        let id = r.get::<_, String>(1)?;
        let status = r.get::<_, Option<String>>(2)?.unwrap_or_default();
        states.insert((a.clone(), id.clone()), status.clone());
        if !enabled.contains(&a)
            || r.get::<_, bool>(4)?
            || !matches!(status.as_str(), "pending" | "in_progress")
        {
            continue;
        }
        if status == "in_progress" || r.get::<_, i64>(5)? > 0 {
            busy.insert(a);
            continue;
        }
        pending.push((
            a,
            id,
            serde_json::from_str::<Value>(&r.get::<_, String>(3)?)?,
        ))
    }
    let mut attempts=db.prepare("select anima,started_at,ended_at from task_attempts where ended_at is null or started_at>=?")?;
    let mut rows = attempts.query([(t - Duration::days(2)).to_rfc3339()])?;
    let mut recent = BTreeMap::<String, Time>::new();
    while let Some(r) = rows.next()? {
        let a = r.get::<_, String>(0)?;
        if r.get::<_, Option<String>>(2)?.is_none() {
            busy.insert(a.clone());
        }
        for i in [1, 2] {
            if let Some(raw) = r.get::<_, Option<String>>(i)?
                && let Ok(stamp) = parse_time(&raw)
            {
                recent
                    .entry(a.clone())
                    .and_modify(|x| *x = stamp.max(*x))
                    .or_insert(stamp);
            }
        }
    }
    let mut todo = BTreeMap::<String, Vec<(Time, String)>>::new();
    for (agent, id, v) in pending {
        if busy.contains(&agent) {
            continue;
        }
        let w = &v["meta"]["waiting_for"];
        let mut since = time(&v["updated_at"]).unwrap_or(t);
        match s(&w["kind"]) {
            "time" => {
                let Some(until) = time(&w["until"]) else {
                    continue;
                };
                since = since.max(until);
                if since > t {
                    continue;
                }
            }
            "task" => {
                let key = s(&w["ref"]);
                let status = if let Some((owner, task)) = key.split_once([':', '/']) {
                    states.get(&(owner.into(), task.into()))
                } else {
                    states
                        .get(&(agent.clone(), key.into()))
                        .or_else(|| states.iter().find(|((_, id), _)| id == key).map(|(_, v)| v))
                };
                if !matches!(status.map(String::as_str), Some("done" | "cancelled")) {
                    continue;
                }
            }
            "" => (),
            _ => continue,
        }
        todo.entry(agent).or_default().push((since, id))
    }
    for (a, v) in todo {
        let (first, id) = v.iter().min().unwrap();
        let idle = t - *first.max(recent.get(&a).unwrap_or(first));
        if idle >= Duration::hours(2) {
            out.add(
                format!("task:{a}"),
                &a,
                id,
                format!("未着手 {} 件 稼働なし {}分", v.len(), idle.num_minutes()),
            )
        }
    }
    Ok(())
}
const PR: &str = r#"query($owner:String!,$name:String!,$after:String){repository(owner:$owner,name:$name){
 defaultBranchRef{name}
 pullRequests(states:OPEN,first:15,after:$after,orderBy:{field:UPDATED_AT,direction:DESC}){
 pageInfo{hasNextPage endCursor} nodes{
 number isDraft author{__typename login} mergeable headRefOid baseRefName labels(first:20){nodes{name}}
 commits(last:1){nodes{commit{committedDate statusCheckRollup{contexts(first:100){nodes{__typename
 ... on CheckRun{name conclusion status startedAt completedAt}
 ... on StatusContext{context state createdAt}}}}}}}
 reviews(last:30){nodes{id author{__typename login} state submittedAt commit{oid} body}}
 comments(last:30){nodes{id databaseId author{__typename login} createdAt body}}
 timelineItems(last:40,itemTypes:[LABELED_EVENT,UNLABELED_EVENT,READY_FOR_REVIEW_EVENT,CONVERT_TO_DRAFT_EVENT,REOPENED_EVENT,HEAD_REF_FORCE_PUSHED_EVENT]){nodes{__typename
 ... on LabeledEvent{createdAt label{name} actor{__typename login}}
 ... on UnlabeledEvent{createdAt label{name} actor{__typename login}}
 ... on ReadyForReviewEvent{createdAt} ... on ConvertToDraftEvent{createdAt}
 ... on ReopenedEvent{createdAt} ... on HeadRefForcePushedEvent{createdAt}}}
 }}}}"#;
const ISSUES: &str = r#"query($q:String!){search(query:$q,type:ISSUE,first:50){nodes{... on Issue{number repository{name} comments(last:25){nodes{id databaseId author{__typename login} createdAt body}}}}}}"#;
fn gql(query: &str, vars: &[(&str, &str)]) -> Result<Value> {
    let mut cmd = tokio::process::Command::new("gh");
    cmd.args(["api", "graphql", "-f", &format!("query={query}")]);
    for (k, v) in vars {
        cmd.args(["-f", &format!("{k}={v}")]);
    }
    let mut v = remote::block(remote::call(cmd))?;
    ensure!(
        v["errors"].is_null() && v["data"].is_object(),
        "query failed"
    );
    Ok(v["data"].take())
}
fn bot(cfg: &Value, user: &Value) -> bool {
    user["__typename"] == "Bot"
        || values(&cfg["bots"]).any(|v| v == &user["login"])
        || s(&user["login"]).ends_with("[bot]")
}
fn agent(cfg: &Value, user: &Value) -> bool {
    user["login"] == cfg["team"] || user["login"] == cfg["reviewer"]
}
fn signature<'a>(cfg: &'a Value, body: &str) -> Option<&'a str> {
    let head = body.chars().take(400).collect::<String>();
    values(&cfg["names"]).filter_map(Value::as_str).find(|n| {
        head.contains(&format!("（{n}）"))
            || head.contains(&format!("（{n}・"))
            || head.lines().any(|l| {
                l.trim_start_matches(['#', ' '])
                    .strip_prefix(n)
                    .is_some_and(|v| v.starts_with([':', '：']))
            })
    })
}
fn thread(cfg: &Value, refname: &str, p: &Value, t: Time, out: &mut Findings) -> Result<()> {
    let rows = nodes(&p["comments"])
        .filter(|r| !bot(cfg, &r["author"]))
        .collect::<Vec<_>>();
    for (i, r) in rows.iter().enumerate() {
        let Some(at) = time(&r["createdAt"]) else {
            continue;
        };
        if t - at > Duration::days(14) {
            continue;
        }
        let msg = s(&r["body"]).chars().take(1500).collect::<String>();
        let sent = agent(cfg, &r["author"]);
        let from = if sent { signature(cfg, &msg) } else { None };
        if sent && from.is_none() {
            continue;
        }
        let to = if msg.contains(&format!("@{}", field(cfg, "reviewer")?)) {
            Some(field(cfg, "review")?)
        } else {
            values(&cfg["names"])
                .filter_map(Value::as_str)
                .find(|name| {
                    msg.contains(&format!("@{name}"))
                        || sent
                            && ["さん", "宛て", "へ："]
                                .iter()
                                .any(|x| msg.contains(&format!("{name}{x}")))
                })
        };
        let Some(to) = to.filter(|v| Some(*v) != from) else {
            continue;
        };
        if rows[i + 1..].iter().any(|next| {
            if agent(cfg, &next["author"]) {
                let who = signature(cfg, s(&next["body"]));
                who.is_none() || who != from
            } else {
                next["author"]["login"] != r["author"]["login"]
            }
        }) {
            continue;
        }
        let id = r["databaseId"]
            .as_u64()
            .map(|v| v.to_string())
            .unwrap_or_else(|| s(&r["id"]).to_owned());
        out.stalled(
            cfg,
            format!("mention:{refname}:{id}"),
            to,
            refname,
            "コメントへの返信待ち",
            (at, t),
        )
    }
    Ok(())
}
fn pr_key(id: &str, owner: &str, sha: &str, reason: &str) -> String {
    format!(
        "pr:{id}:{owner}:{sha}:{}",
        reason.chars().take(12).collect::<String>()
    )
}
fn pull(cfg: &Value, p: &Value, base: &str, id: &str, t: Time, out: &mut Findings) -> Result<()> {
    thread(cfg, id, p, t, out)?;
    let draft = p["isDraft"] == true;
    let own = p["author"]["login"] == cfg["team"];
    let lead = field(cfg, "lead")?;
    let external = field(cfg, "external")?;
    let events = nodes(&p["timelineItems"]).collect::<Vec<_>>();
    let mut comments = nodes(&p["comments"])
        .chain(nodes(&p["reviews"]))
        .filter_map(|v| {
            Some((
                time(&v["createdAt"]).or_else(|| time(&v["submittedAt"]))?,
                v,
            ))
        })
        .filter(|(_, v)| !bot(cfg, &v["author"]))
        .collect::<Vec<_>>();
    comments.sort_by_key(|x| x.0);
    let last = comments
        .iter()
        .filter(|(_, v)| v["author"]["login"] == external)
        .map(|(d, _)| *d)
        .max();
    let mut requests = comments
        .iter()
        .filter(|(d, v)| {
            Some(*d) > last
                && v["createdAt"].is_string()
                && s(&v["body"]).contains(&format!("@{external}"))
        })
        .collect::<Vec<_>>();
    requests.sort_by_key(|v| v.0);
    if let (Some((first, r)), Some((_, latest))) = (requests.first(), requests.last())
        && !["見なくてよい", "保留"]
            .iter()
            .any(|w| s(&latest["body"]).contains(w))
    {
        let mut day = first.date_naive() + Duration::days(1);
        while !business(cfg, day) {
            day += Duration::days(1)
        }
        if t.date_naive() > day
            || t.date_naive() == day && t.format("%H").to_string().as_str() >= "21"
        {
            out.add(
                format!(
                    "{}:{id}:{}",
                    cfg["external_key"].as_str().unwrap_or("external"),
                    s(&r["id"])
                ),
                lead,
                id,
                format!("外部への依頼 {}件 返答期限超過", requests.len()),
            )
        }
    }
    if own
        && nodes(&p["labels"]).any(|v| v["name"] == cfg["label"])
        && let Some(event) = events
            .iter()
            .rev()
            .find(|v| v["label"]["name"] == cfg["label"])
        && event["__typename"] == "LabeledEvent"
        && bot(cfg, &event["actor"])
        && let Some(at) = time(&event["createdAt"])
        && !comments
            .iter()
            .any(|(d, v)| *d > at && agent(cfg, &v["author"]))
    {
        out.stalled(
            cfg,
            format!("label:{id}:{}", s(&event["createdAt"])),
            lead,
            id,
            "再付与ラベル未確認",
            (at, t),
        )
    }
    let commit = &p["commits"]["nodes"][0]["commit"];
    let Some(mut head) = time(&commit["committedDate"]) else {
        return Ok(());
    };
    let mut checks = BTreeMap::<String, &Value>::new();
    let light = draft && !nodes(&p["labels"]).any(|x| x["name"] == "ci-full");
    let feature = Regex::new(r"^Feature Tests \(\d+\.\d+\.\d+\)$")?;
    let stamp = |v: &Value| {
        time(&v["completedAt"])
            .or_else(|| time(&v["startedAt"]))
            .or_else(|| time(&v["createdAt"]))
    };
    for c in nodes(&commit["statusCheckRollup"]["contexts"]) {
        let k = c["name"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("status:{}", s(&c["context"])));
        if light && (values(&cfg["ignored"]).any(|v| v == &k) || feature.is_match(&k))
            || checks.get(&k).is_some_and(|prev| stamp(prev) > stamp(c))
        {
            continue;
        }
        checks.insert(k, c);
    }
    let mut pending = checks.is_empty();
    let mut failed = false;
    let mut action = false;
    let mut done = head;
    let mut start = None;
    let mut failures = vec![];
    for (name, c) in checks {
        if let Some(d) = time(&c["startedAt"]) {
            start = Some(start.map_or(d, |v: Time| v.min(d)))
        }
        done = done.max(
            time(&c["completedAt"])
                .or_else(|| time(&c["createdAt"]))
                .unwrap_or(head),
        );
        if c["__typename"] == "CheckRun" && c["status"] != "COMPLETED" {
            pending = true;
            continue;
        }
        match c["conclusion"].as_str().unwrap_or_else(|| s(&c["state"])) {
            "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "STARTUP_FAILURE" => {
                failed = true;
                failures.push(name)
            }
            "PENDING" | "EXPECTED" => pending = true,
            "ACTION_REQUIRED" => action = true,
            _ => (),
        }
    }
    head = head.max(start.unwrap_or(head));
    let mut ready = None;
    let mut label_activity = None;
    for ev in events {
        if let Some(at) = time(&ev["createdAt"]) {
            match s(&ev["__typename"]) {
                "LabeledEvent" | "UnlabeledEvent" if !bot(cfg, &ev["actor"]) => {
                    label_activity = label_activity.max(Some(at))
                }
                "HeadRefForcePushedEvent" | "ReopenedEvent" => head = head.max(at),
                "ReadyForReviewEvent" => ready = ready.max(Some(at)),
                _ => (),
            }
        }
    }
    if own
        && draft
        && comments.iter().any(|(at, v)| {
            v["author"]["login"] == cfg["team"]
                && *at > head
                && Some(*at) >= ready
                && t - *at < Duration::days(14)
                && s(&v["body"])
                    .trim_start()
                    .lines()
                    .next()
                    .is_some_and(|l| l.starts_with('#') && l.contains("再開の条件"))
        })
    {
        return Ok(());
    }
    let mut review = None;
    let mut verified = None;
    let mut on_head = nodes(&p["reviews"])
        .filter(|v| {
            v["author"]["login"] == cfg["reviewer"]
                && v["commit"]["oid"] == p["headRefOid"]
                && v["submittedAt"].is_string()
        })
        .collect::<Vec<_>>();
    on_head.sort_by_key(|r| time(&r["submittedAt"]));
    for r in on_head {
        let msg = s(&r["body"]).chars().take(300).collect::<String>();
        if msg.contains(&format!("（{}）", field(cfg, "review")?)) {
            review = Some(r)
        } else if msg.contains(&format!("（{}）", field(cfg, "verify")?))
            || msg.contains("Test Evidence")
            || msg.contains("実機検証")
        {
            verified = Some(r)
        } else {
            review = Some(r)
        }
    }
    let author = field(cfg, "dev")?;
    let reviewer = field(cfg, "review")?;
    let approved = [review, verified]
        .into_iter()
        .flatten()
        .any(|v| v["state"] == "APPROVED");
    let changes = [review, verified]
        .into_iter()
        .flatten()
        .any(|v| v["state"] == "CHANGES_REQUESTED");
    let comment = review
        .filter(|v| v["state"] == "COMMENTED")
        .map(|v| s(&v["body"]));
    let ci_only = comment.is_some_and(|v| {
        v.lines().find(|l| l.contains("判定")).is_some_and(|l| {
            l.contains("CI")
                && !["修正", "作者", "未解消", "指摘"]
                    .iter()
                    .any(|w| l.contains(w))
        })
    });
    let provisional = format!("{reviewer} 仮承認のあと検証待ち");
    let changes_reason = if verified.is_some_and(|v| v["state"] == "CHANGES_REQUESTED") {
        format!("{} FAIL", field(cfg, "verify")?)
    } else {
        format!("{reviewer} の指摘")
    };
    let conditional = format!("{reviewer} の条件つき COMMENTED（作者の修正待ち）");
    let ci_red = format!(
        "CI 赤（{}）",
        failures.into_iter().take(3).collect::<Vec<_>>().join("・")
    );
    let (owner, reason) = if !own {
        if draft
            || pending
            || failed
            || action
            || approved
            || changes
            || !ci_only && (review.is_some() || verified.is_some())
        {
            return Ok(());
        }
        (
            reviewer,
            if ci_only {
                "条件つき COMMENTED のあと CI 緑"
            } else {
                "人の PR・CI 緑・レビュー無し"
            },
        )
    } else if action {
        (lead, "CI が action_required")
    } else if p["mergeable"] == "CONFLICTING" {
        (lead, "コンフリクト（main の取り込み）")
    } else if failed {
        (author, ci_red.as_str())
    } else if pending {
        return Ok(());
    } else if changes {
        (author, changes_reason.as_str())
    } else if !approved {
        if comment.is_some_and(|v| v.chars().take(200).collect::<String>().contains("仮承認")) {
            (field(cfg, "verify")?, provisional.as_str())
        } else if comment.is_some() && !ci_only {
            (author, conditional.as_str())
        } else {
            (
                reviewer,
                if ci_only {
                    "条件つき COMMENTED のあと CI 緑"
                } else {
                    "CI 緑・レビュー無し"
                },
            )
        }
    } else if draft && p["baseRefName"] == base {
        (lead, "レビューと検証がそろった draft（ready の判断）")
    } else if !draft
        && nodes(&p["reviews"])
            .rev()
            .find(|v| {
                !agent(cfg, &v["author"])
                    && !bot(cfg, &v["author"])
                    && time(&v["submittedAt"]) > Some(head)
            })
            .is_some_and(|v| v["state"] == "CHANGES_REQUESTED")
    {
        (author, "追加修正待ち")
    } else {
        return Ok(());
    };
    let mut since = if p["mergeable"] == "CONFLICTING" && !action {
        head
    } else {
        done.max(head)
    };
    if own && !failed && !action && p["mergeable"] != "CONFLICTING" {
        let latest = if changes {
            verified
                .filter(|v| v["state"] == "CHANGES_REQUESTED")
                .or(review)
        } else if approved {
            verified.filter(|v| v["state"] == "APPROVED").or(review)
        } else {
            review
        };
        if let Some(at) = latest.and_then(|v| time(&v["submittedAt"])) {
            since = if ci_only { since.max(at) } else { at };
        }
    }
    let stop = Regex::new("止めます|止めて|止める|保留|待って|マージしない|hold")?;
    let origin = since;
    for (at, v) in comments {
        if at <= origin {
            continue;
        }
        let body = s(&v["body"]);
        if agent(cfg, &v["author"]) && body.contains(&format!("@{}", field(cfg, "owner")?))
            || v["author"]["login"] == cfg["owner"]
                && stop.is_match(&body.chars().take(400).collect::<String>())
        {
            return Ok(());
        }
        since = since.max(at)
    }
    since = since.max(label_activity.unwrap_or(since));
    let sha = field(p, "headRefOid")?.chars().take(8).collect::<String>();
    out.stalled(
        cfg,
        pr_key(id, owner, &sha, reason),
        owner,
        id,
        reason,
        (since, t),
    );
    Ok(())
}
fn github_checks(cfg: &Value, t: Time) -> Result<Findings> {
    let org = field(cfg, "organization")?;
    let mut out = Findings::default();
    for result in reviews::projects(cfg, |repo| {
        let mut f = Findings::default();
        let mut after = String::new();
        loop {
            let mut vars = vec![("owner", org), ("name", repo)];
            if !after.is_empty() {
                vars.push(("after", &after))
            }
            let data = gql(PR, &vars)?;
            let connection = &data["repository"]["pullRequests"];
            let base = field(&data["repository"]["defaultBranchRef"], "name")?;
            for p in connection["nodes"].as_array().context("prs")? {
                pull(cfg, p, base, &format!("{repo}#{}", p["number"]), t, &mut f)?
            }
            let page = &connection["pageInfo"];
            if !page["hasNextPage"].as_bool().context("page")? {
                break;
            }
            let next = field(page, "endCursor")?;
            ensure!(next != after, "pagination");
            after = next.into()
        }
        Ok(f)
    })? {
        out.0.extend(result.0)
    }
    for (filter, who) in [("assignee", "team"), ("mentions", "reviewer")] {
        let q = format!(
            "org:{org} is:issue is:open {filter}:{} updated:>={}",
            field(cfg, who)?,
            (t - Duration::days(10)).date_naive()
        );
        let data = gql(ISSUES, &[("q", &q)])?;
        for v in data["search"]["nodes"]
            .as_array()
            .context("issues")?
            .iter()
            .filter(|v| v.is_object())
        {
            thread(
                cfg,
                &format!("{}#{}", field(&v["repository"], "name")?, v["number"]),
                v,
                t,
                &mut out,
            )?
        }
    }
    Ok(out)
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(
        args.is_empty() || args == ["--daily"] || args == ["--dry-run"],
        "unexpected arguments"
    );
    let p = path(cfg, "state")?;
    let mut state = audit::load(&p)?;
    let t = now(cfg)?;
    if args == ["--daily"] {
        let lines = state["items"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .filter_map(|v| v["line3"].as_str())
            .collect::<Vec<_>>();
        println!(
            "{}",
            if lines.is_empty() {
                "LIVENESS_DAILY_NONE".into()
            } else {
                lines.join("\n")
            }
        );
        return Ok(());
    }
    let mut local = Findings::default();
    let enabled = heartbeat(cfg, t, &mut local)?;
    tasks(cfg, t, &enabled, &mut local)?;
    let failed = match github_checks(cfg, t) {
        Ok(gh) => {
            local.0.extend(gh.0);
            false
        }
        Err(_) => true,
    };
    let fails = if failed {
        state["gh_failures"].as_u64().unwrap_or(0) + 1
    } else {
        0
    };
    let mut lines = vec![];
    let mut next = json!({});
    if failed && let Some(items) = state["items"].as_object() {
        for (key, v) in items {
            if !key.starts_with("hb:") && !key.starts_with("task:") {
                next[key] = v.clone()
            }
        }
    }
    for (key, (a, item, reason)) in local.0 {
        let prev = &state["items"][&key];
        let first = time(&prev["first"]).unwrap_or(t);
        let elapsed = hours(cfg, first, t);
        let stage = prev["stage"]
            .as_u64()
            .unwrap_or(1)
            .clamp(1, 3)
            .max(if elapsed >= 20. {
                3
            } else if elapsed >= 10. {
                2
            } else {
                1
            });
        let target = match stage {
            1 => "本人",
            2 => field(cfg, "lead")?,
            _ => field(cfg, "daily")?,
        };
        let line = format!(
            "{} {a} {item} {reason} → {target}",
            key.split(':').next().unwrap_or_default().to_uppercase()
        );
        next[&key] = json!({"first":first.to_rfc3339(),"stage":stage,"anima":a,"item":item});
        if stage == 3 {
            next[&key]["line3"] = json!(line)
        }
        if args == ["--dry-run"] || stage < 3 && prev["stage"].as_u64().unwrap_or(0) < stage {
            lines.push(line)
        }
    }
    if args.is_empty() {
        state["items"] = next;
        state["last_run"] = json!(t.to_rfc3339());
        state["gh_failures"] = json!(fails);
        fs::create_dir_all(p.parent().context("state parent")?)?;
        atomic(&p, &serde_json::to_vec(&state)?)?
    }
    if failed && (!args.is_empty() || fails >= 3) {
        lines.push("GITHUB_ERROR".into())
    }
    println!(
        "{}",
        if lines.is_empty() {
            "LIVENESS_OK".into()
        } else {
            lines.join("\n")
        }
    );
    ensure!(fails < 3, "GitHub unavailable");
    Ok(())
}
#[test]
fn weekend_and_overnight() {
    let c = json!({"holidays":["2026-01-12"],"activity_schedule":[{"start":"22:00","end":"07:00","level":50}]});
    let t = |s| parse_time(s).unwrap();
    assert_eq!(
        hours(
            &c,
            t("2026-01-09T17:00:00+09:00"),
            t("2026-01-13T11:00:00+09:00")
        ),
        4.
    );
    assert_eq!(interval(&c, t("2026-01-13T02:00:00+09:00"), 30), 60);
}

#[test]
fn legacy_reason_prefix_counts_characters() {
    assert_eq!(
        pr_key("p", "a", "123", "12345678901緑続き"),
        "pr:p:a:123:12345678901緑"
    );
}
