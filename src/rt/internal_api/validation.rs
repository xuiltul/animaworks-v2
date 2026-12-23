//! Pydantic/FastAPI-compatible request validation for the internal API.
use axum::Json;
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};
use std::fmt::Write as _;

/// HTTP-shaped error (status code plus exact JSON body).
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub body: Value,
}

impl ApiError {
    pub fn detail(status: u16, detail: impl Into<String>) -> Self {
        let mut map = Map::new();
        map.insert("detail".into(), Value::String(detail.into()));
        Self {
            status,
            body: Value::Object(map),
        }
    }

    pub fn typed(status: u16, error_type: &str, field: &str, value: Value) -> Self {
        let mut map = Map::new();
        map.insert("error_type".into(), Value::String(error_type.into()));
        map.insert(field.into(), value);
        Self {
            status,
            body: Value::Object(map),
        }
    }

    pub fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self.body)).into_response()
    }
}

fn error_item(
    kind: &str,
    loc: Vec<Value>,
    msg: &str,
    input: Value,
    ctx: Option<Map<String, Value>>,
) -> Value {
    let mut item = Map::new();
    item.insert("type".into(), Value::String(kind.into()));
    item.insert("loc".into(), Value::Array(loc));
    item.insert("msg".into(), Value::String(msg.into()));
    item.insert("input".into(), input);
    if let Some(ctx) = ctx {
        item.insert("ctx".into(), Value::Object(ctx));
    }
    Value::Object(item)
}

fn push_err(
    errors: &mut Vec<Value>,
    kind: &str,
    loc: Vec<Value>,
    msg: &str,
    input: Value,
    ctx: Option<Map<String, Value>>,
) {
    errors.push(error_item(kind, loc, msg, input, ctx));
}

fn body_loc(parts: &[Value]) -> Vec<Value> {
    let mut loc = vec![Value::String("body".into())];
    loc.extend(parts.iter().cloned());
    loc
}

fn query_loc(field: &str) -> Vec<Value> {
    vec![Value::String("query".into()), Value::String(field.into())]
}

fn push_missing(errors: &mut Vec<Value>, field: &str, input: Value) {
    push_err(
        errors,
        "missing",
        body_loc(&[Value::String(field.into())]),
        "Field required",
        input,
        None,
    );
}

fn required_string(
    map: &Map<String, Value>,
    field: &str,
    errors: &mut Vec<Value>,
) -> Option<String> {
    match map.get(field) {
        None => {
            push_missing(errors, field, Value::Object(map.clone()));
            None
        }
        Some(Value::String(value)) => Some(value.clone()),
        Some(other) => {
            push_err(
                errors,
                "string_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid string",
                other.clone(),
                None,
            );
            None
        }
    }
}

fn optional_string(
    map: &Map<String, Value>,
    field: &str,
    default: &str,
    errors: &mut Vec<Value>,
) -> String {
    match map.get(field) {
        None => default.to_string(),
        Some(Value::String(value)) => value.clone(),
        Some(other) => {
            push_err(
                errors,
                "string_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid string",
                other.clone(),
                None,
            );
            default.to_string()
        }
    }
}

fn nullable_string(
    map: &Map<String, Value>,
    field: &str,
    errors: &mut Vec<Value>,
) -> Option<String> {
    match map.get(field) {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(other) => {
            push_err(
                errors,
                "string_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid string",
                other.clone(),
                None,
            );
            None
        }
    }
}

fn required_dict(
    map: &Map<String, Value>,
    field: &str,
    errors: &mut Vec<Value>,
) -> Option<Map<String, Value>> {
    match map.get(field) {
        None => {
            push_missing(errors, field, Value::Object(map.clone()));
            None
        }
        Some(Value::Object(value)) => Some(value.clone()),
        Some(other) => {
            push_err(
                errors,
                "dict_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid dictionary",
                other.clone(),
                None,
            );
            None
        }
    }
}

fn optional_dict(
    map: &Map<String, Value>,
    field: &str,
    errors: &mut Vec<Value>,
) -> Map<String, Value> {
    match map.get(field) {
        None => Map::new(),
        Some(Value::Object(value)) => value.clone(),
        Some(other) => {
            push_err(
                errors,
                "dict_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid dictionary",
                other.clone(),
                None,
            );
            Map::new()
        }
    }
}

fn nullable_dict(map: &Map<String, Value>, field: &str, errors: &mut Vec<Value>) -> Option<Value> {
    match map.get(field) {
        None | Some(Value::Null) => None,
        Some(Value::Object(_)) => map.get(field).cloned(),
        Some(other) => {
            push_err(
                errors,
                "dict_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid dictionary",
                other.clone(),
                None,
            );
            None
        }
    }
}

