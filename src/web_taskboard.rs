//! v1 task-board and external-tasks browser API handlers.
use super::Shared;
use crate::auth::RequestUser;
use crate::rt::board::actions::{find_task_matches, run_board_action};
use crate::rt::board::queue::TaskQueueManager;
use crate::rt::board::store::Board;
use crate::rt::board::view::{BoardColumn, BoardRow};
use crate::rt::internal_api::validation::{
    parse_model_request, query_bool_result, query_int, validation_body,
};
use crate::rt::paths;
use crate::rt::prompt_inputs::fsutil::{parse_python_datetime, py_str, py_truthy};
use crate::rt::system::external_tasks::{ExternalTask, ExternalTaskStore};
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, FixedOffset};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path as FsPath;

type Out = Result<Json<Value>, (StatusCode, Json<Value>)>;
type HttpResult<T> = Result<T, (StatusCode, Json<Value>)>;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/task-board", get(list_task_board))
        .route("/api/task-board/summary", get(task_board_summary))
        .route("/api/task-board/outcomes", get(task_board_outcomes))
        .route("/api/external-tasks", get(get_external_tasks))
        .route(
            "/api/task-board/{anima_name}/{task_id}/cancel",
            post(cancel_task),
        )
}

fn detail_error(status: StatusCode, detail: Value) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"detail": detail})))
}

fn taskboard_unavailable() -> (StatusCode, Json<Value>) {
    detail_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"error": "taskboard_unavailable", "message": "TaskBoard API failed"}),
    )
}

fn jst() -> FixedOffset {
    FixedOffset::east_opt(9 * 3600).expect("valid JST offset")
}

fn ensure_known_anima(
    animas_dir: &FsPath,
    anima_names: &[String],
    anima_name: &str,
) -> HttpResult<()> {
    if anima_names.iter().any(|name| name == anima_name) || animas_dir.join(anima_name).is_dir() {
        return Ok(());
    }
    Err(detail_error(
        StatusCode::NOT_FOUND,
        json!({"error": "anima_not_found", "anima_name": anima_name}),
    ))
}

fn selected_anima_names(
    animas_dir: &FsPath,
    anima_names: &[String],
    assignee: Option<&str>,
) -> HttpResult<Vec<String>> {
    match assignee {
        None => {
            let names: BTreeSet<String> = anima_names.iter().cloned().collect();
            Ok(names.into_iter().collect())
        }
        Some(name) => {
            ensure_known_anima(animas_dir, anima_names, name)?;
            Ok(vec![name.to_string()])
        }
    }
}

fn count_terminal_rows(store: &Board, owner: Option<&str>) -> anyhow::Result<i64> {
    if !store.has_database() {
        return Ok(0);
    }
    store.with_read(|db| {
        let (sql, params): (&str, Vec<rusqlite::types::Value>) = match owner {
            Some(owner) => (
                "SELECT COUNT(*) FROM tasks t WHERE json_extract(t.entry_json,'$.status') IN ('done','cancelled') AND t.anima=?",
                vec![rusqlite::types::Value::Text(owner.to_string())],
            ),
            None => (
                "SELECT COUNT(*) FROM tasks t WHERE json_extract(t.entry_json,'$.status') IN ('done','cancelled')",
                Vec::new(),
            ),
        };
        let count: i64 = db.query_row(sql, rusqlite::params_from_iter(params.iter()), |row| {
            row.get(0)
        })?;
        Ok(count)
    })
}

fn column_counts(rows: &[BoardRow]) -> [i64; 4] {
    let mut counts = [0; 4];
    for row in rows {
        let index = match row.column {
            BoardColumn::Todo => 0,
            BoardColumn::Running => 1,
            BoardColumn::Waiting => 2,
            BoardColumn::Done => 3,
        };
        counts[index] += 1;
    }
    counts
}

fn columns_json(counts: [i64; 4]) -> Value {
    Value::Array(vec![
        json!({"id": "todo", "title": "Todo", "count": counts[0]}),
        json!({"id": "running", "title": "Running", "count": counts[1]}),
        json!({"id": "waiting", "title": "Waiting", "count": counts[2]}),
        json!({"id": "done", "title": "Done", "count": counts[3]}),
    ])
}

