use std::collections::HashMap;
// Session-only projections over native events and versioned legacy snapshots.
use super::*;
use serde_json::Map;
use std::collections::BTreeSet;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/system/scheduler", get(scheduler))
        .route("/api/org/chart", get(chart))
        .route("/api/usage", get(crate::rt::usage::web::usage))
        .route(
            "/api/usage/claude/relogin",
            post(crate::rt::usage::web::relogin_claude),
        )
        .route(
            "/api/usage/openai/relogin",
            post(crate::rt::usage::web::relogin_openai),
        )
        .route("/api/timeline", get(timeline))
        .route("/api/timeline/read", post(timeline_read))
}
fn collect_cron_last_runs(
    anima_dir: &std::path::Path,
    task_names: &BTreeSet<String>,
) -> HashMap<String, String> {
    let mut last_runs = HashMap::new();
    if task_names.is_empty() {
        return last_runs;
    }
    let log_dir = anima_dir.join("state/cron_logs");
    let Ok(entries) = std::fs::read_dir(&log_dir) else {
        return last_runs;
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        .collect();
    paths.sort();
    for path in paths {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(object) = entry.as_object() else {
                continue;
            };
            if let Some(event) = object.get("event")
                && !event.is_null()
                && event.as_str() != Some("fired")
            {
                continue;
            }
            let Some(task) = object.get("task").and_then(Value::as_str) else {
                continue;
            };
            if !task_names.contains(task) {
                continue;
            }
            let Some(timestamp) = object.get("timestamp").and_then(Value::as_str) else {
                continue;
            };
            if last_runs
                .get(task)
                .is_none_or(|current: &String| timestamp > current.as_str())
            {
                last_runs.insert(task.to_string(), timestamp.to_string());
            }
        }
    }
    last_runs
}