fn optional_attempt_identity(map: &Map<String, Value>, field: &str, errors: &mut Vec<Value>) {
    match map.get(field) {
        None | Some(Value::Null) => {}
        Some(Value::Object(values)) => {
            for (key, value) in values {
                if !value.is_string() {
                    push_err(
                        errors,
                        "string_type",
                        body_loc(&[Value::String(field.into()), Value::String(key.clone())]),
                        "Input should be a valid string",
                        value.clone(),
                        None,
                    );
                }
            }
        }
        Some(other) => {
            push_err(
                errors,
                "dict_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid dictionary",
                other.clone(),
                None,
            );
        }
    }
}

fn required_string_list(map: &Map<String, Value>, field: &str, errors: &mut Vec<Value>) {
    match map.get(field) {
        None => {
            push_missing(errors, field, Value::Object(map.clone()));
        }
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                if !item.is_string() {
                    push_err(
                        errors,
                        "string_type",
                        body_loc(&[
                            Value::String(field.into()),
                            Value::Number((index as u64).into()),
                        ]),
                        "Input should be a valid string",
                        item.clone(),
                        None,
                    );
                }
            }
        }
        Some(other) => {
            push_err(
                errors,
                "list_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid list",
                other.clone(),
                None,
            );
        }
    }
}

fn optional_string_list(map: &Map<String, Value>, field: &str, errors: &mut Vec<Value>) {
    if map.contains_key(field) {
        required_string_list(map, field, errors);
    }
}

fn required_dict_list(map: &Map<String, Value>, field: &str, errors: &mut Vec<Value>) {
    match map.get(field) {
        None => {
            push_missing(errors, field, Value::Object(map.clone()));
        }
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                if !item.is_object() {
                    push_err(
                        errors,
                        "dict_type",
                        body_loc(&[
                            Value::String(field.into()),
                            Value::Number((index as u64).into()),
                        ]),
                        "Input should be a valid dictionary",
                        item.clone(),
                        None,
                    );
                }
            }
        }
        Some(other) => {
            push_err(
                errors,
                "list_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid list",
                other.clone(),
                None,
            );
        }
    }
}

fn literal_string(
    map: &Map<String, Value>,
    field: &str,
    allowed: &[&str],
    default: Option<&str>,
    errors: &mut Vec<Value>,
) -> Option<String> {
    match map.get(field) {
        None => match default {
            Some(value) => Some(value.to_string()),
            None => {
                push_missing(errors, field, Value::Object(map.clone()));
                None
            }
        },
        Some(Value::String(value)) if allowed.contains(&value.as_str()) => Some(value.clone()),
        Some(other) => {
            let msg = if allowed.len() == 2 {
                format!("Input should be '{}' or '{}'", allowed[0], allowed[1])
            } else {
                let mut quoted: Vec<String> = allowed.iter().map(|a| format!("'{a}'")).collect();
                let last = quoted.pop().unwrap();
                format!("Input should be {} or {}", quoted.join(", "), last)
            };
            let expected = if allowed.len() == 2 {
                format!("'{}' or '{}'", allowed[0], allowed[1])
            } else {
                let mut quoted: Vec<String> = allowed.iter().map(|a| format!("'{a}'")).collect();
                let last = quoted.pop().unwrap();
                format!("{} or {}", quoted.join(", "), last)
            };
            let mut ctx = Map::new();
            ctx.insert("expected".into(), Value::String(expected));
            push_err(
                errors,
                "literal_error",
                body_loc(&[Value::String(field.into())]),
                &msg,
                other.clone(),
                Some(ctx),
            );
            None
        }
    }
}

/// pydantic v2 boolean parsing (strings, numbers, booleans).
pub fn parse_bool_value(value: &Value) -> Result<bool, (&'static str, &'static str)> {
    match value {
        Value::Bool(v) => Ok(*v),
        // pydantic lax bool: integers 0/1 (others `bool_parsing`), floats exactly 0.0/1.0
        // (others `bool_type`), strings matched case-insensitively without trimming.
        Value::Number(num) if num.is_f64() => match num.as_f64() {
            Some(0.0) => Ok(false),
            Some(1.0) => Ok(true),
            _ => Err(("bool_type", "Input should be a valid boolean")),
        },
        Value::Number(num) => match num.as_i64() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err((
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            )),
        },
        Value::String(text) => match text.to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" | "t" | "y" => Ok(true),
            "false" | "0" | "no" | "off" | "f" | "n" => Ok(false),
            _ => Err((
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            )),
        },
        _ => Err(("bool_type", "Input should be a valid boolean")),
    }
}

fn optional_bool(map: &Map<String, Value>, field: &str, errors: &mut Vec<Value>) -> bool {
    match map.get(field) {
        None => false,
        Some(value) => match parse_bool_value(value) {
            Ok(v) => v,
            Err((kind, msg)) => {
                push_err(
                    errors,
                    kind,
                    body_loc(&[Value::String(field.into())]),
                    msg,
                    value.clone(),
                    None,
                );
                false
            }
        },
    }
}

