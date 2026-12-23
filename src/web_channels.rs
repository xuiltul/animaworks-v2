//! v1-compatible read-only Board (channel) and DM aggregate endpoints.
use super::*;
use crate::rt::comms::channels::{
    self, BoardAction, BoardRuntime, PostOptions, Principal, post_to_board,
};
use axum::routing::put;
use chrono::TimeZone;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path as FsPath;

type Out = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn fail(code: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (code, Json(json!({"detail": msg.into()})))
}

fn bad(msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    fail(StatusCode::BAD_REQUEST, msg)
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/flows", get(flows))
        .route("/api/channels", get(channels_list))
        .route(
            "/api/channels/{name}",
            get(channel_messages).post(post_channel),
        )
        .route("/api/channels/{name}/settings", put(put_channel_settings))
        .route("/api/channels/{name}/read", post(mark_channel_read))
        .route("/api/channels/{name}/reads", get(channel_reads))
        .route("/api/channels/{name}/info", get(channel_info))
        .route(
            "/api/channels/{name}/mentions/{anima}",
            get(channel_mentions),
        )
        .route("/api/dm", get(dm_list))
        .route("/api/dm/{pair}", get(dm_pair))
}

fn app_now_local(a: &App) -> chrono::DateTime<chrono::FixedOffset> {
    (a.now)().with_timezone(&jst())
}

fn py_int(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (neg, rest) = match trimmed.chars().next()? {
        '-' => (true, &trimmed[1..]),
        '+' => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let mut value: i64 = 0;
    let mut saw_digit = false;
    let mut prev_underscore = false;
    for ch in rest.chars() {
        if ch == '_' {
            if !saw_digit || prev_underscore {
                return None;
            }
            prev_underscore = true;
            continue;
        }
        let digit = ch.to_digit(10)?;
        prev_underscore = false;
        saw_digit = true;
        value = value.saturating_mul(10).saturating_add(i64::from(digit));
    }
    if !saw_digit || prev_underscore {
        return None;
    }
    if neg {
        if value == i64::MAX {
            Some(i64::MIN)
        } else {
            Some(-value)
        }
    } else {
        Some(value)
    }
}

async fn flows(
    State(a): State<Shared>,
    raw: axum::extract::RawQuery,
    request_user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
) -> Out {
    let params = crate::web::raw_query_params(raw.0.as_deref());
    let days_raw = params.get("days").map(String::as_str).unwrap_or("30");
    let days_value = match py_int(days_raw) {
        Some(value) if value == 7 || value == 30 => value,
        _ => {
            return Err(bad(format!("Invalid days: {}", py_repr(days_raw))));
        }
    };
    let via = params.get("via").map(String::as_str).unwrap_or("all");
    if !matches!(via, "all" | "board" | "dm") {
        return Err(bad(format!("Invalid via: {}", py_repr(via))));
    }
    let username = crate::api::request_username(request_user.as_deref());
    let shared_dir = a.root.join("shared");
    let now = app_now_local(&a);
    let via_owned = via.to_string();
    let result = tokio::task::spawn_blocking(move || {
        crate::rt::comms::flows::build_flows(&shared_dir, days_value, &via_owned, &username, now)
    })
    .await
    .map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))?;
    Ok(Json(result))
}

fn pydantic_err(kind: &str, loc: Value, msg: &str, input: Value) -> Value {
    let mut e = Map::new();
    e.insert("type".into(), Value::String(kind.into()));
    e.insert("loc".into(), loc);
    e.insert("msg".into(), Value::String(msg.into()));
    e.insert("input".into(), input);
    Value::Object(e)
}

fn body_loc(field: &str) -> Value {
    Value::Array(vec![
        Value::String("body".into()),
        Value::String(field.into()),
    ])
}

fn parse_channel_json(body: &[u8]) -> Result<Value, (StatusCode, Json<Value>)> {
    let raw = strip_ascii(body);
    if raw.is_empty() {
        let e = pydantic_err(
            "missing",
            Value::Array(vec![Value::String("body".into())]),
            "Field required",
            json!({}),
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [e]})),
        ));
    }
    match serde_json::from_slice::<Value>(raw) {
        Ok(v) => Ok(v),
        Err(err) => {
            let e = pydantic_err(
                "json_invalid",
                Value::Array(vec![Value::String("body".into())]),
                "JSON decode error",
                json!({}),
            );
            let _ = err;
            Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": [e]})),
            ))
        }
    }
}

struct ChannelPostBody {
    text: String,
    _from_name: String,
    reply_to: Option<String>,
}

fn parse_channel_post(body: &[u8]) -> Result<ChannelPostBody, (StatusCode, Json<Value>)> {
    let raw = parse_channel_json(body)?;
    let Value::Object(obj) = &raw else {
        let e = pydantic_err(
            "model_attributes_type",
            Value::Array(vec![Value::String("body".into())]),
            "Input should be a valid dictionary or object to extract fields from",
            raw.clone(),
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [e]})),
        ));
    };
    let mut errors: Vec<Value> = Vec::new();
    let text = match obj.get("text") {
        None => {
            errors.push(pydantic_err(
                "missing",
                body_loc("text"),
                "Field required",
                raw.clone(),
            ));
            String::new()
        }
        Some(Value::String(s)) => {
            if s.chars().count() > 10000 {
                let mut e = pydantic_err(
                    "string_too_long",
                    body_loc("text"),
                    "String should have at most 10000 characters",
                    Value::String(s.clone()),
                );
                if let Value::Object(eo) = &mut e {
                    let mut ctx = Map::new();
                    ctx.insert("max_length".into(), Value::from(10000));
                    eo.insert("ctx".into(), Value::Object(ctx));
                }
                errors.push(e);
            }
            s.clone()
        }
        Some(v) => {
            errors.push(pydantic_err(
                "string_type",
                body_loc("text"),
                "Input should be a valid string",
                v.clone(),
            ));
            String::new()
        }
    };
    let from_name = match obj.get("from_name") {
        None => "human".to_string(),
        Some(Value::String(s)) => {
            if s.is_empty() {
                let mut e = pydantic_err(
                    "string_too_short",
                    body_loc("from_name"),
                    "String should have at least 1 character",
                    Value::String(s.clone()),
                );
                if let Value::Object(eo) = &mut e {
                    let mut ctx = Map::new();
                    ctx.insert("min_length".into(), Value::from(1));
                    eo.insert("ctx".into(), Value::Object(ctx));
                }
                errors.push(e);
            }
            s.clone()
        }
        Some(v) => {
            errors.push(pydantic_err(
                "string_type",
                body_loc("from_name"),
                "Input should be a valid string",
                v.clone(),
            ));
            String::new()
        }
    };
    let reply_to = match obj.get("reply_to") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(v) => {
            errors.push(pydantic_err(
                "string_type",
                body_loc("reply_to"),
                "Input should be a valid string",
                v.clone(),
            ));
            None
        }
    };
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": errors})),
        ));
    }
    Ok(ChannelPostBody {
        text,
        _from_name: from_name,
        reply_to,
    })
}