async fn scheduler(State(a): State<Shared>) -> Api {
    let anima_names = crate::rt::paths::enabled_anima_names_in(&a.root);
    let now = (a.now)().with_timezone(&crate::rt::state::app_offset());
    let mut anima_jobs = Vec::new();
    for anima in anima_names {
        let anima_dir = a.root.join("animas").join(&anima);
        let cron_path = anima_dir.join("cron.md");
        if !cron_path.exists() {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&cron_path) else {
            continue;
        };
        let tasks = crate::rt::runtime::schedule::parser::parse_cron_md(&content);
        let task_names: BTreeSet<String> = tasks
            .iter()
            .map(|task| task.name.clone())
            .filter(|name| !name.is_empty())
            .collect();
        let last_runs = collect_cron_last_runs(&anima_dir, &task_names);
        for (idx, task) in tasks.iter().enumerate() {
            let trigger = crate::rt::runtime::schedule::parser::parse_schedule(&task.schedule);
            let next_run = trigger
                .as_ref()
                .and_then(|trigger| trigger.next_fire_time(None, now))
                .map(|next| crate::rt::state::format_iso(&next));
            let diagnostics = trigger
                .as_ref()
                .map(|trigger| {
                    crate::rt::runtime::schedule::cron_state::diagnose_cron_task(task, trigger, now)
                })
                .unwrap_or_default();
            anima_jobs.push(json!({
                "id": format!("cron-{anima}-{idx}"),
                "name": &task.name,
                "anima": &anima,
                "type": &task.r#type,
                "schedule": &task.schedule,
                "last_run": last_runs.get(&task.name),
                "next_run": next_run,
                "diagnostics": diagnostics,
            }));
        }
    }
    Ok(Json(json!({
        "running": !a.auto.is_empty(),
        "system_jobs": [],
        "anima_jobs": anima_jobs,
    })))
}
#[derive(Deserialize, Default)]
struct Filter {
    include_disabled: Option<bool>,
}
async fn chart(State(a): State<Shared>, Query(q): Query<Filter>) -> Api {
    let enabled_names = crate::rt::paths::enabled_anima_names_in(&a.root);
    let enabled_set: BTreeSet<String> = enabled_names.iter().cloned().collect();
    let mut names = enabled_names.clone();
    if q.include_disabled == Some(true) {
        let animas_dir = a.root.join("animas");
        if let Ok(entries) = std::fs::read_dir(&animas_dir) {
            let mut extra: Vec<String> = entries
                .flatten()
                .filter(|entry| {
                    let path = entry.path();
                    path.is_dir() && path.join("IDENTITY.md").exists()
                })
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| !enabled_set.contains(name))
                .collect();
            extra.sort();
            names.extend(extra);
        }
    }
    let config = crate::rt::config::load_config(a.root.join("config.json")).map_err(|_| ERR)?;
    let mut flat: BTreeMap<String, Value> = BTreeMap::new();
    for name in &names {
        let dir = a.root.join("animas").join(name);
        let mut model = Value::Null;
        let mut supervisor = Value::Null;
        let mut speciality = Value::Null;
        if let Ok((resolved, _)) =
            crate::rt::config::resolve_anima_config(&config, name, Some(&dir))
        {
            model = json!(resolved.model);
            supervisor = resolved
                .supervisor
                .map(Value::String)
                .unwrap_or(Value::Null);
            speciality = resolved
                .speciality
                .map(Value::String)
                .unwrap_or(Value::Null);
        }
        let mut department = json!("");
        let mut title = json!("");
        let mut company = json!("");
        if let Ok(text) = std::fs::read_to_string(dir.join("status.json"))
            && let Ok(Value::Object(status)) = serde_json::from_str::<Value>(&text)
        {
            department = status.get("department").cloned().unwrap_or(json!(""));
            title = status.get("title").cloned().unwrap_or(json!(""));
            company = status.get("company").cloned().unwrap_or(json!(""));
        }
        let enabled = enabled_set.contains(name);
        // v1 `proc_status.get("status", "unknown")`, then "disabled" for a disabled anima.
        let status = if enabled {
            crate::api::anima_process_status(&a, name, &dir)
                .get("status")
                .cloned()
                .unwrap_or_else(|| json!("unknown"))
        } else {
            json!("disabled")
        };
        flat.insert(
            name.clone(),
            json!({
                "name": name,
                "speciality": speciality,
                "supervisor": supervisor,
                "model": model,
                "department": department,
                "title": title,
                "company": company,
                "status": status,
                "enabled": enabled,
            }),
        );
    }

    fn build_node(name: &str, flat: &BTreeMap<String, Value>) -> Value {
        let info = &flat[name];
        let children: Vec<Value> = flat
            .iter()
            .filter(|(child, value)| value["supervisor"].as_str() == Some(name) && *child != name)
            .map(|(child, _)| build_node(child, flat))
            .collect();
        json!({
            "name": info["name"],
            "speciality": info["speciality"],
            "model": info["model"],
            "department": info["department"],
            "title": info["title"],
            "company": info["company"],
            "status": info["status"],
            "enabled": info["enabled"],
            "children": children,
        })
    }
    let roots: Vec<Value> = flat
        .iter()
        .filter(|(_, value)| value["supervisor"].is_null())
        .map(|(name, _)| build_node(name, &flat))
        .collect();

    let mut companies = Map::new();
    let companies_dir = a.root.join("companies");
    if let Ok(entries) = std::fs::read_dir(&companies_dir) {
        let mut dirs: Vec<(String, std::path::PathBuf)> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                if !valid_company_name(&name) {
                    return None;
                }
                Some((name, entry.path()))
            })
            .collect();
        dirs.sort();
        for (name, dir) in dirs {
            let mut display_name = name.clone();
            if let Ok(text) = std::fs::read_to_string(dir.join("company.json"))
                && let Ok(Value::Object(cfg)) = serde_json::from_str::<Value>(&text)
                && let Some(value) = cfg.get("display_name").and_then(Value::as_str)
                && !value.is_empty()
            {
                display_name = value.to_string();
            }
            companies.insert(name, json!({"display_name": display_name}));
        }
    }

    Ok(Json(json!({
        "generated_at": crate::api::now_jst_iso(),
        "total": flat.len(),
        "tree": roots,
        "flat": flat,
        "companies": companies,
    })))
}

fn valid_company_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn timeline_error(status: StatusCode, detail: String) -> axum::response::Response {
    use axum::response::IntoResponse;
    (status, Json(json!({"detail": detail}))).into_response()
}

fn timeline_validation(details: Vec<Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": details})),
    )
        .into_response()
}