fn nullable_int(map: &Map<String, Value>, field: &str, errors: &mut Vec<Value>) -> Option<i64> {
    let value = match map.get(field) {
        None | Some(Value::Null) => return None,
        Some(value) => value,
    };
    match value {
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                return Some(i);
            }
            if let Some(f) = num.as_f64()
                && f.fract() == 0.0
            {
                return Some(f as i64);
            }
            let mut ctx = Map::new();
            ctx.insert("expected".into(), Value::String("an integer".into()));
            push_err(
                errors,
                "int_from_float",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid integer, got a number with a fractional part",
                value.clone(),
                Some(ctx),
            );
            None
        }
        Value::String(text) => match text.trim().parse::<i64>() {
            Ok(i) => Some(i),
            Err(_) => {
                push_err(
                    errors,
                    "int_parsing",
                    body_loc(&[Value::String(field.into())]),
                    "Input should be a valid integer, unable to parse string as an integer",
                    value.clone(),
                    None,
                );
                None
            }
        },
        other => {
            push_err(
                errors,
                "int_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid integer",
                other.clone(),
                None,
            );
            None
        }
    }
}

fn json_error_message(error: &serde_json::Error) -> &'static str {
    let text = error.to_string();
    if text.contains("key must be a string") || text.contains("object key") {
        "Expecting property name enclosed in double quotes"
    } else if text.contains("EOF while parsing a string") {
        "Unterminated string starting at"
    } else if text.contains("expected `:`") {
        "Expecting ':' delimiter"
    } else if text.contains("expected `,`") {
        "Expecting ',' delimiter"
    } else if text.contains("trailing characters") {
        "Extra data"
    } else if text.contains("EOF while parsing an object") {
        "Expecting property name enclosed in double quotes"
    } else {
        "Expecting value"
    }
}

fn json_error_offset(raw: &str, error: &serde_json::Error) -> usize {
    let mut char_offset = 0usize;
    for (index, text_line) in raw.split('\n').enumerate() {
        if index + 1 == error.line() {
            return char_offset
                + text_line
                    .chars()
                    .take(error.column().saturating_sub(1))
                    .count();
        }
        char_offset += text_line.chars().count() + 1;
    }
    raw.chars().count()
}

pub async fn parse_model_request<F>(
    request: Request,
    validate: F,
) -> Result<Map<String, Value>, ApiError>
where
    F: FnOnce(&Map<String, Value>, &mut Vec<Value>),
{
    let bytes = to_bytes(request.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    if bytes.is_empty() {
        let errors = vec![error_item(
            "missing",
            vec![Value::String("body".into())],
            "Field required",
            Value::Null,
            None,
        )];
        return Err(ApiError {
            status: 422,
            body: validation_body(errors),
        });
    }
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(err) => {
            let raw = String::from_utf8_lossy(&bytes);
            let errors = vec![{
                let mut item = Map::new();
                item.insert("type".into(), Value::String("json_invalid".into()));
                item.insert(
                    "loc".into(),
                    Value::Array(vec![
                        Value::String("body".into()),
                        Value::Number((json_error_offset(&raw, &err) as u64).into()),
                    ]),
                );
                item.insert("msg".into(), Value::String("JSON decode error".into()));
                item.insert("input".into(), Value::Object(Map::new()));
                let mut ctx = Map::new();
                ctx.insert(
                    "error".into(),
                    Value::String(json_error_message(&err).to_string()),
                );
                item.insert("ctx".into(), Value::Object(ctx));
                Value::Object(item)
            }];
            return Err(ApiError {
                status: 422,
                body: validation_body(errors),
            });
        }
    };
    let map = match value {
        Value::Object(map) => map,
        other => {
            let errors = vec![error_item(
                "model_attributes_type",
                vec![Value::String("body".into())],
                "Input should be a valid dictionary or object to extract fields from",
                other,
                None,
            )];
            return Err(ApiError {
                status: 422,
                body: validation_body(errors),
            });
        }
    };
    let mut errors = Vec::new();
    validate(&map, &mut errors);
    if errors.is_empty() {
        Ok(map)
    } else {
        Err(ApiError {
            status: 422,
            body: validation_body(errors),
        })
    }
}

pub fn validation_body(errors: Vec<Value>) -> Value {
    let mut map = Map::new();
    map.insert("detail".into(), Value::Array(errors));
    Value::Object(map)
}

pub fn validate_auth_update_request(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    optional_string(map, "auth_mode", "api_key", errors);
    optional_string(map, "api_key", "", errors);
}

pub fn validate_message_sent(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "from_person", errors);
    required_string(map, "to_person", errors);
    optional_string(map, "content", "", errors);
    optional_string(map, "message_id", "", errors);
}

pub fn validate_submit_tasks(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "anima_name", errors);
    required_dict_list(map, "tasks", errors);
    literal_string(map, "source", &["human", "anima"], Some("anima"), errors);
    optional_dict(map, "meta", errors);
    optional_attempt_identity(map, "attempt_identity", errors);
}