#[derive(Default, Clone)]
struct ChannelSettingsBody {
    description: Option<String>,
    access: Option<String>,
    members: Option<Vec<String>>,
}

fn parse_settings_body(
    body: &[u8],
    headers: &axum::http::HeaderMap,
) -> Result<ChannelSettingsBody, (StatusCode, Json<Value>)> {
    let bytes = strip_ascii(body);
    if bytes.is_empty() {
        let e = pydantic_err(
            "missing",
            Value::Array(vec![Value::String("body".into())]),
            "Field required",
            Value::Null,
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [e]})),
        ));
    }
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw = match serde_json::from_slice::<Value>(bytes) {
        Ok(v) => v,
        Err(_) => {
            if content_type.starts_with("text/plain") {
                let input = String::from_utf8_lossy(bytes).into_owned();
                let e = pydantic_err(
                    "model_attributes_type",
                    Value::Array(vec![Value::String("body".into())]),
                    "Input should be a valid dictionary or object to extract fields from",
                    Value::String(input),
                );
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": [e]})),
                ));
            }
            let e = pydantic_err(
                "json_invalid",
                Value::Array(vec![Value::String("body".into())]),
                "JSON decode error",
                json!({}),
            );
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": [e]})),
            ));
        }
    };
    let Value::Object(obj) = &raw else {
        let e = pydantic_err(
            "model_attributes_type",
            Value::Array(vec![Value::String("body".into())]),
            "Input should be a valid dictionary or object to extract fields from",
            raw.clone(),
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [e]})),
        ));
    };
    let mut errors: Vec<Value> = Vec::new();
    let description = match obj.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(v) => {
            errors.push(pydantic_err(
                "string_type",
                body_loc("description"),
                "Input should be a valid string",
                v.clone(),
            ));
            None
        }
    };
    let access = match obj.get("access") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if matches!(s.as_str(), "open" | "members" | "closed") => {
            Some(s.clone())
        }
        Some(v) => {
            let expected = "'open', 'members' or 'closed'";
            let mut e = pydantic_err(
                "literal_error",
                body_loc("access"),
                &format!("Input should be {expected}"),
                v.clone(),
            );
            if let Value::Object(eo) = &mut e {
                let mut ctx = Map::new();
                ctx.insert("expected".into(), Value::String(expected.into()));
                eo.insert("ctx".into(), Value::Object(ctx));
            }
            errors.push(e);
            None
        }
    };
    let members = match obj.get("members") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut values: Vec<String> = Vec::new();
            let mut ok = true;
            for (index, item) in items.iter().enumerate() {
                match item {
                    Value::String(s) => values.push(s.clone()),
                    v => {
                        ok = false;
                        errors.push(pydantic_err(
                            "string_type",
                            json!(["body", "members", index]),
                            "Input should be a valid string",
                            v.clone(),
                        ));
                    }
                }
            }
            ok.then_some(values)
        }
        Some(v) => {
            errors.push(pydantic_err(
                "list_type",
                body_loc("members"),
                "Input should be a valid list",
                v.clone(),
            ));
            None
        }
    };
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": errors})),
        ));
    }
    Ok(ChannelSettingsBody {
        description,
        access,
        members,
    })
}

fn parse_channel_read(body: &[u8]) -> Result<String, (StatusCode, Json<Value>)> {
    let raw = parse_channel_json(body)?;
    let Value::Object(obj) = &raw else {
        let e = pydantic_err(
            "model_attributes_type",
            Value::Array(vec![Value::String("body".into())]),
            "Input should be a valid dictionary or object to extract fields from",
            raw.clone(),
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [e]})),
        ));
    };
    match obj.get("upto_id") {
        None => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v) => {
            let e = pydantic_err(
                "string_type",
                body_loc("upto_id"),
                "Input should be a valid string",
                v.clone(),
            );
            Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": [e]})),
            ))
        }
    }
}

fn channel_has_post(channel_file: &FsPath, post_id: &str) -> bool {
    let Ok(text) = fs::read_to_string(channel_file) else {
        return false;
    };
    text.lines().any(|line| {
        serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
            .as_deref()
            == Some(post_id)
    })
}

fn find_post_ts(channel_file: &FsPath, post_id: &str) -> Option<String> {
    let text = fs::read_to_string(channel_file).ok()?;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(Value::Object(obj)) = Some(v.clone())
            && obj.get("id").and_then(Value::as_str) == Some(post_id)
        {
            return Some(
                obj.get("ts")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
        }
    }
    None
}

/// v1 `GET /api/channels/{name}/reads` (`server/routes/channels.py` 634-656): the stored read
/// positions of one Board channel, after the same name, existence and read-access checks as
/// `POST /api/channels/{name}/read`.
async fn channel_reads(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
) -> Out {
    if let Err(msg) = channels::validate_name(&name, "name") {
        return Err(bad(msg));
    }
    let username = crate::api::request_username(user.as_deref());
    let root = a.root.clone();
    tokio::task::spawn_blocking(move || {
        let shared_dir = root.join("shared");
        if !shared_dir
            .join("channels")
            .join(format!("{name}.jsonl"))
            .exists()
        {
            return Err(fail(
                StatusCode::NOT_FOUND,
                format!("Channel '{name}' not found"),
            ));
        }
        let principal = Principal::human(username);
        if !channels::board_access(&shared_dir, &name, &principal, BoardAction::Read).allowed {
            return Err(fail(
                StatusCode::FORBIDDEN,
                format!("Access denied to channel '{name}'"),
            ));
        }
        let reads = channels::load_reads(&shared_dir, &name);
        Ok(Json(json!({
            "channel": name,
            "readers": reads.get("readers").cloned().unwrap_or(Value::Null),
            "picked": reads.get("picked").cloned().unwrap_or(Value::Null),
        })))
    })
    .await
    .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
}