async fn timeline(
    State(a): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
) -> Result<Json<Value>, axum::response::Response> {
    let limit = match q.get("limit") {
        None => 50,
        Some(raw) => match raw.parse::<i64>() {
            Ok(limit) => limit,
            Err(_) => raw
                .parse::<i128>()
                .map(|value| value.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
                .map_err(|_| {
                    timeline_validation(vec![json!({
                        "type": "int_parsing",
                        "loc": ["query", "limit"],
                        "msg": "Input should be a valid integer, unable to parse string as an integer",
                        "input": raw,
                    })])
                })?,
        },
    };
    if limit < 1 {
        return Err(timeline_error(
            StatusCode::BAD_REQUEST,
            crate::rt::assets::t(
                "server.timeline_invalid_request",
                &[("detail", "limit must be positive")],
            ),
        ));
    }
    let hub = crate::rt::timeline::hub_timeline(&a.root).unwrap_or_default();
    if !hub.timeline_enabled {
        return Ok(Json(json!({"enabled": false, "items": [], "unread": 0})));
    }
    let username = user
        .map(|axum::extract::Extension(u)| u.username)
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "human".to_string());
    let reader = format!("human:{username}");
    let shared_dir = a.root.join("shared");
    let now = (a.now)().with_timezone(&crate::rt::state::app_offset());
    let since = q.get("since").map(String::as_str).filter(|s| !s.is_empty());
    let all_items =
        crate::rt::timeline::list_items_at(&shared_dir, &hub.company, since, Some(100_000), now);
    let reads = crate::rt::timeline::load_timeline_reads(&shared_dir);
    let limited: Vec<Value> = all_items.iter().take(limit as usize).cloned().collect();
    let items =
        crate::rt::timeline::decorate_items(&limited, &reads, &reader, Some(all_items.as_slice()));
    let unread = crate::rt::timeline::count_unread(&all_items, &reads, &reader, &["activity"]);
    let (upto_id, upto_ts) = crate::rt::timeline::reader_record(&reads, &reader);
    Ok(Json(json!({
        "enabled": true,
        "company": hub.company,
        "items": items,
        "unread": unread,
        "reader": {"upto_id": upto_id, "upto_ts": upto_ts},
    })))
}

#[derive(Deserialize)]
struct TimelineReadBody {
    upto_id: String,
}

async fn timeline_read(
    State(a): State<Shared>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
    body: Result<Json<TimelineReadBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, axum::response::Response> {
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => {
            let text = rejection.body_text();
            if text.contains("missing field `upto_id`") {
                return Err(timeline_validation(vec![json!({
                    "type": "missing",
                    "loc": ["body", "upto_id"],
                    "msg": "Field required",
                    "input": {},
                })]));
            }
            if matches!(
                rejection,
                axum::extract::rejection::JsonRejection::JsonSyntaxError(_)
            ) {
                return Err(timeline_validation(vec![json!({
                    "type": "json_invalid",
                    "loc": ["body"],
                    "msg": "JSON decode error",
                    "input": {},
                })]));
            }
            return Err(timeline_validation(vec![json!({
                "type": "string_type",
                "loc": ["body", "upto_id"],
                "msg": "Input should be a valid string",
                "input": text,
            })]));
        }
    };
    if body.upto_id.is_empty() {
        return Err(timeline_validation(vec![json!({
            "type": "string_too_short",
            "loc": ["body", "upto_id"],
            "msg": "String should have at least 1 character",
            "input": "",
            "ctx": {"min_length": 1},
        })]));
    }
    let hub = crate::rt::timeline::hub_timeline(&a.root).unwrap_or_default();
    if !hub.timeline_enabled {
        return Err(timeline_error(
            StatusCode::CONFLICT,
            crate::rt::assets::t("server.timeline_disabled", &[]),
        ));
    }
    let shared_dir = a.root.join("shared");
    let item = crate::rt::timeline::find_item(&shared_dir, &body.upto_id)
        .filter(|item| item.get("company").and_then(Value::as_str) == Some(hub.company.as_str()));
    let Some(item) = item else {
        return Err(timeline_error(
            StatusCode::NOT_FOUND,
            crate::rt::assets::t(
                "server.timeline_item_not_found",
                &[("item_id", body.upto_id.as_str())],
            ),
        ));
    };
    let username = user
        .map(|axum::extract::Extension(u)| u.username)
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "human".to_string());
    let reader = format!("human:{username}");
    let now = (a.now)().with_timezone(&crate::rt::state::app_offset());
    let changed =
        crate::rt::timeline::advance_timeline_read(&shared_dir, &reader, &body.upto_id, now);
    let reads = crate::rt::timeline::load_timeline_reads(&shared_dir);
    let (upto_id, upto_ts) = crate::rt::timeline::reader_record(&reads, &reader);
    let upto_id = if upto_id.is_empty() {
        body.upto_id.clone()
    } else {
        upto_id
    };
    let upto_ts = if upto_ts.is_empty() {
        item.get("ts")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        upto_ts
    };
    Ok(Json(json!({
        "changed": changed,
        "upto_id": upto_id,
        "upto_ts": upto_ts,
    })))
}