pub fn validate_delegate_task(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "delegator", errors);
    required_string(map, "target", errors);
    required_string(map, "instruction", errors);
    required_string(map, "summary", errors);
    required_string(map, "sub_task_id", errors);
    required_string(map, "tracking_task_id", errors);
    optional_string(map, "workspace", "", errors);
    optional_string_list(map, "acceptance_criteria", errors);
    optional_string(map, "model", "", errors);
    optional_string(map, "subject", "", errors);
    optional_string(map, "version", "", errors);
    nullable_dict(map, "execution_input", errors);
    optional_attempt_identity(map, "attempt_identity", errors);
}

pub fn validate_update_task(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "anima_name", errors);
    required_string(map, "task_id", errors);
    match map.get("status") {
        None | Some(Value::Null) => {}
        Some(Value::String(value))
            if ["pending", "in_progress", "done", "cancelled"].contains(&value.as_str()) => {}
        Some(value) => literal_status_error(errors, value),
    }
    optional_dict(map, "meta", errors);
    nullable_string(map, "summary", errors);
    optional_attempt_identity(map, "attempt_identity", errors);
    optional_bool(map, "resume", errors);
    nullable_dict(map, "waiting_for", errors);
    nullable_string(map, "scope_note", errors);
}

fn literal_status_error(errors: &mut Vec<Value>, value: &Value) {
    let expected = "'pending', 'in_progress', 'done' or 'cancelled'";
    let mut ctx = Map::new();
    ctx.insert("expected".into(), Value::String(expected.into()));
    push_err(
        errors,
        "literal_error",
        body_loc(&[Value::String("status".into())]),
        format!("Input should be {expected}").as_str(),
        value.clone(),
        Some(ctx),
    );
}

pub fn validate_task_board_action(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "actor", errors);
    literal_string(
        map,
        "action",
        &["claim", "release", "done", "cancel", "note"],
        None,
        errors,
    );
    required_string(map, "task_id", errors);
    nullable_int(map, "ttl_seconds", errors);
    nullable_string(map, "text", errors);
}

pub fn validate_send_message(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_dict(map, "message", errors);
}

pub fn validate_control(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    literal_string(
        map,
        "action",
        &[
            "enable",
            "disable",
            "set_model",
            "set_background_model",
            "request_restart",
        ],
        None,
        errors,
    );
    optional_string(map, "model", "", errors);
    optional_string(map, "credential", "", errors);
    optional_string(map, "background_model", "", errors);
    optional_string(map, "background_credential", "", errors);
}

/// v1 `WorkspaceGrantRequest`: alias, path, target_anima required; caller_anima = "";
/// make_default = True; human_origin = False.
pub fn validate_workspace_grant(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "alias", errors);
    required_string(map, "path", errors);
    required_string(map, "target_anima", errors);
    optional_string(map, "caller_anima", "", errors);
    optional_bool(map, "make_default", errors);
    optional_bool(map, "human_origin", errors);
}

/// v1 `UpdateConfigValueRequest {key: str, value: Any}` (config_routes.py 37-39): both required.
pub fn validate_config_value(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "key", errors);
    if !map.contains_key("value") {
        push_missing(errors, "value", Value::Object(map.clone()));
    }
}

/// v1 `SaveConfigWizardRequest`: credentials dict[str, dict[str, Any]],
/// anima_names list[str], status_updates dict[str, dict[str, str]].
pub fn validate_config_wizard(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    match map.get("credentials") {
        None => push_missing(errors, "credentials", Value::Object(map.clone())),
        Some(Value::Object(values)) => {
            for (name, payload) in values {
                if !payload.is_object() {
                    push_err(
                        errors,
                        "dict_type",
                        body_loc(&[
                            Value::String("credentials".into()),
                            Value::String(name.clone()),
                        ]),
                        "Input should be a valid dictionary",
                        payload.clone(),
                        None,
                    );
                }
            }
        }
        Some(other) => push_err(
            errors,
            "dict_type",
            body_loc(&[Value::String("credentials".into())]),
            "Input should be a valid dictionary",
            other.clone(),
            None,
        ),
    }
    required_string_list(map, "anima_names", errors);
    match map.get("status_updates") {
        None => push_missing(errors, "status_updates", Value::Object(map.clone())),
        Some(Value::Object(values)) => {
            for (name, payload) in values {
                match payload {
                    Value::Object(fields) => {
                        for (field, value) in fields {
                            if !value.is_string() {
                                push_err(
                                    errors,
                                    "string_type",
                                    body_loc(&[
                                        Value::String("status_updates".into()),
                                        Value::String(name.clone()),
                                        Value::String(field.clone()),
                                    ]),
                                    "Input should be a valid string",
                                    value.clone(),
                                    None,
                                );
                            }
                        }
                    }
                    other => push_err(
                        errors,
                        "dict_type",
                        body_loc(&[
                            Value::String("status_updates".into()),
                            Value::String(name.clone()),
                        ]),
                        "Input should be a valid dictionary",
                        other.clone(),
                        None,
                    ),
                }
            }
        }
        Some(other) => push_err(
            errors,
            "dict_type",
            body_loc(&[Value::String("status_updates".into())]),
            "Input should be a valid dictionary",
            other.clone(),
            None,
        ),
    }
}