fn anima_names(animas_dir: &FsPath) -> Vec<String> {
    let Ok(entries) = fs::read_dir(animas_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

fn record_kind(record: &Value) -> String {
    if let Some(kind) = record.get("kind").and_then(Value::as_str)
        && !kind.is_empty()
    {
        return kind.to_string();
    }
    let source = py_str_or_empty(record.get("source")).to_lowercase();
    match source.as_str() {
        "anima" => "anima",
        "human" => "human",
        "slack" | "discord" => "external_user",
        _ => "operator",
    }
    .to_string()
}

fn entry_ts(entry: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let raw = entry.get("ts").and_then(Value::as_str)?;
    if raw.is_empty() {
        return None;
    }
    channels::parse_ts_utc(raw)
}

/// v1 `GET /api/channels/{name}/info` (`server/routes/channels.py` 657-678), ported from
/// `channel_info` (`core/messaging/flows.py` 608-676).
async fn channel_info(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
) -> Out {
    if let Err(msg) = channels::validate_name(&name, "name") {
        return Err(bad(msg));
    }
    let username = crate::api::request_username(user.as_deref());
    let root = a.root.clone();
    let now = app_now_local(&a).with_timezone(&chrono::Utc);
    tokio::task::spawn_blocking(move || {
        let shared_dir = root.join("shared");
        if !shared_dir
            .join("channels")
            .join(format!("{name}.jsonl"))
            .exists()
        {
            return Err(fail(
                StatusCode::NOT_FOUND,
                format!("Channel '{name}' not found"),
            ));
        }
        let principal = Principal::human(username);
        if !channels::board_access(&shared_dir, &name, &principal, BoardAction::Read).allowed {
            return Err(fail(
                StatusCode::FORBIDDEN,
                format!("Access denied to channel '{name}'"),
            ));
        }

        let animas_dir = shared_dir
            .parent()
            .unwrap_or(FsPath::new("."))
            .join("animas");
        let anima_names = anima_names(&animas_dir);
        let meta = channels::load_channel_meta(&shared_dir, &name);
        let members = meta.map(|m| m.members).unwrap_or_default();

        let mention_targets: Vec<Value> = anima_names
            .iter()
            .filter(|anima_name| {
                let anima_principal = Principal::anima((*anima_name).clone(), &animas_dir);
                channels::board_access(
                    &shared_dir,
                    &name,
                    &anima_principal,
                    BoardAction::MentionTarget,
                )
                .allowed
            })
            .map(|anima_name| Value::String(anima_name.clone()))
            .collect();

        let reads = channels::load_reads(&shared_dir, &name);
        let readers_obj = reads.get("readers").and_then(Value::as_object);
        let mut reader_keys: Vec<&String> = readers_obj
            .map(|obj| obj.keys().collect())
            .unwrap_or_default();
        reader_keys.sort();
        let mut readers: Vec<Value> = Vec::new();
        for reader in reader_keys {
            let record = readers_obj
                .and_then(|obj| obj.get(reader))
                .unwrap_or(&Value::Null);
            let self_name = reader
                .split_once(':')
                .map(|(_, rest)| rest)
                .unwrap_or(reader.as_str());
            let unread = channels::unread_summary(&shared_dir, &name, reader, Some(self_name)).0;
            readers.push(json!({
                "reader": reader,
                "unread": unread,
                "updated_at": py_str_or_empty(record.get("updated_at")),
            }));
        }

        let cutoff = now - chrono::Duration::days(30);
        let known: HashSet<String> = anima_names.iter().cloned().collect();
        let mut mentions: BTreeMap<String, i64> = BTreeMap::new();
        let mut kinds = [0i64; 4];
        for entry in channels::read_board_entries(&shared_dir, &name) {
            let kind = record_kind(&entry);
            let category = match kind.as_str() {
                "anima" => 0,
                "human" => 1,
                "external" | "external_user" | "external_bot" => 2,
                _ => 3,
            };
            kinds[category] += 1;
            let Some(ts) = entry_ts(&entry) else {
                continue;
            };
            if ts < cutoff {
                continue;
            }
            let text = py_str_or_empty(entry.get("text"));
            for mention in channels::extract_mentions(&text, &known) {
                if mention != "all" {
                    *mentions.entry(mention).or_insert(0) += 1;
                }
            }
        }
        let mut mentions_30d: Vec<(String, i64)> = mentions.into_iter().collect();
        mentions_30d.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        mentions_30d.truncate(8);
        let mentions_30d: Vec<Value> = mentions_30d
            .into_iter()
            .map(|(name, count)| json!([name, count]))
            .collect();

        Ok(Json(json!({
            "members": members,
            "mention_targets": mention_targets,
            "readers": readers,
            "mentions_30d": mentions_30d,
            "kinds": {
                "anima": kinds[0],
                "human": kinds[1],
                "external": kinds[2],
                "operator": kinds[3],
            },
        })))
    })
    .await
    .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
}

/// v1 `GET /api/channels/{name}/mentions/{anima}` (`server/routes/channels.py` 792-813).
async fn channel_mentions(
    State(a): State<Shared>,
    Path((name, anima)): Path<(String, String)>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Out {
    // v1 `limit: int = 10` (pydantic: any integer, 422 when not one).
    let params = crate::web::raw_query_params(raw_query.as_deref());
    let limit = crate::rt::internal_api::validation::query_int(
        params.get("limit").map(String::as_str),
        "limit",
        10,
        i64::MIN,
        i64::MAX,
    )
    .map_err(|errors| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(crate::rt::internal_api::validation::validation_body(errors)),
        )
    })?;
    if let Err(msg) = channels::validate_name(&name, "name") {
        return Err(bad(msg));
    }
    let root = a.root.clone();
    tokio::task::spawn_blocking(move || {
        let shared_dir = root.join("shared");
        let animas_dir = shared_dir
            .parent()
            .unwrap_or(FsPath::new("."))
            .join("animas");
        let entries = channels::read_channel(
            &shared_dir,
            &name,
            1000,
            false,
            "human",
            "human",
            &animas_dir,
        )
        .map_err(bad)?;
        let known: HashSet<String> = HashSet::from([anima.clone()]);
        let target = anima.to_lowercase();
        let mut mentions: Vec<Value> = entries
            .into_iter()
            .filter(|entry| {
                let text = entry.get("text").and_then(Value::as_str).unwrap_or("");
                channels::extract_mentions(text, &known)
                    .iter()
                    .any(|mention| mention.to_lowercase() == target)
            })
            .collect();
        let len = mentions.len();
        let start = if limit > 0 {
            len.saturating_sub(usize::try_from(limit).unwrap_or(usize::MAX))
        } else if limit == 0 {
            0
        } else {
            usize::try_from(-limit).unwrap_or(usize::MAX).min(len)
        };
        if start >= len {
            mentions.clear();
        } else {
            mentions = mentions.split_off(start);
        }
        Ok(Json(json!({
            "channel": name,
            "anima": anima,
            "mentions": mentions,
            "count": mentions.len(),
        })))
    })
    .await
    .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
}

async fn mark_channel_read(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
    body: axum::body::Bytes,
) -> Out {
    let upto_id = parse_channel_read(&body)?;
    if let Err(msg) = channels::validate_name(&name, "name") {
        return Err(bad(msg));
    }
    let shared_dir = a.root.join("shared");
    let channel_file = shared_dir.join("channels").join(format!("{name}.jsonl"));
    if !channel_file.exists() {
        return Err(fail(
            StatusCode::NOT_FOUND,
            format!("Channel '{name}' not found"),
        ));
    }
    let username = crate::api::request_username(user.as_deref());
    let principal = Principal::human(username.clone());
    if !channels::board_access(&shared_dir, &name, &principal, BoardAction::Read).allowed {
        return Err(fail(
            StatusCode::FORBIDDEN,
            format!("Access denied to channel '{name}'"),
        ));
    }
    let Some(post_ts) = find_post_ts(&channel_file, &upto_id) else {
        return Err(fail(
            StatusCode::NOT_FOUND,
            format!("Post '{upto_id}' not found in channel '{name}'"),
        ));
    };
    let reader = format!("human:{username}");
    let runtime = BoardRuntime::new(
        a.root.clone(),
        std::env::vars().collect(),
        app_now_local(&a),
    )
    .with_events(a.events.clone());
    let changed = channels::advance_upto_hooked(
        &shared_dir,
        &name,
        &reader,
        Some(&upto_id),
        &post_ts,
        app_now_local(&a),
        runtime.ws_read_hook.as_ref(),
    );
    let reads = channels::load_reads(&shared_dir, &name);
    let current = reads
        .get("readers")
        .and_then(Value::as_object)
        .and_then(|r| r.get(&reader))
        .and_then(Value::as_object);
    let out_upto_id = current
        .and_then(|r| r.get("upto_id"))
        .and_then(Value::as_str)
        .unwrap_or(&upto_id)
        .to_string();
    let out_upto_ts = current
        .and_then(|r| r.get("upto_ts"))
        .and_then(Value::as_str)
        .unwrap_or(&post_ts)
        .to_string();
    Ok(Json(json!({
        "changed": changed,
        "upto_id": out_upto_id,
        "upto_ts": out_upto_ts,
    })))
}

async fn post_channel(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
    body: axum::body::Bytes,
) -> Out {
    let parsed = parse_channel_post(&body)?;
    if let Err(msg) = channels::validate_name(&name, "name") {
        return Err(bad(msg));
    }
    let from_name = match user.as_deref() {
        Some(u) if !u.username.is_empty() => u.username.clone(),
        _ => "human".to_string(),
    };
    let shared_dir = a.root.join("shared");
    let channel_file = shared_dir.join("channels").join(format!("{name}.jsonl"));
    if let Some(reply_to) = &parsed.reply_to
        && !channel_has_post(&channel_file, reply_to)
    {
        let detail = crate::rt::assets::t(
            "server.channel_reply_to_not_found",
            &[("post_id", reply_to.as_str())],
        );
        return Err(bad(detail));
    }
    let runtime = BoardRuntime::new(
        a.root.clone(),
        std::env::vars().collect(),
        app_now_local(&a),
    )
    .with_events(a.events.clone());
    let principal = Principal::human(from_name);
    let mut options = PostOptions::new("http", true);
    options.reply_to = parsed.reply_to.clone();
    let result = post_to_board(&runtime, &name, &parsed.text, &principal, &options);
    if let Some(error) = result.error.as_deref() {
        if error == "not_found" {
            return Err(fail(
                StatusCode::NOT_FOUND,
                format!("Channel '{name}' not found"),
            ));
        }
        if error.starts_with("denied:") {
            return Err(fail(
                StatusCode::FORBIDDEN,
                format!("Access denied to channel '{name}'"),
            ));
        }
        if error == "invalid_name" {
            return Err(bad(format!("Invalid name: {}", py_repr(&name))));
        }
        return Err(fail(StatusCode::INTERNAL_SERVER_ERROR, error));
    }
    Ok(Json(json!({
        "status": "ok",
        "channel": name,
        "post": result.to_value(),
    })))
}

fn settings_access_of(meta: Option<&channels::ChannelMeta>) -> &'static str {
    if meta.is_some_and(|m| m.closed) {
        "closed"
    } else if meta.is_some_and(|m| !m.members.is_empty()) {
        "members"
    } else {
        "open"
    }
}