fn corrupt_queue_lines(animas_dir: &FsPath, selected_names: &[String]) -> HttpResult<i64> {
    let mut total = 0i64;
    for name in selected_names {
        let manager = TaskQueueManager::new(animas_dir.join(name), true)
            .map_err(|_| taskboard_unavailable())?;
        let status = manager
            .store
            .maintenance_status(name)
            .map_err(|_| taskboard_unavailable())?;
        total += status
            .get("invalid_import_rows")
            .and_then(Value::as_i64)
            .unwrap_or(0);
    }
    Ok(total)
}

#[derive(Deserialize, Default)]
struct BoardParams {
    assignee: Option<String>,
    column: Option<String>,
    include_archived: Option<String>,
    q: Option<String>,
    history_limit: Option<String>,
}

fn parse_board_column(raw: &str) -> Option<BoardColumn> {
    match raw {
        "todo" => Some(BoardColumn::Todo),
        "running" => Some(BoardColumn::Running),
        "waiting" => Some(BoardColumn::Waiting),
        "done" => Some(BoardColumn::Done),
        _ => None,
    }
}

fn enum_query_error(field: &str, raw: &str, expected: &str) -> Value {
    json!({
        "type": "enum",
        "loc": ["query", field],
        "msg": format!("Input should be {expected}"),
        "input": raw,
        "ctx": {"expected": expected},
    })
}