pub fn validate_prompt_settings(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    literal_string(
        map,
        "setting",
        &["identity", "soul", "agents", "injection"],
        None,
        errors,
    );
    required_string(map, "content", errors);
    literal_string(
        map,
        "mode",
        &["overwrite", "append"],
        Some("overwrite"),
        errors,
    );
}

pub fn parse_task_ids_query(map: &Map<String, Value>) -> Result<Option<Vec<String>>, ApiError> {
    match map.get("task_ids") {
        None => Ok(None),
        Some(Value::Array(items)) => {
            let values: Vec<String> = items
                .iter()
                .map(|item| item.as_str().unwrap_or("").to_string())
                .collect();
            if values.len() > 50 {
                let mut ctx = Map::new();
                ctx.insert("field_type".into(), Value::String("List".into()));
                ctx.insert("max_length".into(), Value::Number(50.into()));
                ctx.insert(
                    "actual_length".into(),
                    Value::Number((values.len() as u64).into()),
                );
                let errors = vec![error_item(
                    "too_long",
                    query_loc("task_ids"),
                    &format!(
                        "List should have at most 50 items after validation, not {}",
                        values.len()
                    ),
                    Value::Array(values.into_iter().map(Value::String).collect()),
                    Some(ctx),
                )];
                return Err(ApiError {
                    status: 422,
                    body: validation_body(errors),
                });
            }
            Ok(Some(values))
        }
        Some(_) => Ok(None),
    }
}

pub fn query_bool(value: Option<&str>, field: &str) -> Result<bool, ApiError> {
    query_bool_result(value, field).map_err(|errors| ApiError {
        status: 422,
        body: validation_body(errors),
    })
}

/// pydantic bool parsing for a query parameter, returning the raw error item
/// so callers can aggregate multiple query-field errors.
pub fn query_bool_result(value: Option<&str>, field: &str) -> Result<bool, Vec<Value>> {
    let Some(raw) = value else {
        return Ok(false);
    };
    match parse_bool_value(&Value::String(raw.to_string())) {
        Ok(v) => Ok(v),
        Err((kind, msg)) => Err(vec![error_item(
            kind,
            query_loc(field),
            msg,
            Value::String(raw.to_string()),
            None,
        )]),
    }
}

/// Parse a pydantic v2 query integer string (ASCII digits with optional sign,
/// single underscores between digits, and an all-zero fractional suffix).
fn parse_query_int_value(raw: &str) -> Option<i64> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let mut chars = text.chars().peekable();
    let mut negative = false;
    if let Some(&ch) = chars.peek() {
        if ch == '+' {
            chars.next();
        } else if ch == '-' {
            negative = true;
            chars.next();
        }
    }
    let mut digits = String::new();
    let mut prev_digit = false;
    while let Some(&ch) = chars.peek() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            prev_digit = true;
            chars.next();
        } else if ch == '_' {
            if !prev_digit {
                return None;
            }
            chars.next();
            if !chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                return None;
            }
            prev_digit = false;
        } else {
            break;
        }
    }
    if digits.is_empty() {
        return None;
    }
    if chars.peek() == Some(&'.') {
        chars.next();
        let mut frac_digits = 0usize;
        while let Some(&ch) = chars.peek() {
            if ch == '0' {
                frac_digits += 1;
                chars.next();
            } else if ch.is_ascii_digit() {
                return None;
            } else {
                break;
            }
        }
        if frac_digits == 0 {
            return None;
        }
    }
    if chars.next().is_some() {
        return None;
    }
    let mut magnitude: i128 = 0;
    for ch in digits.chars() {
        magnitude = magnitude
            .saturating_mul(10)
            .saturating_add((ch as u8 - b'0') as i128);
        if magnitude > 1_000_000_000_000_000_000_000 {
            magnitude = 1_000_000_000_000_000_000_000;
        }
    }
    let signed = if negative { -magnitude } else { magnitude };
    let clamped = signed.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    Some(clamped)
}

/// Parse/constrain a pydantic query integer, returning raw error items.
pub fn query_int(
    value: Option<&str>,
    field: &str,
    default: i64,
    ge: i64,
    le: i64,
) -> Result<i64, Vec<Value>> {
    let Some(raw) = value else {
        return Ok(default);
    };
    let Some(parsed) = parse_query_int_value(raw) else {
        return Err(vec![error_item(
            "int_parsing",
            query_loc(field),
            "Input should be a valid integer, unable to parse string as an integer",
            Value::String(raw.to_string()),
            None,
        )]);
    };
    if parsed < ge {
        let mut ctx = Map::new();
        ctx.insert("ge".into(), Value::from(ge));
        return Err(vec![error_item(
            "greater_than_equal",
            query_loc(field),
            &format!("Input should be greater than or equal to {ge}"),
            Value::String(raw.to_string()),
            Some(ctx),
        )]);
    }
    if parsed > le {
        let mut ctx = Map::new();
        ctx.insert("le".into(), Value::from(le));
        return Err(vec![error_item(
            "less_than_equal",
            query_loc(field),
            &format!("Input should be less than or equal to {le}"),
            Value::String(raw.to_string()),
            Some(ctx),
        )]);
    }
    Ok(parsed)
}