fn settings_record_lines(
    old_meta: Option<&channels::ChannelMeta>,
    new_meta: &channels::ChannelMeta,
) -> Vec<String> {
    let mut lines = Vec::new();
    let old_members: &[String] = old_meta.map(|m| m.members.as_slice()).unwrap_or(&[]);
    let new_members = new_meta.members.as_slice();
    if new_members != old_members {
        let added: Vec<&str> = new_members
            .iter()
            .filter(|member| !old_members.contains(member))
            .map(String::as_str)
            .collect();
        let removed: Vec<&str> = old_members
            .iter()
            .filter(|member| !new_members.contains(member))
            .map(String::as_str)
            .collect();
        if !added.is_empty() {
            let names = added.join(", ");
            lines.push(crate::rt::assets::t(
                "server.channel_settings_members_added",
                &[("names", names.as_str())],
            ));
        }
        if !removed.is_empty() {
            let names = removed.join(", ");
            lines.push(crate::rt::assets::t(
                "server.channel_settings_members_removed",
                &[("names", names.as_str())],
            ));
        }
    }
    let old_access = settings_access_of(old_meta);
    let new_access = settings_access_of(Some(new_meta));
    if new_access != old_access {
        lines.push(crate::rt::assets::t(
            &format!("server.channel_settings_access_{new_access}"),
            &[],
        ));
    }
    let old_description = old_meta.map(|m| m.description.as_str()).unwrap_or("");
    if new_meta.description != old_description {
        lines.push(crate::rt::assets::t(
            "server.channel_settings_description_changed",
            &[],
        ));
    }
    lines
}

