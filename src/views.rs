// Session-only projections over native events and versioned legacy snapshots.
use super::*;
use axum::http::Uri;
use rusqlite::OpenFlags;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/system/scheduler", get(scheduler))
        .route("/api/org/chart", get(chart))
        .route("/api/usage", get(usage))
        .route("/api/task-board", get(board))
        .route("/api/task-board/summary", get(board))
        .route("/api/task-board/outcomes", get(board))
        .route("/api/external-tasks", get(external))
        .route("/api/channels", get(channels))
        .route("/api/channels/{name}", get(channel))
        .route("/api/activity/recent", get(activity))
        .route("/api/timeline", get(activity))
}
async fn scheduler(State(a): State<Shared>) -> Api {
    let Json(rows) = schedule(State(a.clone())).await?;
    let jobs=rows.as_array().ok_or(ERR)?.iter().map(|r|{
        let j=&r["job"];
        json!({"id":r["digest"],"anima":r["anima"],"name":j["name"],"schedule":j["schedule"],"next_run":r["next"],"active":r["active"]})
    }).collect::<Vec<_>>();
    Ok(Json(json!({"running":!a.auto.is_empty(),"jobs":jobs})))
}
#[derive(Deserialize, Default)]
struct Filter {
    include_disabled: Option<bool>,
    status: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    anima: Option<String>,
}
async fn chart(State(a): State<Shared>, Query(q): Query<Filter>) -> Api {
    let mut nodes = BTreeMap::new();
    for name in a.people.keys() {
        let p = a.current(name)?;
        if p.enabled || q.include_disabled == Some(true) {
            nodes.insert(name.clone(), p);
        }
    }
    fn branch(
        p: &Profile,
        people: &BTreeMap<String, Profile>,
        seen: &mut std::collections::HashSet<String>,
    ) -> Value {
        seen.insert(p.name.clone());
        let mut children = vec![];
        for child in people.values() {
            if child.supervisor.as_ref() == Some(&p.name) && !seen.contains(&child.name) {
                children.push(branch(child, people, seen))
            }
        }
        let mut v = json!(p);
        v["children"] = json!(children);
        v
    }
    let mut seen = std::collections::HashSet::new();
    let mut tree = Vec::new();
    for p in nodes
        .values()
        .filter(|p| p.supervisor.as_ref().is_none_or(|s| !nodes.contains_key(s)))
        .chain(nodes.values())
    {
        if !seen.contains(&p.name) {
            tree.push(branch(p, &nodes, &mut seen))
        }
    }
    Ok(Json(json!({"tree":tree,"total":nodes.len()})))
}
async fn usage(State(a): State<Shared>) -> Api {
    let db = a.db.lock().unwrap();
    let local: Value = db
        .query_row(
            "SELECT count(*),coalesce(sum(commands),0) FROM events WHERE status='done'",
            [],
            |r| Ok(json!({"completed":r.get::<_,i64>(0)?,"commands":r.get::<_,i64>(1)?})),
        )
        .map_err(|_| ERR)?;
    Ok(Json(
        json!({"local":local,"provider_usage_available":false}),
    ))
}
fn board_rows(a: &App) -> Result<Vec<Value>> {
    let path = a.root.join("shared/taskboard.sqlite3");
    let mut tasks = Vec::new();
    if path.try_exists()? {
        ensure!(path.canonicalize()? == path, "invalid board");
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut stmt=db.prepare("SELECT anima,task_id,entry_json,ready FROM tasks WHERE archived=0 ORDER BY rowid DESC LIMIT 2000")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let mut v: Value = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
            ensure!(v.is_object(), "invalid task");
            v["anima"] = json!(row.get::<_, String>(0)?);
            v["task_id"] = json!(row.get::<_, String>(1)?);
            if row.get::<_, bool>(3)? {
                v["readiness"] = json!("ready")
            }
            tasks.push(v)
        }
    }
    let db = a.db.lock().unwrap();
    let mut stmt=db.prepare("SELECT name,id,status,message,created,finished FROM events WHERE kind='task' ORDER BY rowid DESC LIMIT 1000")?;
    for task in stmt.query_map([],|r|{
        let status=r.get::<_,String>(2)?;
        Ok(json!({"anima":r.get::<_,String>(0)?,"task_id":r.get::<_,String>(1)?,"status":match status.as_str(){"running"=>"in_progress","queued"=>"pending",s=>s},"summary":r.get::<_,String>(3)?,"ts":r.get::<_,String>(4)?,"updated_at":r.get::<_,Option<String>>(5)?}))
    })?{tasks.push(task?)}
    Ok(tasks)
}
async fn board(State(a): State<Shared>, uri: Uri, Query(q): Query<Filter>) -> Api {
    let mut tasks = tokio::task::spawn_blocking(move || board_rows(&a))
        .await
        .map_err(|_| ERR)?
        .map_err(|_| ERR)?;
    tasks.retain(|t| q.anima.as_ref().is_none_or(|n| t["anima"] == *n));
    let mut counts = BTreeMap::<String, usize>::new();
    for t in &tasks {
        *counts
            .entry(t["status"].as_str().unwrap_or("unknown").into())
            .or_default() += 1;
    }
    if uri.path().ends_with("/summary") {
        return Ok(Json(json!(counts)));
    }
    if uri.path().ends_with("/outcomes") {
        tasks.retain(|t| matches!(t["status"].as_str(), Some("done" | "failed" | "completed")));
        tasks.truncate(20);
        return Ok(Json(json!({"items":tasks})));
    }
    tasks.retain(|v| {
        q.status
            .as_ref()
            .is_none_or(|s| s.split(',').any(|n| v["status"] == n))
    });
    Ok(Json(json!({"tasks":tasks,"summary":counts})))
}
async fn external(State(a): State<Shared>, Query(q): Query<Filter>) -> Api {
    let rel = "shared/external_tasks.json";
    let snapshot = if a.root.join(rel).try_exists().map_err(|_| ERR)? {
        serde_json::from_str(&data::read(&a.root, rel).map_err(|_| ERR)?).map_err(|_| ERR)?
    } else {
        json!({"tasks":[]})
    };
    let mut tasks = snapshot["tasks"]
        .as_array()
        .ok_or(ERR)?
        .iter()
        .filter(|t| {
            q.status
                .as_ref()
                .is_none_or(|s| s.split(',').any(|v| t["status"] == v))
        })
        .collect::<Vec<_>>();
    tasks.sort_by_key(|v| std::cmp::Reverse(v["priority"].as_i64()));
    let count = tasks.len();
    let page = tasks
        .into_iter()
        .skip(q.offset.unwrap_or(0))
        .take(q.limit.unwrap_or(50).min(500))
        .collect::<Vec<_>>();
    Ok(Json(
        json!({"data":page,"meta":{"total_count":count,"last_collected_at":snapshot["last_collected_at"]}}),
    ))
}