pub fn query_missing(field: &str) -> ApiError {
    let errors = vec![error_item(
        "missing",
        query_loc(field),
        "Field required",
        Value::Null,
        None,
    )];
    ApiError {
        status: 422,
        body: validation_body(errors),
    }
}

/// Parse a v1 `core.schemas.Message` dict with pydantic-style defaults/errors.
pub fn parse_message(raw: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut input = raw.clone();
    if !input.contains_key("from_person")
        && let Some(v) = input.remove("from")
    {
        input.insert("from_person".into(), v);
    }
    if !input.contains_key("to_person")
        && let Some(v) = input.remove("to")
    {
        input.insert("to_person".into(), v);
    }
    if !input.contains_key("timestamp")
        && let Some(v) = input.remove("ts")
    {
        input.insert("timestamp".into(), v);
    }

    let mut errors: Vec<PydanticMessageError> = Vec::new();
    let mut out = Map::new();

    let id = match input.get("id") {
        None => crate::rt::state::now_local()
            .format("%Y%m%d_%H%M%S_%f")
            .to_string(),
        Some(Value::String(v)) => v.clone(),
        Some(other) => {
            errors.push(PydanticMessageError::field(
                "id",
                "string_type",
                "Input should be a valid string",
                other.clone(),
            ));
            String::new()
        }
    };
    out.insert("id".into(), Value::String(id));

    for (field, default) in [("thread_id", ""), ("reply_to", "")] {
        let v = match input.get(field) {
            None => default.to_string(),
            Some(Value::String(v)) => v.clone(),
            Some(other) => {
                errors.push(PydanticMessageError::field(
                    field,
                    "string_type",
                    "Input should be a valid string",
                    other.clone(),
                ));
                default.to_string()
            }
        };
        out.insert(field.into(), Value::String(v));
    }
    for field in ["from_person", "to_person"] {
        match input.get(field) {
            None => errors.push(PydanticMessageError::missing(
                field,
                Value::Object(input.clone()),
            )),
            Some(Value::String(v)) => {
                out.insert(field.into(), Value::String(v.clone()));
            }
            Some(other) => errors.push(PydanticMessageError::field(
                field,
                "string_type",
                "Input should be a valid string",
                other.clone(),
            )),
        }
    }
    let kind = match input.get("type") {
        None => "message".to_string(),
        Some(Value::String(v)) => v.clone(),
        Some(other) => {
            errors.push(PydanticMessageError::field(
                "type",
                "string_type",
                "Input should be a valid string",
                other.clone(),
            ));
            "message".to_string()
        }
    };
    out.insert("type".into(), Value::String(kind));
    match input.get("content") {
        None => errors.push(PydanticMessageError::missing(
            "content",
            Value::Object(input.clone()),
        )),
        Some(Value::String(v)) => {
            out.insert("content".into(), Value::String(v.clone()));
        }
        Some(other) => errors.push(PydanticMessageError::field(
            "content",
            "string_type",
            "Input should be a valid string",
            other.clone(),
        )),
    }
    let mut attachments = Vec::new();
    match input.get("attachments") {
        None => {}
        Some(Value::Array(items)) => {
            for (i, item) in items.iter().enumerate() {
                if let Value::String(s) = item {
                    attachments.push(Value::String(s.clone()));
                } else {
                    errors.push(PydanticMessageError::field(
                        &format!("attachments.{i}"),
                        "string_type",
                        "Input should be a valid string",
                        item.clone(),
                    ));
                }
            }
        }
        Some(other) => errors.push(PydanticMessageError::field(
            "attachments",
            "list_type",
            "Input should be a valid list",
            other.clone(),
        )),
    }
    out.insert("attachments".into(), Value::Array(attachments));
    let intent = match input.get("intent") {
        None => "".to_string(),
        Some(Value::String(v)) => v.clone(),
        Some(other) => {
            errors.push(PydanticMessageError::field(
                "intent",
                "string_type",
                "Input should be a valid string",
                other.clone(),
            ));
            String::new()
        }
    };
    out.insert("intent".into(), Value::String(intent));
    let timestamp = match input.get("timestamp") {
        None => crate::rt::state::now_iso(),
        Some(Value::String(v)) => match normalize_message_timestamp(v) {
            Some(norm) => norm,
            None => {
                errors.push(PydanticMessageError::field(
                    "timestamp",
                    "datetime_parsing",
                    "Input should be a valid datetime, invalid date format",
                    Value::String(v.clone()),
                ));
                String::new()
            }
        },
        Some(other) => {
            errors.push(PydanticMessageError::field(
                "timestamp",
                "datetime_type",
                "Input should be a valid datetime",
                other.clone(),
            ));
            String::new()
        }
    };
    out.insert("timestamp".into(), Value::String(timestamp));
    for (field, default) in [
        ("source", "anima"),
        ("source_message_id", ""),
        ("external_user_id", ""),
        ("external_channel_id", ""),
        ("external_thread_ts", ""),
    ] {
        let v = match input.get(field) {
            None => default.to_string(),
            Some(Value::String(v)) => v.clone(),
            Some(other) => {
                errors.push(PydanticMessageError::field(
                    field,
                    "string_type",
                    "Input should be a valid string",
                    other.clone(),
                ));
                default.to_string()
            }
        };
        out.insert(field.into(), Value::String(v));
    }
    let mut origin_chain = Vec::new();
    match input.get("origin_chain") {
        None => {}
        Some(Value::Array(items)) => {
            for (i, item) in items.iter().enumerate() {
                if let Value::String(s) = item {
                    origin_chain.push(Value::String(s.clone()));
                } else {
                    errors.push(PydanticMessageError::field(
                        &format!("origin_chain.{i}"),
                        "string_type",
                        "Input should be a valid string",
                        item.clone(),
                    ));
                }
            }
        }
        Some(other) => errors.push(PydanticMessageError::field(
            "origin_chain",
            "list_type",
            "Input should be a valid list",
            other.clone(),
        )),
    }
    out.insert("origin_chain".into(), Value::Array(origin_chain));
    let meta = match input.get("meta") {
        None => Map::new(),
        Some(Value::Object(v)) => v.clone(),
        Some(other) => {
            errors.push(PydanticMessageError::field(
                "meta",
                "dict_type",
                "Input should be a valid dictionary",
                other.clone(),
            ));
            Map::new()
        }
    };
    out.insert("meta".into(), Value::Object(meta));

    if errors.is_empty() {
        Ok(out)
    } else {
        Err(format_pydantic_message_errors(
            &errors,
            &Value::Object(raw.clone()),
        ))
    }
}