fn record_settings_post(runtime: &BoardRuntime, name: &str, username: &str, lines: &[String]) {
    let text = lines.join("\n");
    let principal = Principal::operator(username);
    let options = PostOptions::new("settings", false);
    let _ = post_to_board(runtime, name, &text, &principal, &options);
}

async fn put_channel_settings(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Out {
    if crate::web::has_encoded_slash(&[name.as_str()]) {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({"detail": "Method Not Allowed"})),
        ));
    }
    let parsed = parse_settings_body(&body, &headers)?;
    let role = user.as_ref().map(|u| u.role.clone());
    let username = crate::api::request_username(user.as_deref()).to_string();
    let now = app_now_local(&a);
    let app = a.clone();
    tokio::task::spawn_blocking(move || -> Out {
        if let Err(msg) = channels::validate_name(&name, "name") {
            return Err(bad(msg));
        }
        if !matches!(role.as_deref(), Some("owner" | "admin")) {
            return Err(fail(
                StatusCode::FORBIDDEN,
                crate::rt::assets::t("server.channel_settings_forbidden", &[]),
            ));
        }
        let shared_dir = app.root.join("shared");
        let channel_file = shared_dir.join("channels").join(format!("{name}.jsonl"));
        if !channel_file.exists() {
            return Err(fail(
                StatusCode::NOT_FOUND,
                format!("Channel '{name}' not found"),
            ));
        }
        let old_meta = channels::load_channel_meta(&shared_dir, &name);
        let description = match &parsed.description {
            Some(value) => {
                if value.chars().count() > 500 {
                    return Err(bad(crate::rt::assets::t(
                        "server.channel_settings_description_too_long",
                        &[],
                    )));
                }
                value.clone()
            }
            None => old_meta
                .as_ref()
                .map(|meta| meta.description.clone())
                .unwrap_or_default(),
        };
        let animas_dir = shared_dir
            .parent()
            .map(|parent| parent.join("animas"))
            .unwrap_or_else(|| app.root.join("animas"));
        if let Some(members) = &parsed.members {
            for member in members {
                if channels::validate_name(member, "name").is_err()
                    || !animas_dir.join(member).is_dir()
                {
                    let detail = crate::rt::assets::t(
                        "server.channel_settings_member_not_found",
                        &[("name", member.as_str())],
                    );
                    return Err(bad(detail));
                }
            }
        }
        let mut new_members = old_meta
            .as_ref()
            .map(|meta| meta.members.clone())
            .unwrap_or_default();
        if let Some(members) = &parsed.members {
            new_members = members.clone();
        }
        let mut new_closed = old_meta.as_ref().is_some_and(|meta| meta.closed);
        if let Some(access) = &parsed.access {
            match access.as_str() {
                "open" => {
                    new_members.clear();
                    new_closed = false;
                }
                "members" => {
                    new_closed = false;
                }
                "closed" => {
                    new_closed = true;
                }
                _ => {}
            }
        }
        if parsed.access.as_deref() == Some("members") && new_members.is_empty() {
            return Err(bad(crate::rt::assets::t(
                "server.channel_settings_members_required",
                &[],
            )));
        }
        let mut new_company = old_meta
            .as_ref()
            .map(|meta| meta.company.clone())
            .unwrap_or_default();
        if new_company.is_empty()
            && !new_closed
            && new_members.is_empty()
            && old_meta
                .as_ref()
                .is_some_and(|meta| !meta.members.is_empty())
        {
            let (resolved, company) =
                channels::company_of_members(&animas_dir, &old_meta.as_ref().unwrap().members);
            if !resolved {
                return Err(bad(crate::rt::assets::t(
                    "server.channel_settings_company_unresolved",
                    &[],
                )));
            }
            new_company = company;
        }
        let new_meta = channels::ChannelMeta {
            members: new_members,
            created_by: old_meta
                .as_ref()
                .map(|meta| meta.created_by.clone())
                .unwrap_or_else(|| username.clone()),
            created_at: old_meta
                .as_ref()
                .map(|meta| meta.created_at.clone())
                .unwrap_or_else(|| crate::rt::state::format_iso(&now)),
            description,
            closed: new_closed,
            slack_sync_disabled: old_meta
                .as_ref()
                .is_some_and(|meta| meta.slack_sync_disabled),
            slack_deleted_at: old_meta
                .as_ref()
                .map(|meta| meta.slack_deleted_at.clone())
                .unwrap_or_default(),
            company: new_company,
        };
        let lines = settings_record_lines(old_meta.as_ref(), &new_meta);
        if !lines.is_empty() {
            let runtime = BoardRuntime::new(app.root.clone(), std::env::vars().collect(), now)
                .with_events(app.events.clone());
            if new_meta.closed {
                record_settings_post(&runtime, &name, &username, &lines);
            }
            if channels::save_channel_meta(&shared_dir, &name, &new_meta).is_err() {
                return Err(fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal Server Error",
                ));
            }
            if !new_meta.closed {
                record_settings_post(&runtime, &name, &username, &lines);
            }
        }
        let principal = Principal::human(&username);
        let flags = slack_sync_flags(&app, std::slice::from_ref(&name));
        let slack = flags
            .get(&name)
            .cloned()
            .unwrap_or_else(|| json!({"inbound": false, "outbound": false}));
        Ok(Json(channel_entry(
            &shared_dir,
            &name,
            &channel_file,
            &principal,
            slack,
            now.date_naive(),
        )))
    })
    .await
    .unwrap_or_else(|_| {
        Err(fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
        ))
    })
}