#[cfg(test)]
mod scheduler_tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;

    fn frozen_now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00+09:00")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    #[tokio::test]
    async fn scheduler_reads_cron_logs_and_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let alice = root.join("animas/alice");
        fs::create_dir_all(alice.join("state/cron_logs")).unwrap();
        fs::write(alice.join("IDENTITY.md"), "Alice").unwrap();
        fs::write(
            alice.join("cron.md"),
            "## daily\nschedule: 0 9 * * *\ntype: llm\nDaily report\n## fast\nschedule: */5 * * * *\ntype: llm\nFast\n",
        )
        .unwrap();
        let logs = alice.join("state/cron_logs");
        fs::write(
            logs.join("2026-12-19.jsonl"),
            "{\"task\":\"daily\",\"timestamp\":\"2026-12-19T09:00:00+09:00\",\"event\":\"fired\"}\n",
        )
        .unwrap();
        fs::write(
            logs.join("2026-12-20.jsonl"),
            "{\"task\":\"daily\",\"timestamp\":\"2026-12-20T09:00:00+09:00\",\"event\":\"fired\"}\n{\"task\":\"daily\",\"timestamp\":\"2026-12-21T09:00:00+09:00\",\"event\":\"skipped\"}\n{\"task\":\"daily\",\"timestamp\":\"2026-12-18T09:00:00+09:00\"}\nnot-json\n{\"task\":\"other\",\"timestamp\":\"2026-12-20T10:00:00+09:00\",\"event\":\"fired\"}\n",
        )
        .unwrap();
        let bob = root.join("animas/bob");
        fs::create_dir_all(&bob).unwrap();
        fs::write(
            bob.join("cron.md"),
            "## bob-only\nschedule: 0 9 * * *\ntype: llm\nBob\n",
        )
        .unwrap();

        let app = Arc::new(App {
            c1b: Default::default(),
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(root)),
            voice: Default::default(),
            root: root.to_path_buf(),
            state: root.join("state"),
            people: Default::default(),
            db: Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
            auto: Vec::new(),
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only: false,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: frozen_now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            media_proxy: Default::default(),
            system: Default::default(),
        });
        let Json(body) = scheduler(State(app)).await.unwrap();
        assert_eq!(body["running"], false);
        assert_eq!(body["system_jobs"], json!([]));
        let jobs = body["anima_jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0]["id"], "cron-alice-0");
        assert_eq!(jobs[0]["name"], "daily");
        assert_eq!(jobs[0]["anima"], "alice");
        assert_eq!(jobs[0]["type"], "llm");
        assert_eq!(jobs[0]["last_run"], "2026-12-20T09:00:00+09:00");
        assert_eq!(jobs[0]["next_run"], "2026-12-21T09:00:00+09:00");
        assert_eq!(jobs[0]["diagnostics"], json!([]));
        assert_eq!(jobs[1]["id"], "cron-alice-1");
        assert_eq!(jobs[1]["name"], "fast");
        assert_eq!(jobs[1]["last_run"], Value::Null);
        assert_eq!(jobs[1]["next_run"], "2026-12-20T12:00:00+09:00");
        assert_eq!(jobs[1]["diagnostics"], json!(["high_frequency_llm"]));
    }
}