struct PydanticMessageError {
    loc: String,
    kind: &'static str,
    msg: &'static str,
    input: Value,
    is_missing: bool,
}

impl PydanticMessageError {
    fn field(loc: &str, kind: &'static str, msg: &'static str, input: Value) -> Self {
        Self {
            loc: loc.to_string(),
            kind,
            msg,
            input,
            is_missing: false,
        }
    }
    fn missing(loc: &str, input: Value) -> Self {
        Self {
            loc: loc.to_string(),
            kind: "missing",
            msg: "Field required",
            input,
            is_missing: true,
        }
    }
}

fn format_pydantic_message_errors(errors: &[PydanticMessageError], raw_input: &Value) -> String {
    let mut out = String::new();
    let plural = if errors.len() == 1 { "error" } else { "errors" };
    let _ = write!(out, "{} validation {} for Message", errors.len(), plural);
    for err in errors {
        let (input, input_type) = if err.is_missing {
            (py_repr(raw_input), py_type_name(raw_input))
        } else {
            (py_repr(&err.input), py_type_name(&err.input))
        };
        let _ = write!(
            out,
            "\n{}\n  {} [type={}, input_value={}, input_type={}]\n    For further information visit https://errors.pydantic.dev/2.14/v/{}",
            err.loc, err.msg, err.kind, input, input_type, err.kind
        );
    }
    out
}

pub(crate) fn py_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

pub(crate) fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("'{}': {}", k, py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn normalize_message_timestamp(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    crate::rt::state::parse_iso_aware(trimmed)?;
    // Pydantic serializes UTC as `Z` and otherwise preserves the offset/naive form.
    if let Some(body) = trimmed.strip_suffix("+00:00") {
        return Some(format!("{body}Z"));
    }
    if let Some(body) = trimmed.strip_suffix("-00:00") {
        return Some(format!("{body}Z"));
    }
    Some(trimmed.to_string())
}

fn nullable_dict_string_list(map: &Map<String, Value>, field: &str, errors: &mut Vec<Value>) {
    match map.get(field) {
        None | Some(Value::Null) => {}
        Some(Value::Object(values)) => {
            for (key, value) in values {
                match value {
                    Value::Array(items) => {
                        for (index, item) in items.iter().enumerate() {
                            if !item.is_string() {
                                push_err(
                                    errors,
                                    "string_type",
                                    body_loc(&[
                                        Value::String(field.into()),
                                        Value::String(key.clone()),
                                        Value::Number((index as u64).into()),
                                    ]),
                                    "Input should be a valid string",
                                    item.clone(),
                                    None,
                                );
                            }
                        }
                    }
                    other => {
                        push_err(
                            errors,
                            "list_type",
                            body_loc(&[Value::String(field.into()), Value::String(key.clone())]),
                            "Input should be a valid list",
                            other.clone(),
                            None,
                        );
                    }
                }
            }
        }
        Some(other) => {
            push_err(
                errors,
                "dict_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid dictionary",
                other.clone(),
                None,
            );
        }
    }
}

fn nullable_dict_list(map: &Map<String, Value>, field: &str, errors: &mut Vec<Value>) {
    match map.get(field) {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                if !item.is_object() {
                    push_err(
                        errors,
                        "dict_type",
                        body_loc(&[
                            Value::String(field.into()),
                            Value::Number((index as u64).into()),
                        ]),
                        "Input should be a valid dictionary",
                        item.clone(),
                        None,
                    );
                }
            }
        }
        Some(other) => {
            push_err(
                errors,
                "list_type",
                body_loc(&[Value::String(field.into())]),
                "Input should be a valid list",
                other.clone(),
                None,
            );
        }
    }
}