pub(crate) fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(Value::Number(v)) => v.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(v)) => !v.is_empty(),
        Some(Value::Array(v)) => !v.is_empty(),
        Some(Value::Object(v)) => !v.is_empty(),
    }
}

pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

/// Python `str(value or "")`.
fn py_str_or_empty(value: Option<&Value>) -> String {
    value
        .filter(|v| py_truthy(Some(v)))
        .map(py_str)
        .unwrap_or_default()
}

pub(crate) fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

fn jst() -> chrono::FixedOffset {
    chrono::FixedOffset::east_opt(9 * 3600).expect("valid JST offset")
}

fn strip_ascii(bytes: &[u8]) -> &[u8] {
    fn ws(b: u8) -> bool {
        matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
    }
    let mut start = 0;
    while start < bytes.len() && ws(bytes[start]) {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && ws(bytes[end - 1]) {
        end -= 1;
    }
    &bytes[start..end]
}

fn ts_date(ts: Option<&Value>) -> Option<chrono::NaiveDate> {
    let value = py_str_or_empty(ts);
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let normalized = value.replace('Z', "+00:00");
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&normalized) {
        return Some(parsed.with_timezone(&jst()).date_naive());
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, format) {
            return jst()
                .from_local_datetime(&naive)
                .single()
                .map(|dt| dt.date_naive());
        }
    }
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

fn activity_14d(records: &[Value], today: chrono::NaiveDate) -> Vec<i64> {
    let start = today - chrono::Duration::days(13);
    let mut counts = vec![0i64; 14];
    for record in records {
        let Some(day) = ts_date(record.get("ts")) else {
            continue;
        };
        if day < start || day > today {
            continue;
        }
        let index = (day - start).num_days();
        if let Ok(index) = usize::try_from(index)
            && index < counts.len()
        {
            counts[index] += 1;
        }
    }
    counts
}

struct ChannelMetaInfo {
    count: usize,
    last_ts: String,
    last_from: String,
    activity_14d: Vec<i64>,
}

fn channel_meta_info(path: &FsPath, today: chrono::NaiveDate) -> ChannelMetaInfo {
    let mut info = ChannelMetaInfo {
        count: 0,
        last_ts: String::new(),
        last_from: String::new(),
        activity_14d: vec![0; 14],
    };
    let Ok(raw_file) = fs::read(path) else {
        return info;
    };
    let raw = strip_ascii(&raw_file);
    if raw.is_empty() {
        return info;
    }
    info.count = raw.iter().filter(|b| **b == b'\n').count() + 1;

    let mut records: Vec<Value> = Vec::new();
    for line in raw.split(|b| *b == b'\n') {
        let Ok(value) = serde_json::from_slice::<Value>(strip_ascii(line)) else {
            continue;
        };
        if value.is_object() {
            records.push(value);
        }
    }
    if records.is_empty() {
        return info;
    }

    let last_line = raw.rsplit(|b| *b == b'\n').next().unwrap_or(raw);
    let last_record = match serde_json::from_slice::<Value>(strip_ascii(last_line)) {
        Ok(value) => Some(value),
        Err(_) => records.last().cloned(),
    };
    if let Some(Value::Object(obj)) = last_record {
        info.last_ts = py_str_or_empty(obj.get("ts"));
        info.last_from = py_str_or_empty(obj.get("from"));
    }
    info.activity_14d = activity_14d(&records, today);
    info
}

fn channel_entry(
    shared_dir: &FsPath,
    name: &str,
    channel_file: &FsPath,
    principal: &Principal,
    slack: Value,
    today: chrono::NaiveDate,
) -> Value {
    let info = channel_meta_info(channel_file, today);
    let meta = channels::load_channel_meta(shared_dir, name);
    let members = meta.as_ref().map(|m| m.members.clone()).unwrap_or_default();
    let access = if meta.as_ref().is_some_and(|m| m.closed) {
        "closed"
    } else if !members.is_empty() {
        "members"
    } else {
        "open"
    };
    let writable = channels::board_access(shared_dir, name, principal, BoardAction::Write).allowed;
    let company = meta.as_ref().map(|m| m.company.as_str()).unwrap_or("");
    let description = meta.as_ref().map(|m| m.description.as_str()).unwrap_or("");
    let reader = format!("human:{}", principal.name);
    let unread = channels::unread_summary(shared_dir, name, &reader, Some(&principal.name)).0;
    json!({
        "name": name,
        "message_count": info.count,
        "last_post_ts": info.last_ts,
        "last_from": info.last_from,
        "access": access,
        "writable": writable,
        "company": company,
        "members": members,
        "description": description,
        "slack": slack,
        "activity_14d": info.activity_14d,
        "unread": unread,
    })
}

fn slack_sync_flags(a: &App, names: &[String]) -> BTreeMap<String, Value> {
    let mut flags: BTreeMap<String, Value> = names
        .iter()
        .map(|name| (name.clone(), json!({"inbound": false, "outbound": false})))
        .collect();
    let Ok(config) = crate::rt::config::load_config(a.root.join("config.json")) else {
        return flags;
    };
    let slack = &config.external_messaging.slack;
    let inbound_names: BTreeSet<&str> = slack.board_mapping.values().map(String::as_str).collect();
    for name in names {
        let inbound = inbound_names.contains(name.as_str());
        let outbound = channels::board_slack_outbound_enabled(&config, name);
        flags.insert(
            name.clone(),
            json!({"inbound": inbound, "outbound": outbound}),
        );
    }
    flags
}