#[derive(Deserialize, Default)]
struct Window {
    q: Option<String>,
    since: Option<String>,
    kind: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    hours: Option<u32>,
    anima: Option<String>,
    grouped: Option<bool>,
    group_limit: Option<usize>,
    group_offset: Option<usize>,
}

// Read the most recent portion only. A partial first record is discarded.
fn tail(path: &std::path::Path, cap: u64) -> Result<Vec<Value>> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    if !path.try_exists()? {
        return Ok(vec![]);
    }
    ensure!(path.canonicalize()? == path, "invalid log");
    let mut f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(m.is_file(), "invalid log");
    let start = m.len().saturating_sub(cap);
    f.seek(SeekFrom::Start(start))?;
    let mut data = Vec::new();
    f.take(cap).read_to_end(&mut data)?;
    Ok(data
        .split(|b| *b == b'\n')
        .skip(usize::from(start > 0))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(Value::is_object)
        .collect())
}

fn messages(a: &App, name: &str) -> Result<(Value, Vec<Value>)> {
    ensure!(data::valid(name), "invalid channel");
    let dir = a.root.join("shared/channels");
    ensure!(dir.canonicalize()? == dir, "invalid channel directory");
    let path = dir.join(format!("{name}.jsonl"));
    ensure!(path.try_exists()?, "missing channel");
    let meta = dir.join(format!("{name}.meta.json"));
    let meta: Value = if meta.try_exists()? {
        ensure!(meta.canonicalize()? == meta, "invalid metadata");
        serde_json::from_str(&data::read(&dir, &format!("{name}.meta.json"))?)?
    } else {
        json!({})
    };
    ensure!(meta.is_object(), "invalid metadata");
    let access = if meta["closed"] == true {
        "closed"
    } else if meta["members"].as_array().is_some_and(|v| !v.is_empty()) {
        "members"
    } else {
        "open"
    };
    let rows = tail(&path, 4 << 20)?;
    let last = rows.last().unwrap_or(&Value::Null);
    Ok((
        json!({"name":name,"message_count":rows.len(),"last_post_ts":last["ts"],"last_from":last["from"],"access":access,"writable":false,"members":meta["members"].as_array().cloned().unwrap_or_default(),"description":meta["description"],"company":meta["company"]}),
        rows,
    ))
}
async fn channels(State(a): State<Shared>) -> Api {
    let values = tokio::task::spawn_blocking(move || -> Result<Vec<Value>> {
        let dir = a.root.join("shared/channels");
        if !dir.try_exists()? {
            return Ok(vec![]);
        }
        ensure!(dir.canonicalize()? == dir, "invalid channels");
        let mut values = BTreeMap::new();
        for entry in fs::read_dir(dir)?.take(1024) {
            let name = entry?.file_name();
            if let Some(name) = name.to_str().and_then(|v| v.strip_suffix(".jsonl"))
                && let Ok((summary, _)) = messages(&a, name)
            {
                values.insert(name.to_owned(), summary);
            }
        }
        Ok(values.into_values().collect())
    })
    .await
    .map_err(|_| ERR)?
    .map_err(|_| ERR)?;
    Ok(Json(json!(values)))
}
async fn channel(
    State(a): State<Shared>,
    Path(name): Path<String>,
    Query(q): Query<Window>,
) -> Api {
    let (_, mut rows) = messages(&a, &name).map_err(|_| StatusCode::NOT_FOUND)?;
    rows.retain(|r| {
        q.since
            .as_ref()
            .is_none_or(|s| r["ts"].as_str().is_some_and(|ts| ts > s.as_str()))
            && q.q.as_ref().is_none_or(|s| {
                ["text", "from"].iter().any(|key| {
                    r[key]
                        .as_str()
                        .is_some_and(|v| v.to_lowercase().contains(&s.to_lowercase()))
                })
            })
            && q.kind
                .as_ref()
                .is_none_or(|k| k.is_empty() || r["kind"] == *k)
    });
    let limit = q.limit.unwrap_or(50).min(500);
    let offset = q.offset.unwrap_or(0);
    let end = rows.len().saturating_sub(offset);
    let start = end.saturating_sub(limit);
    Ok(Json(
        json!({"channel":name,"messages":&rows[start..end],"total":rows.len(),"offset":offset,"limit":limit,"has_more":start>0}),
    ))
}
async fn activity(State(a): State<Shared>, uri: Uri, Query(q): Query<Window>) -> Api {
    let now = chrono::Local::now();
    let hours = q.hours.unwrap_or(24).clamp(1, 168);
    let since = now - chrono::Duration::hours(i64::from(hours));
    let mut events = tokio::task::spawn_blocking(move || -> Result<Vec<Value>> {
        let mut out = vec![];
        for p in a
            .people
            .values()
            .filter(|p| q.anima.as_ref().is_none_or(|s| s == &p.name))
        {
            for day in 0..=hours.div_ceil(24) {
                let date = now.date_naive() - chrono::Days::new(day.into());
                for mut v in tail(&p.dir.join(format!("activity_log/{date}.jsonl")), 1 << 20)? {
                    if v["ts"]
                        .as_str()
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .is_some_and(|ts| ts >= since)
                    {
                        v["anima"] = json!(p.name);
                        out.push(v)
                    }
                }
            }
        }
        Ok(out)
    })
    .await
    .map_err(|_| ERR)?
    .map_err(|_| ERR)?;
    events.sort_by(|x, y| y["ts"].as_str().cmp(&x["ts"].as_str()));
    let total = events.len();
    if q.grouped == Some(true) {
        let offset = q.group_offset.unwrap_or(0);
        let groups=events.into_iter().skip(offset).take(q.group_limit.unwrap_or(50).min(200)).map(|e|{
            use sha2::Digest;
            let id=format!("{:x}",sha2::Sha256::digest(e.to_string()));
            json!({"id":id,"type":"single","anima":e["anima"],"start_ts":e["ts"],"end_ts":e["ts"],"events":[e],"event_count":1})
        }).collect::<Vec<_>>();
        return Ok(Json(
            json!({"groups":groups,"total_groups":total,"total_events":total,"has_more":offset.saturating_add(groups.len())<total}),
        ));
    }
    let offset = q.offset.unwrap_or(0);
    let page = events
        .into_iter()
        .skip(offset)
        .take(q.limit.unwrap_or(100).min(500))
        .collect::<Vec<_>>();
    let key = if uri.path().ends_with("timeline") {
        "items"
    } else {
        "events"
    };
    Ok(Json(
        json!({(key):page,"total":total,"has_more":offset.saturating_add(page.len())<total}),
    ))
}