async fn list_task_board(State(a): State<Shared>, Query(params): Query<BoardParams>) -> Out {
    let mut errors = Vec::new();
    let include_archived =
        match query_bool_result(params.include_archived.as_deref(), "include_archived") {
            Ok(value) => value,
            Err(mut items) => {
                errors.append(&mut items);
                false
            }
        };
    let history_limit = match query_int(
        params.history_limit.as_deref(),
        "history_limit",
        500,
        0,
        5000,
    ) {
        Ok(value) => value,
        Err(mut items) => {
            errors.append(&mut items);
            500
        }
    };
    let column = match params.column.as_deref() {
        None => None,
        Some(raw) => match parse_board_column(raw) {
            Some(column) => Some(column),
            None => {
                errors.push(enum_query_error(
                    "column",
                    raw,
                    "'todo', 'running', 'waiting' or 'done'",
                ));
                None
            }
        },
    };
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(validation_body(errors)),
        ));
    }

    let root = a.root.clone();
    let assignee = params.assignee;
    let search = params.q;
    let result = tokio::task::spawn_blocking(move || -> HttpResult<Value> {
        let animas_dir = root.join("animas");
        let anima_names = paths::enabled_anima_names_in(&root);
        let selected_names = selected_anima_names(&animas_dir, &anima_names, assignee.as_deref())?;
        let store = Board::open_read_only(&root).map_err(|_| taskboard_unavailable())?;
        let limit = if include_archived { history_limit } else { 0 };
        let mut rows = match assignee.as_deref() {
            None => store
                .list_board(None, None, true, limit, search.as_deref())
                .map_err(|_| taskboard_unavailable())?,
            Some(name) => store
                .list_board(Some(name), Some(name), false, limit, search.as_deref())
                .map_err(|_| taskboard_unavailable())?,
        };
        if let Some(column) = column {
            rows.retain(|row| row.column == column);
        }
        let counts = column_counts(&rows);
        let mut active = 0i64;
        let mut archived = 0i64;
        for row in &rows {
            if row.visibility == "active" {
                active += 1;
            } else if row.visibility == "archived" {
                archived += 1;
            }
        }
        let tasks = rows
            .iter()
            .map(|row| serde_json::to_value(row).map_err(|_| taskboard_unavailable()))
            .collect::<HttpResult<Vec<Value>>>()?;
        let history_truncated = if limit <= 0 {
            false
        } else {
            count_terminal_rows(&store, assignee.as_deref()).map_err(|_| taskboard_unavailable())?
                > limit
        };
        let corrupt = corrupt_queue_lines(&animas_dir, &selected_names)?;
        Ok(json!({
            "columns": columns_json(counts),
            "tasks": tasks,
            "counts": {"active": active, "archived": archived},
            "meta": {
                "history_limit": if include_archived { json!(history_limit) } else { Value::Null },
                "history_truncated": history_truncated,
                "warnings": {"corrupt_task_queue_lines": corrupt},
            },
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Ok(Json(value)),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(taskboard_unavailable()),
    }
}

async fn task_board_summary(State(a): State<Shared>) -> Out {
    let root = a.root.clone();
    let result = tokio::task::spawn_blocking(move || -> HttpResult<Value> {
        let anima_names = paths::enabled_anima_names_in(&root);
        let store = Board::open_read_only(&root).map_err(|_| taskboard_unavailable())?;
        let summary = store
            .summarize_board(&anima_names)
            .map_err(|_| taskboard_unavailable())?;
        Ok(Value::Object(summary))
    })
    .await;
    match result {
        Ok(Ok(value)) => Ok(Json(value)),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(taskboard_unavailable()),
    }
}

#[derive(Default)]
struct LedgerRecord {
    id: String,
    objective: String,
    last_step: String,
    artifacts: Vec<String>,
    state: String,
    closed_at: String,
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_initiatives(text: &str) -> Vec<LedgerRecord> {
    let mut records: Vec<LedgerRecord> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(event)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = event.get("id").and_then(Value::as_str) else {
            continue;
        };
        let op = event.get("op").and_then(Value::as_str).unwrap_or("");
        match op {
            "open" => {
                if !records.iter().any(|r| r.id == id) {
                    records.push(LedgerRecord {
                        id: id.to_string(),
                        objective: event
                            .get("objective")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        last_step: event
                            .get("last_step")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        artifacts: string_list(event.get("artifacts")),
                        state: event
                            .get("state")
                            .and_then(Value::as_str)
                            .unwrap_or("open")
                            .to_string(),
                        closed_at: event
                            .get("closed_at")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
            "step" => {
                if let Some(record) = records.iter_mut().find(|r| r.id == id) {
                    if let Some(step) = event.get("step").and_then(Value::as_str) {
                        record.last_step = step.to_string();
                    }
                    if event.contains_key("artifacts") {
                        record.artifacts = string_list(event.get("artifacts"));
                    }
                }
            }
            "state" | "close" => {
                if let Some(record) = records.iter_mut().find(|r| r.id == id) {
                    if let Some(state) = event.get("state").and_then(Value::as_str) {
                        record.state = state.to_string();
                    } else if op == "close" {
                        record.state = "done".to_string();
                    }
                    if let Some(closed_at) = event.get("closed_at").and_then(Value::as_str) {
                        record.closed_at = closed_at.to_string();
                    }
                }
            }
            _ => {}
        }
    }
    records
}

fn take_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn initiative_outcomes(owner: &str, text: &str) -> Vec<Value> {
    let mut completed: Vec<LedgerRecord> = parse_initiatives(text)
        .into_iter()
        .filter(|record| record.state == "done" && !record.closed_at.is_empty())
        .collect();
    completed.sort_by(|a, b| b.closed_at.cmp(&a.closed_at));
    completed.truncate(5);
    completed
        .into_iter()
        .map(|record| {
            let artifact = record.artifacts.last().cloned().unwrap_or_default();
            json!({
                "owner": owner,
                "id": record.id,
                "kind": "initiative",
                "title": take_chars(&record.objective, 160),
                "result": take_chars(&record.last_step, 200),
                "artifact": artifact,
                "ts": record.closed_at,
            })
        })
        .collect()
}

fn collect_task_outcomes(root: &FsPath, names: &BTreeSet<String>) -> anyhow::Result<Vec<Value>> {
    let store = Board::open_read_only(root)?;
    let mut out = Vec::new();
    for row in store.history_rows(None, 30)? {
        let Some(anima) = row.get("anima").and_then(Value::as_str) else {
            continue;
        };
        if !names.contains(anima) {
            continue;
        }
        if row.get("status").and_then(Value::as_str) != Some("done") {
            continue;
        }
        let note = row
            .get("meta")
            .and_then(Value::as_object)
            .and_then(|meta| meta.get("result_note"))
            .filter(|value| py_truthy(value));
        let Some(note) = note else {
            continue;
        };
        let task_id = row
            .get("task_id")
            .and_then(Value::as_str)
            .or_else(|| row.get("canonical_task_id").and_then(Value::as_str))
            .unwrap_or("");
        let title_source = row
            .get("summary")
            .filter(|value| py_truthy(value))
            .map(py_str)
            .unwrap_or_else(|| task_id.to_string());
        let updated = row.get("updated_at").map(py_str).unwrap_or_default();
        out.push(json!({
            "owner": anima,
            "id": task_id,
            "kind": "task",
            "title": take_chars(&title_source, 160),
            "result": take_chars(&py_str(note), 200),
            "ts": updated,
        }));
    }
    Ok(out)
}

async fn task_board_outcomes(State(a): State<Shared>) -> Out {
    let root = a.root.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let animas_dir = root.join("animas");
        let anima_names = paths::enabled_anima_names_in(&root);
        let names: BTreeSet<String> = anima_names.iter().cloned().collect();
        let mut initiatives: Vec<Value> = Vec::new();
        for name in &anima_names {
            let anima_dir = animas_dir.join(name);
            let ledger = anima_dir.join("state").join("initiatives.jsonl");
            let Ok(anima_canon) = fs::canonicalize(&anima_dir) else {
                continue;
            };
            let Ok(ledger_canon) = fs::canonicalize(&ledger) else {
                continue;
            };
            if !ledger_canon.starts_with(&anima_canon) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&ledger_canon) else {
                continue;
            };
            initiatives.extend(initiative_outcomes(name, &text));
        }
        let mut tasks = collect_task_outcomes(&root, &names)?;
        tasks.truncate(3);
        initiatives.sort_by(|a, b| {
            let left = a.get("ts").and_then(Value::as_str).unwrap_or("");
            let right = b.get("ts").and_then(Value::as_str).unwrap_or("");
            right.cmp(left)
        });
        initiatives.truncate(5);
        let mut items = initiatives;
        items.extend(tasks);
        items.sort_by(|a, b| {
            let left = a.get("ts").and_then(Value::as_str).unwrap_or("");
            let right = b.get("ts").and_then(Value::as_str).unwrap_or("");
            right.cmp(left)
        });
        Ok(json!({"items": items}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Ok(Json(value)),
        Ok(Err(_)) | Err(_) => Err(taskboard_unavailable()),
    }
}

#[derive(Deserialize, Default)]
struct ExternalParams {
    limit: Option<String>,
    offset: Option<String>,
    status: Option<String>,
    source_type: Option<String>,
    since: Option<String>,
    sort: Option<String>,
    order: Option<String>,
}

const VALID_SORT_KEYS: [&str; 3] = ["priority", "created_at", "last_updated_at"];
const VALID_ORDER: [&str; 2] = ["asc", "desc"];
const VALID_STATUSES: [&str; 4] = ["open", "in_progress", "done", "cancelled"];
const VALID_SOURCES: [&str; 7] = [
    "github", "slack", "gmail", "chatwork", "jira", "notion", "other",
];

fn external_error(
    status: StatusCode,
    code: &str,
    message: String,
    details: Value,
) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message,
                "details": details,
            }
        })),
    )
}

fn sorted_str<'a>(items: &'a [&'a str]) -> Vec<&'a str> {
    let mut out = items.to_vec();
    out.sort_unstable();
    out
}

fn split_filter(raw: &str) -> BTreeSet<String> {
    raw.split(',')
        .map(|value| value.trim().to_string())
        .collect()
}

fn task_updated_since(task: &ExternalTask, since: DateTime<FixedOffset>) -> bool {
    let Ok(updated) = parse_python_datetime(&task.last_updated_at, jst()) else {
        return false;
    };
    updated >= since
}

async fn get_external_tasks(State(a): State<Shared>, Query(params): Query<ExternalParams>) -> Out {
    let mut errors = Vec::new();
    let limit = match query_int(params.limit.as_deref(), "limit", 20, 1, 100) {
        Ok(value) => value,
        Err(mut items) => {
            errors.append(&mut items);
            20
        }
    };
    let offset = match query_int(params.offset.as_deref(), "offset", 0, 0, i64::MAX) {
        Ok(value) => value,
        Err(mut items) => {
            errors.append(&mut items);
            0
        }
    };
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(validation_body(errors)),
        ));
    }

    let sort = params.sort.unwrap_or_else(|| "priority".to_string());
    if !VALID_SORT_KEYS.contains(&sort.as_str()) {
        let allowed = VALID_SORT_KEYS
            .iter()
            .map(|value| json!(value))
            .collect::<Vec<_>>();
        return Err(external_error(
            StatusCode::BAD_REQUEST,
            "INVALID_PARAMETER",
            format!(
                "Invalid value for 'sort': must be one of {}.",
                VALID_SORT_KEYS.join(", ")
            ),
            json!([{"field": "sort", "value": sort, "allowed": allowed}]),
        ));
    }
    let order = params.order.unwrap_or_else(|| "desc".to_string());
    if !VALID_ORDER.contains(&order.as_str()) {
        let allowed = VALID_ORDER
            .iter()
            .map(|value| json!(value))
            .collect::<Vec<_>>();
        return Err(external_error(
            StatusCode::BAD_REQUEST,
            "INVALID_PARAMETER",
            "Invalid value for 'order': must be 'asc' or 'desc'.".to_string(),
            json!([{"field": "order", "value": order, "allowed": allowed}]),
        ));
    }

    let status_filter = match params.status.as_deref().filter(|raw| !raw.is_empty()) {
        None => None,
        Some(raw) => {
            let values = split_filter(raw);
            let invalid: Vec<&str> = values
                .iter()
                .map(String::as_str)
                .filter(|value| !VALID_STATUSES.contains(value))
                .collect();
            if !invalid.is_empty() {
                let allowed = sorted_str(&VALID_STATUSES);
                return Err(external_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "INVALID_FILTER",
                    format!(
                        "Unknown status: '{}'. Allowed values: {}.",
                        invalid.join(", "),
                        allowed.join(", ")
                    ),
                    json!([{"field": "status", "value": raw, "allowed": allowed}]),
                ));
            }
            Some(values)
        }
    };
    let source_filter = match params.source_type.as_deref().filter(|raw| !raw.is_empty()) {
        None => None,
        Some(raw) => {
            let values = split_filter(raw);
            let invalid: Vec<&str> = values
                .iter()
                .map(String::as_str)
                .filter(|value| !VALID_SOURCES.contains(value))
                .collect();
            if !invalid.is_empty() {
                let allowed = sorted_str(&VALID_SOURCES);
                return Err(external_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "INVALID_FILTER",
                    format!(
                        "Unknown source_type: '{}'. Allowed values: {}.",
                        invalid.join(", "),
                        allowed.join(", ")
                    ),
                    json!([{"field": "source_type", "value": raw, "allowed": allowed}]),
                ));
            }
            Some(values)
        }
    };
    let since_dt = match params.since.as_deref().filter(|raw| !raw.is_empty()) {
        None => None,
        Some(raw) => match parse_python_datetime(raw, jst()) {
            Ok(value) => Some(value),
            Err(_) => {
                return Err(external_error(
                    StatusCode::BAD_REQUEST,
                    "INVALID_PARAMETER",
                    "Invalid value for 'since': must be ISO 8601 format.".to_string(),
                    json!([{"field": "since", "value": raw, "constraint": "ISO 8601"}]),
                ));
            }
        },
    };

    let root = a.root.clone();
    let result = tokio::task::spawn_blocking(move || -> Value {
        let snapshot = ExternalTaskStore::new(paths::external_tasks_store_path_in(&root)).load();
        let mut tasks: Vec<ExternalTask> = snapshot
            .tasks
            .into_iter()
            .filter(|task| {
                status_filter
                    .as_ref()
                    .is_none_or(|values| values.contains(&task.status))
            })
            .filter(|task| {
                source_filter
                    .as_ref()
                    .is_none_or(|values| values.contains(&task.source_type))
            })
            .filter(|task| since_dt.is_none_or(|since| task_updated_since(task, since)))
            .collect();
        let reverse = order == "desc";
        if sort == "priority" {
            tasks.sort_by(|a, b| {
                let ordering = a
                    .priority
                    .cmp(&b.priority)
                    .then_with(|| a.created_at.cmp(&b.created_at));
                if reverse {
                    ordering.reverse()
                } else {
                    ordering
                }
            });
        } else {
            tasks.sort_by(|a, b| {
                let ordering = if sort == "created_at" {
                    a.created_at.cmp(&b.created_at)
                } else {
                    a.last_updated_at.cmp(&b.last_updated_at)
                };
                if reverse {
                    ordering.reverse()
                } else {
                    ordering
                }
            });
        }
        let total_count = tasks.len() as i64;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let end = start
            .saturating_add(usize::try_from(limit).unwrap_or(usize::MAX))
            .min(tasks.len());
        let data: Vec<Value> = if start >= tasks.len() {
            Vec::new()
        } else {
            tasks[start..end]
                .iter()
                .filter_map(|task| serde_json::to_value(task).ok())
                .collect()
        };
        let has_more = offset.saturating_add(limit) < total_count;
        let mut sources = Map::new();
        for (name, health) in snapshot.sources {
            sources.insert(
                name,
                json!({
                    "status": health.status,
                    "collected_at": health.collected_at,
                    "error": health.error,
                }),
            );
        }
        json!({
            "data": data,
            "meta": {
                "total_count": total_count,
                "limit": limit,
                "offset": offset,
                "has_more": has_more,
                "last_collected_at": snapshot.last_collected_at,
                "sources": sources,
            }
        })
    })
    .await;
    match result {
        Ok(value) => Ok(Json(value)),
        Err(_) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "internal error"})),
        )),
    }
}