async fn channels_list(
    State(a): State<Shared>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
) -> Out {
    let shared_dir = a.root.join("shared");
    let channels_dir = shared_dir.join("channels");
    if !channels_dir.exists() {
        return Ok(Json(json!([])));
    }
    let mut names: Vec<String> = fs::read_dir(&channels_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter_map(|name| name.strip_suffix(".jsonl").map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    names.sort();

    let principal = Principal::human(crate::api::request_username(user.as_deref()));
    let allowed: Vec<String> = names
        .into_iter()
        .filter(|name| {
            channels::board_access(&shared_dir, name, &principal, BoardAction::Read).allowed
        })
        .collect();
    let flags = slack_sync_flags(&a, &allowed);
    // v1 `_get_channel_meta`: `today = datetime.now(_JST).date()`.
    let today = (a.now)().with_timezone(&jst()).date_naive();
    let values: Vec<Value> = allowed
        .iter()
        .map(|name| {
            let channel_file = channels_dir.join(format!("{name}.jsonl"));
            let slack = flags
                .get(name)
                .cloned()
                .unwrap_or_else(|| json!({"inbound": false, "outbound": false}));
            channel_entry(&shared_dir, name, &channel_file, &principal, slack, today)
        })
        .collect();
    Ok(Json(Value::Array(values)))
}

#[derive(Deserialize, Default)]
struct ChannelQuery {
    limit: Option<usize>,
    offset: Option<usize>,
    since: Option<String>,
    q: Option<String>,
    kind: Option<String>,
    around: Option<String>,
}

fn kind_from_source(source: Option<&Value>) -> &'static str {
    let value = py_str_or_empty(source).to_lowercase();
    match value.as_str() {
        "anima" => "anima",
        "human" => "human",
        "hub" => "external_agent",
        "slack" | "discord" => "external_user",
        _ => "operator",
    }
}

fn with_kind(mut record: Value) -> Value {
    if !py_truthy(record.get("kind")) {
        let kind = kind_from_source(record.get("source"));
        if let Some(obj) = record.as_object_mut() {
            obj.insert("kind".into(), json!(kind));
            obj.insert("kind_inferred".into(), json!(true));
        }
    }
    record
}

async fn channel_messages(
    State(a): State<Shared>,
    Path(name): Path<String>,
    Query(q): Query<ChannelQuery>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
) -> Out {
    if let Err(msg) = channels::validate_name(&name, "name") {
        return Err(bad(msg));
    }
    let shared_dir = a.root.join("shared");
    let channel_file = shared_dir.join("channels").join(format!("{name}.jsonl"));
    if !channel_file.exists() {
        return Err(fail(
            StatusCode::NOT_FOUND,
            format!("Channel '{name}' not found"),
        ));
    }
    let principal = Principal::human(crate::api::request_username(user.as_deref()));
    if !channels::board_access(&shared_dir, &name, &principal, BoardAction::Read).allowed {
        return Err(fail(
            StatusCode::FORBIDDEN,
            format!("Access denied to channel '{name}'"),
        ));
    }

    let lines: Vec<String> = fs::read_to_string(&channel_file)
        .map(|text| {
            text.trim()
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut records: Vec<Value> = Vec::new();
    for line in lines {
        if let Ok(value) = serde_json::from_str::<Value>(&line)
            && value.is_object()
        {
            records.push(with_kind(value));
        }
    }
    let total = records.len();
    let limit = q.limit.unwrap_or(50);
    let offset = q.offset.unwrap_or(0);

    if let Some(since) = non_empty(q.since.as_deref()) {
        let mut new_msgs: Vec<Value> = Vec::new();
        for msg in records.iter().rev() {
            let ts = msg.get("ts").map(py_str).unwrap_or_default();
            if ts.as_str() <= since {
                break;
            }
            new_msgs.push(msg.clone());
        }
        new_msgs.reverse();
        channels::attach_deliveries(&shared_dir, &name, &mut new_msgs);
        return Ok(Json(json!({
            "channel": name,
            "messages": new_msgs,
            "total": total,
            "offset": 0,
            "limit": limit,
            "has_more": false,
            "incremental": true,
        })));
    }

    if let Some(around) = non_empty(q.around.as_deref()) {
        let center = records
            .iter()
            .position(|msg| msg.get("id").and_then(Value::as_str) == Some(around));
        let Some(center) = center else {
            return Err(fail(
                StatusCode::NOT_FOUND,
                format!("Message '{around}' not found in channel '{name}'"),
            ));
        };
        let page_size = limit.max(1);
        let mut start = center.saturating_sub(page_size / 2);
        if start.saturating_add(page_size) > total {
            start = total.saturating_sub(page_size);
        }
        let end = start.saturating_add(page_size).min(total);
        let mut messages = records[start..end].to_vec();
        channels::attach_deliveries(&shared_dir, &name, &mut messages);
        return Ok(Json(json!({
            "channel": name,
            "messages": messages,
            "total": total,
            "offset": start,
            "limit": limit,
            "has_more": start > 0,
            "has_newer": end < total,
        })));
    }

    let mut filtered = records;
    if let Some(q_value) = non_empty(q.q.as_deref()) {
        let needle = q_value.to_lowercase();
        filtered.retain(|msg| {
            let text = msg.get("text").map(py_str).unwrap_or_default();
            let from = msg.get("from").map(py_str).unwrap_or_default();
            text.to_lowercase().contains(&needle) || from.to_lowercase().contains(&needle)
        });
    }
    if let Some(kind) = non_empty(q.kind.as_deref()) {
        let allowed: &[&str] = match kind {
            "anima" => &["anima"],
            "human" => &["human"],
            "external" => &["external_user", "external_bot", "external_agent"],
            "operator" => &["operator"],
            _ => return Err(bad(format!("Invalid kind: {}", py_repr(kind)))),
        };
        filtered.retain(|msg| {
            msg.get("kind")
                .and_then(Value::as_str)
                .is_some_and(|value| allowed.contains(&value))
        });
    }

    let total = filtered.len();
    let start = total.saturating_sub(offset).saturating_sub(limit);
    let end = total.saturating_sub(offset);
    let mut messages = if end > start {
        filtered[start..end].to_vec()
    } else {
        Vec::new()
    };
    channels::attach_deliveries(&shared_dir, &name, &mut messages);
    Ok(Json(json!({
        "channel": name,
        "messages": messages,
        "total": total,
        "offset": offset,
        "limit": limit,
        "has_more": start > 0,
    })))
}

async fn dm_list(State(a): State<Shared>) -> Out {
    let root = a.root.clone();
    let now = app_now_local(&a);
    let pairs = tokio::task::spawn_blocking(move || -> Vec<Value> {
        let shared_dir = root.join("shared");
        let animas_dir = shared_dir
            .parent()
            .map(|parent| parent.join("animas"))
            .unwrap_or_else(|| root.join("animas"));
        let valid_names: BTreeSet<String> =
            crate::rt::config::load_config(root.join("config.json"))
                .map(|config| config.animas.keys().cloned().collect())
                .unwrap_or_default();

        let mut pair_map: BTreeMap<String, (i64, String)> = BTreeMap::new();
        if animas_dir.exists() {
            let mut anima_dirs: Vec<PathBuf> = fs::read_dir(&animas_dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.path())
                        .filter(|path| path.is_dir())
                        .collect()
                })
                .unwrap_or_default();
            anima_dirs.sort();
            let types = vec!["message_sent".to_string(), "message_received".to_string()];
            for anima_dir in anima_dirs {
                let anima_name = anima_dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .to_string();
                let logger =
                    crate::rt::activity::ActivityLogger::with_clock(&anima_dir, move || now);
                let entries = logger.recent(30, 500, Some(&types), None);
                for entry in entries {
                    let sender = if entry.from_person.is_empty() {
                        anima_name.clone()
                    } else {
                        entry.from_person.clone()
                    };
                    let receiver = entry.to_person.clone();
                    if receiver.is_empty() || receiver == sender {
                        continue;
                    }
                    let pair_key = if sender <= receiver {
                        format!("{sender}-{receiver}")
                    } else {
                        format!("{receiver}-{sender}")
                    };
                    let info = pair_map
                        .entry(pair_key)
                        .or_insert_with(|| (0, String::new()));
                    info.0 += 1;
                    if entry.ts > info.1 {
                        info.1 = entry.ts;
                    }
                }
            }
        }

        let mut pairs: Vec<Value> = Vec::new();
        for (pair_key, (count, last_ts)) in pair_map {
            if count == 0 {
                continue;
            }
            let Some((first, second)) = pair_key.split_once('-') else {
                continue;
            };
            if first == second {
                continue;
            }
            if !valid_names.is_empty()
                && !(valid_names.contains(first) && valid_names.contains(second))
            {
                continue;
            }
            pairs.push(json!({
                "pair": pair_key,
                "participants": [first, second],
                "message_count": count,
                "last_message_ts": last_ts,
            }));
        }
        pairs.sort_by(|left, right| {
            let l = left["last_message_ts"].as_str().unwrap_or("");
            let r = right["last_message_ts"].as_str().unwrap_or("");
            r.cmp(l)
        });
        pairs
    })
    .await
    .unwrap_or_default();
    Ok(Json(Value::Array(pairs)))
}

async fn dm_pair(
    State(a): State<Shared>,
    Path(pair): Path<String>,
    raw: axum::extract::RawQuery,
) -> Out {
    if crate::web::has_encoded_slash(&[pair.as_str()]) {
        return Err(crate::web::route_not_found());
    }
    let params = crate::web::raw_query_params(raw.0.as_deref());
    let limit = crate::rt::internal_api::validation::query_int(
        params.get("limit").map(String::as_str),
        "limit",
        50,
        i64::MIN,
        i64::MAX,
    )
    .map_err(|errors| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(crate::rt::internal_api::validation::validation_body(errors)),
        )
    })?;
    if let Err(msg) = channels::validate_name(&pair, "name") {
        return Err(bad(msg));
    }
    let Some((first, second)) = pair.split_once('-') else {
        return Err(bad(format!("Invalid pair format: {}", py_repr(&pair))));
    };
    let participants = vec![first.to_string(), second.to_string()];
    let shared_dir = a.root.join("shared");
    let animas_dir = shared_dir
        .parent()
        .map(|parent| parent.join("animas"))
        .unwrap_or_else(|| a.root.join("animas"));
    let now = app_now_local(&a);
    tokio::task::spawn_blocking(move || -> Out {
        let types = vec!["message_sent".to_string()];
        let mut messages: Vec<Value> = Vec::new();
        for (idx, name) in participants.iter().enumerate() {
            let other = if idx == 0 {
                participants[1].clone()
            } else {
                participants[0].clone()
            };
            let anima_dir = animas_dir.join(name);
            if !anima_dir.exists() {
                continue;
            }
            let logger = crate::rt::activity::ActivityLogger::with_clock(&anima_dir, move || now);
            let entries = logger.recent(
                30,
                limit.saturating_mul(2),
                Some(&types),
                Some(other.as_str()),
            );
            for e in entries {
                let mut row = Map::new();
                row.insert("ts".into(), json!(e.ts));
                row.insert(
                    "from".into(),
                    json!(if e.from_person.is_empty() {
                        name.clone()
                    } else {
                        e.from_person.clone()
                    }),
                );
                row.insert("text".into(), json!(e.content));
                row.insert("source".into(), json!("activity_log"));
                if let Some(value) = e.meta.get("message_id")
                    && py_truthy(Some(value))
                {
                    row.insert("message_id".into(), json!(py_str(value)));
                }
                if let Some(value) = e.meta.get("reply_to")
                    && py_truthy(Some(value))
                {
                    row.insert("reply_to".into(), json!(py_str(value)));
                }
                messages.push(Value::Object(row));
            }
        }
        if messages.is_empty() {
            return Err(fail(
                StatusCode::NOT_FOUND,
                format!("DM history '{pair}' not found"),
            ));
        }
        messages.sort_by(|left, right| {
            let l = left.get("ts").and_then(Value::as_str).unwrap_or("");
            let r = right.get("ts").and_then(Value::as_str).unwrap_or("");
            l.cmp(r)
        });
        let total = messages.len();
        let paginated = if total as i128 > limit as i128 {
            if limit > 0 {
                let start = total - limit as usize;
                messages[start..].to_vec()
            } else if limit == 0 {
                messages.clone()
            } else {
                let start = (0i128 - limit as i128) as usize;
                if start >= total {
                    Vec::new()
                } else {
                    messages[start..].to_vec()
                }
            }
        } else {
            messages.clone()
        };
        Ok(Json(json!({
            "pair": pair,
            "participants": participants,
            "messages": paginated,
            "total": total,
            "limit": limit,
        })))
    })
    .await
    .unwrap_or_else(|_| {
        Err(fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
        ))
    })
}