pub fn validate_post_channel(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "from_anima", errors);
    required_string(map, "channel", errors);
    required_string(map, "text", errors);
    optional_string(map, "source", "anima", errors);
    nullable_string(map, "from_name", errors);
    nullable_string(map, "request_id", errors);
    optional_bool(map, "suppress_mentions", errors);
    nullable_dict_list(map, "triggers", errors);
}

pub fn validate_notification_mapping(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "ts", errors);
    required_string(map, "channel", errors);
    required_string(map, "anima_name", errors);
    optional_string(map, "notification_text", "", errors);
    optional_string(map, "callback_id", "", errors);
    optional_string(map, "notification_key", "", errors);
}

pub fn validate_call_human_confirm(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "anima_name", errors);
    required_string(map, "session_id", errors);
    optional_string(map, "sha", "", errors);
}

pub fn validate_interaction_create(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "anima_name", errors);
    optional_string(map, "category", "approval", errors);
    required_string_list(map, "options", errors);
    nullable_dict_string_list(map, "allowed_users", errors);
    optional_string(map, "callback_id", "", errors);
}

pub fn validate_interaction_message_ts(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "callback_id", errors);
    optional_string(map, "platform", "slack", errors);
    required_string(map, "ts", errors);
}

pub fn validate_notify_web(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "anima", errors);
    required_string(map, "subject", errors);
    required_string(map, "body", errors);
    optional_string(map, "priority", "normal", errors);
    optional_string(map, "timestamp", "", errors);
}

pub fn validate_anima_create(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    nullable_string(map, "character_sheet_content", errors);
    nullable_string(map, "character_sheet_path", errors);
    nullable_string(map, "name", errors);
    nullable_string(map, "supervisor", errors);
    nullable_string(map, "role", errors);
    optional_string(map, "calling_anima", "", errors);
    literal_string(
        map,
        "creation_type",
        &["character_sheet", "template", "blank"],
        Some("character_sheet"),
        errors,
    );
    nullable_string(map, "template", errors);
}

pub(crate) fn validate_company_assign(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string_list(map, "anima_names", errors);
    nullable_string(map, "company_name", errors);
    optional_bool(map, "unassign", errors);
}

pub(crate) fn validate_company_split(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "manifest_path", errors);
    optional_bool(map, "execute", errors);
}

pub(crate) fn validate_meeting_chat(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "text", errors);
    nullable_string(map, "anima", errors);
}

pub(crate) fn validate_meeting_board(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    required_string(map, "text", errors);
    nullable_string(map, "anima", errors);
}

pub(crate) fn validate_meeting_leave(map: &Map<String, Value>, errors: &mut Vec<Value>) {
    nullable_string(map, "anima", errors);
}

#[cfg(test)]
mod bool_tests {
    use super::parse_bool_value;
    use serde_json::Value;

    #[test]
    fn parse_bool_value_matches_pydantic_lax_bool() {
        // Expected values recorded from pydantic in v1's venv (`BaseModel` field `b: bool`).
        for (raw, want) in [
            (r#"" true ""#, Err("bool_parsing")),
            (r#""true ""#, Err("bool_parsing")),
            (r#""\ttrue""#, Err("bool_parsing")),
            (r#""TRUE""#, Ok(true)),
            (r#""Yes""#, Ok(true)),
            (r#""t""#, Ok(true)),
            (r#""OFF""#, Ok(false)),
            (r#""1.0""#, Err("bool_parsing")),
            (r#""""#, Err("bool_parsing")),
            ("1.0", Ok(true)),
            ("0.0", Ok(false)),
            ("1e0", Ok(true)),
            ("-0", Ok(false)),
            ("1.5", Err("bool_type")),
            ("0.5", Err("bool_type")),
            ("2", Err("bool_parsing")),
            ("true", Ok(true)),
            ("null", Err("bool_type")),
        ] {
            let value: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(
                parse_bool_value(&value).map_err(|(kind, _)| kind),
                want,
                "{raw}"
            );
        }
    }
}