fn validate_cancel_request(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    match map.get("reason") {
        None => errors.push(json!({
            "type": "missing",
            "loc": ["body", "reason"],
            "msg": "Field required",
            "input": Value::Object(map.clone()),
        })),
        Some(Value::String(value)) if value.is_empty() => errors.push(json!({
            "type": "string_too_short",
            "loc": ["body", "reason"],
            "msg": "String should have at least 1 character",
            "input": value,
            "ctx": {"min_length": 1},
        })),
        Some(Value::String(_)) => {}
        Some(other) => errors.push(json!({
            "type": "string_type",
            "loc": ["body", "reason"],
            "msg": "Input should be a valid string",
            "input": other,
        })),
    }
}

async fn cancel_task(
    State(a): State<Shared>,
    Path((anima_name, task_id)): Path<(String, String)>,
    user: Option<Extension<RequestUser>>,
    request: Request,
) -> Out {
    let payload = parse_model_request(request, validate_cancel_request)
        .await
        .map_err(|err| {
            (
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(err.body),
            )
        })?;
    let reason = payload
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let actor = crate::api::request_username(user.as_deref());
    let root = a.root.clone();
    let result = tokio::task::spawn_blocking(move || -> HttpResult<Value> {
        let animas_dir = root.join("animas");
        let anima_names = paths::enabled_anima_names_in(&root);
        ensure_known_anima(&animas_dir, &anima_names, &anima_name)?;
        let store = Board::open(&root).map_err(|_| taskboard_unavailable())?;
        let matches = find_task_matches(&store, &task_id, Some(&anima_name))
            .map_err(|_| taskboard_unavailable())?;
        if matches.is_empty() {
            return Err(detail_error(
                StatusCode::NOT_FOUND,
                json!({"error": "task_not_found", "task_id": task_id}),
            ));
        }
        match run_board_action(
            &store,
            &animas_dir,
            &actor,
            "cancel",
            &task_id,
            None,
            Some(&reason),
            Some(&anima_name),
            true,
        ) {
            Ok(result) => Ok(json!({"ok": true, "result": result})),
            Err(err) => Err(detail_error(
                StatusCode::CONFLICT,
                json!({"error": "board_action_refused", "message": err.message}),
            )),
        }
    })
    .await;
    match result {
        Ok(Ok(value)) => Ok(Json(value)),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(taskboard_unavailable()),
    }
}
