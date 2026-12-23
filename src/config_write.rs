//! C1a part 1 and 2: `PUT /api/system/config/value` (the route behind `animaworks config set`)
//! and `PUT /api/system/config/wizard`.
//! v1 `server/routes/config_routes.py` 142-245 and `core/config/ops.py` 26-45, 98-203.
//!
//! The runtime picks the change up without a message: the scheduler re-reads `config.json`
//! on each tick (v1 sends `reschedule_heartbeat` / `reload_config` to the anima processes).
use super::*;
use crate::rt::config::{AnimaModelConfig, Config, CredentialConfig};
use crate::rt::internal_api::validation;
use crate::rt::runtime::lanes::PROCESS_ROLE_ROOT;
use crate::rt::settings_store::SettingsError;
use axum::extract::Request;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use serde_json::Map;
use std::fmt::Write as _;

/// v1 `core/config/ops.py` `_MODEL_FIELDS`.
const MODEL_FIELDS: &[&str] = &[
    "model",
    "fallback_model",
    "max_tokens",
    "credential",
    "context_threshold",
    "context_absolute_ceiling",
    "task_compaction_tokens",
    "task_compaction_max",
    "max_session_age_hours",
    "conversation_history_threshold",
    "execution_mode",
    "thinking",
    "heartbeat_interval_minutes",
    "supervisor",
    "speciality",
];

/// How v1 maps an exception from `set_config_value`: KeyError/TypeError/ValueError → 400,
/// anything else → 409. The text is Python's `str(exc)`.
#[derive(Debug)]
enum SetError {
    Bad(String),
    Conflict(String),
}

fn detail(code: StatusCode, text: impl Into<String>) -> Response {
    (code, Json(json!({"detail": text.into()}))).into_response()
}

fn unhandled() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "Internal Server Error",
    )
        .into_response()
}

/// v1 `legacy_model_status_target`.
fn legacy_model_status_target(key: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.len() >= 3 && parts[0] == "animas" && MODEL_FIELDS.contains(&parts[2]) {
        return Some((parts[1].to_string(), parts[2].to_string()));
    }
    None
}

/// v1 `core/anima/factory.py` `validate_anima_name`. `re.match(r"^[a-z][a-z0-9_-]*$")` also
/// matches a name with one trailing newline (`$` matches before it).
pub(crate) fn validate_anima_name(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("Name cannot be empty");
    }
    let body = name.strip_suffix('\n').unwrap_or(name);
    let mut chars = body.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !valid {
        return Some(
            "Name must be lowercase alphanumeric (a-z, 0-9, -, _), starting with a letter",
        );
    }
    if name.starts_with('_') {
        return Some("Name cannot start with underscore");
    }
    None
}

/// Python `isinstance(value, int) and not isinstance(value, bool)` for a JSON value.
fn as_python_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) if n.is_i64() || n.is_u64() => n.as_i64().or(Some(i64::MAX)),
        _ => None,
    }
}

/// Python's `str(KeyError(msg))` is the repr of the message.
fn key_error(msg: &str) -> SetError {
    SetError::Bad(crate::web_channels::py_repr(msg))
}

fn settings_error(err: SettingsError) -> SetError {
    match err {
        SettingsError::Value(text) | SettingsError::Json(text) => SetError::Bad(text),
        other => SetError::Conflict(other.to_string()),
    }
}

/// `update_config` failures: a validation failure is pydantic's `ValidationError`
/// (a ValueError → 400); I/O and lock failures are 409.
fn config_error(err: anyhow::Error) -> SetError {
    if let Some(set) = err.downcast_ref::<SetErrorBox>() {
        return match &set.0 {
            SetError::Bad(text) => SetError::Bad(text.clone()),
            SetError::Conflict(text) => SetError::Conflict(text.clone()),
        };
    }
    let text = format!("{err:#}");
    if err
        .chain()
        .any(|e| e.downcast_ref::<std::io::Error>().is_some())
    {
        SetError::Conflict(text)
    } else {
        SetError::Bad(text)
    }
}

/// Carries a `SetError` out of the `update_config_at` closure.
#[derive(Debug)]
struct SetErrorBox(SetError);
impl std::fmt::Display for SetErrorBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            SetError::Bad(text) | SetError::Conflict(text) => f.write_str(text),
        }
    }
}
impl std::error::Error for SetErrorBox {}

/// One pydantic `ValidationError` item rendered the way `str(ValidationError)` does.
struct PydanticError {
    loc: String,
    kind: &'static str,
    msg: String,
    input: Value,
}

impl PydanticError {
    fn new(
        loc: impl Into<String>,
        kind: &'static str,
        msg: impl Into<String>,
        input: Value,
    ) -> Self {
        Self {
            loc: loc.into(),
            kind,
            msg: msg.into(),
            input,
        }
    }
}

fn pydantic_validation_error(model: &str, errors: &[PydanticError]) -> String {
    let count = errors.len();
    let suffix = if count == 1 { "" } else { "s" };
    let mut out = format!("{count} validation error{suffix} for {model}");
    for error in errors {
        out.push('\n');
        if !error.loc.is_empty() {
            out.push_str(&error.loc);
            out.push('\n');
        }
        write!(
            out,
            "  {} [type={}, input_value={}, input_type={}]\n    For further information visit https://errors.pydantic.dev/2.14/v/{}",
            error.msg,
            error.kind,
            validation::py_repr(&error.input),
            validation::py_type_name(&error.input),
            error.kind,
        )
        .expect("write to String");
    }
    out
}

fn parse_pydantic_int(value: &Value) -> Result<i64, (&'static str, &'static str)> {
    match value {
        Value::Bool(flag) => Ok(i64::from(*flag)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Ok(integer)
            } else if let Some(unsigned) = number.as_u64() {
                Ok(unsigned.min(i64::MAX as u64) as i64)
            } else if let Some(float) = number.as_f64() {
                if float.fract() == 0.0 {
                    Ok(float as i64)
                } else {
                    Err((
                        "int_from_float",
                        "Input should be a valid integer, got a number with a fractional part",
                    ))
                }
            } else {
                Err(("int_type", "Input should be a valid integer"))
            }
        }
        Value::String(text) => match text.trim().parse::<i64>() {
            Ok(integer) => Ok(integer),
            Err(_) => Err((
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
            )),
        },
        _ => Err(("int_type", "Input should be a valid integer")),
    }
}

/// v1 validates each schedule item with `ActivityScheduleEntry.model_validate`, so
/// failures carry pydantic's `str(ValidationError)` text.
fn validate_activity_schedule_entry(
    item: &Value,
) -> Result<crate::rt::config::ActivityScheduleEntry, String> {
    let Some(map) = item.as_object() else {
        return Err(pydantic_validation_error(
            "ActivityScheduleEntry",
            &[PydanticError::new(
                "",
                "model_type",
                "Input should be a valid dictionary or instance of ActivityScheduleEntry",
                item.clone(),
            )],
        ));
    };
    let mut errors = Vec::new();
    let mut start = None;
    let mut end = None;
    let mut level = None;
    match map.get("start") {
        None => errors.push(PydanticError::new(
            "start",
            "missing",
            "Field required",
            item.clone(),
        )),
        Some(Value::String(text)) => start = Some(text.clone()),
        Some(other) => errors.push(PydanticError::new(
            "start",
            "string_type",
            "Input should be a valid string",
            other.clone(),
        )),
    }
    match map.get("end") {
        None => errors.push(PydanticError::new(
            "end",
            "missing",
            "Field required",
            item.clone(),
        )),
        Some(Value::String(text)) => end = Some(text.clone()),
        Some(other) => errors.push(PydanticError::new(
            "end",
            "string_type",
            "Input should be a valid string",
            other.clone(),
        )),
    }
    match map.get("level") {
        None => errors.push(PydanticError::new(
            "level",
            "missing",
            "Field required",
            item.clone(),
        )),
        Some(other) => match parse_pydantic_int(other) {
            Ok(value) if value < 10 => errors.push(PydanticError::new(
                "level",
                "greater_than_equal",
                "Input should be greater than or equal to 10",
                other.clone(),
            )),
            Ok(value) if value > 400 => errors.push(PydanticError::new(
                "level",
                "less_than_equal",
                "Input should be less than or equal to 400",
                other.clone(),
            )),
            Ok(value) => level = Some(value),
            Err((kind, msg)) => errors.push(PydanticError::new("level", kind, msg, other.clone())),
        },
    }
    if !errors.is_empty() {
        return Err(pydantic_validation_error("ActivityScheduleEntry", &errors));
    }
    let start = start.expect("validated start");
    let end = end.expect("validated end");
    let level = level.expect("validated level");
    let time_re = regex::Regex::new(r"^([01]\d|2[0-3]):[0-5]\d$").expect("valid time regex");
    if !time_re.is_match(&start) {
        return Err(pydantic_validation_error(
            "ActivityScheduleEntry",
            &[PydanticError::new(
                "",
                "value_error",
                format!(
                    "Value error, Invalid start time: {} (expected HH:MM)",
                    validation::py_repr(&Value::String(start))
                ),
                item.clone(),
            )],
        ));
    }
    if !time_re.is_match(&end) {
        return Err(pydantic_validation_error(
            "ActivityScheduleEntry",
            &[PydanticError::new(
                "",
                "value_error",
                format!(
                    "Value error, Invalid end time: {} (expected HH:MM)",
                    validation::py_repr(&Value::String(end))
                ),
                item.clone(),
            )],
        ));
    }
    if start == end {
        return Err(pydantic_validation_error(
            "ActivityScheduleEntry",
            &[PydanticError::new(
                "",
                "value_error",
                format!("Value error, start and end must differ: {start}"),
                item.clone(),
            )],
        ));
    }
    Ok(crate::rt::config::ActivityScheduleEntry { start, end, level })
}

/// The golden covers the pydantic `AnimaWorksConfig` error for an invalid root scalar;
/// the rest of the full-model error text remains a known gap.
fn config_root_validation_error(data: &Value) -> Option<String> {
    if let Some(locale) = data.get("locale")
        && !locale.is_string()
    {
        return Some(pydantic_validation_error(
            "AnimaWorksConfig",
            &[PydanticError::new(
                "locale",
                "string_type",
                "Input should be a valid string",
                locale.clone(),
            )],
        ));
    }
    None
}

fn parse_credential_config(payload: &Value) -> Result<CredentialConfig, String> {
    let Some(map) = payload.as_object() else {
        return Err(pydantic_validation_error(
            "CredentialConfig",
            &[PydanticError::new(
                "",
                "model_type",
                "Input should be a valid dictionary or instance of CredentialConfig",
                payload.clone(),
            )],
        ));
    };
    let mut errors = Vec::new();
    for field in ["type", "api_key"] {
        if let Some(value) = map.get(field)
            && !value.is_string()
        {
            errors.push(PydanticError::new(
                field,
                "string_type",
                "Input should be a valid string",
                value.clone(),
            ));
        }
    }
    if let Some(value) = map.get("keys") {
        match value {
            Value::Object(keys) => {
                for (key, item) in keys {
                    if !item.is_string() {
                        errors.push(PydanticError::new(
                            format!("keys.{key}"),
                            "string_type",
                            "Input should be a valid string",
                            item.clone(),
                        ));
                    }
                }
            }
            other => errors.push(PydanticError::new(
                "keys",
                "dict_type",
                "Input should be a valid dictionary",
                other.clone(),
            )),
        }
    }
    if let Some(value) = map.get("base_url")
        && !value.is_null()
        && !value.is_string()
    {
        errors.push(PydanticError::new(
            "base_url",
            "string_type",
            "Input should be a valid string",
            value.clone(),
        ));
    }
    if !errors.is_empty() {
        return Err(pydantic_validation_error("CredentialConfig", &errors));
    }
    serde_json::from_value::<CredentialConfig>(payload.clone()).map_err(|err| err.to_string())
}

/// v1 `_set_nested`.
fn set_nested(data: &mut Value, keys: &[&str], value: Value) {
    let mut current = data;
    for key in &keys[..keys.len() - 1] {
        let map = current.as_object_mut().expect("object");
        if !map.get(*key).is_some_and(Value::is_object) {
            map.insert((*key).to_string(), Value::Object(Map::new()));
        }
        current = map.get_mut(*key).expect("inserted");
    }
    if let Some(map) = current.as_object_mut() {
        map.insert(keys[keys.len() - 1].to_string(), value);
    }
}

/// v1 `set_config_value` (ops.py 126-176).
fn set_config_value(root: &std::path::Path, key: &str, value: Value) -> Result<(), SetError> {
    let config_path = crate::rt::config::config_path(Some(root));
    if let Some((anima_name, status_field)) = legacy_model_status_target(key) {
        if status_field == "heartbeat_interval_minutes"
            && !as_python_int(&value).is_some_and(|v| (1..=1440).contains(&v))
        {
            return Err(SetError::Bad(
                "heartbeat_interval_minutes must be an integer from 1 to 1440".into(),
            ));
        }
        let org_field = status_field == "supervisor" || status_field == "speciality";
        if org_field && !value.is_null() && !value.is_string() {
            return Err(SetError::Bad(format!(
                "{status_field} must be a string or null"
            )));
        }
        let anima_dir = crate::rt::paths::animas_dir_in(root).join(&anima_name);
        if org_field {
            let config = crate::rt::config::load_config(config_path.as_path())
                .map_err(|err| SetError::Conflict(format!("{err:#}")))?;
            if !config.animas.contains_key(&anima_name) {
                return Err(key_error(&format!(
                    "Anima not found in config: {anima_name}"
                )));
            }
        }
        let field = status_field.clone();
        let field_value = value.clone();
        crate::rt::settings_store::update_status(&anima_dir, root, PROCESS_ROLE_ROOT, |status| {
            status.insert(field, field_value);
        })
        .map_err(settings_error)?;
        if org_field {
            crate::rt::config::update_config_at(&config_path, |config| {
                let Some(anima) = config.animas.get_mut(&anima_name) else {
                    return Err(SetErrorBox(key_error(&format!(
                        "Anima not found in config: {anima_name}"
                    )))
                    .into());
                };
                let text = value.as_str().map(str::to_string);
                if status_field == "supervisor" {
                    anima.supervisor = text;
                } else {
                    anima.speciality = text;
                }
                Ok(())
            })
            .map_err(config_error)?;
        }
        return Ok(());
    }

    let parts: Vec<&str> = key.split('.').collect();
    crate::rt::config::update_config_at(&config_path, |config| {
        let mut data = config.to_value();
        if parts.len() >= 3 && parts[0] == "animas" {
            let animas = data
                .as_object_mut()
                .expect("config object")
                .entry("animas")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(animas) = animas.as_object_mut()
                && !animas.contains_key(parts[1])
            {
                animas.insert(
                    parts[1].to_string(),
                    serde_json::to_value(AnimaModelConfig::default())?,
                );
            }
        }
        if parts.len() >= 3 && parts[0] == "credentials" {
            let credentials = data
                .as_object_mut()
                .expect("config object")
                .entry("credentials")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(credentials) = credentials.as_object_mut()
                && !credentials.contains_key(parts[1])
            {
                credentials.insert(
                    parts[1].to_string(),
                    serde_json::to_value(CredentialConfig::default())?,
                );
            }
        }
        set_nested(&mut data, &parts, value);
        if let Some(text) = config_root_validation_error(&data) {
            return Err(SetErrorBox(SetError::Bad(text)).into());
        }
        *config = Config::from_value(data)?;
        Ok(())
    })
    .map_err(config_error)?;
    Ok(())
}

/// v1 `update_config_value` (config_routes.py 142-212).
pub(crate) async fn put_config_value(State(a): State<Shared>, req: Request) -> Response {
    let map = match validation::parse_model_request(req, validation::validate_config_value).await {
        Ok(map) => map,
        Err(err) => {
            return (
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY),
                Json(err.body),
            )
                .into_response();
        }
    };
    let key = map
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let value = map.get("value").cloned().unwrap_or(Value::Null);
    if key.trim().is_empty() || key.split('.').any(str::is_empty) {
        return detail(
            StatusCode::BAD_REQUEST,
            "key must be a non-empty dot-notation path",
        );
    }
    let root = a.root.clone();
    let mut activity_applied = false;
    if key == "activity_level" {
        let Some(level) = as_python_int(&value).filter(|v| (10..=400).contains(v)) else {
            return detail(StatusCode::BAD_REQUEST, "activity_level must be int 10-400");
        };
        let data_dir = root.clone();
        let applied = tokio::task::spawn_blocking(move || {
            crate::rt::system::activity_schedule::apply_activity_schedule_in(
                &data_dir,
                Some(level),
                None,
                None,
            )
        })
        .await;
        if !matches!(applied, Ok(Ok(_))) {
            return unhandled();
        }
        activity_applied = true;
    } else if key == "activity_schedule" {
        let Some(items) = value.as_array().filter(|items| items.len() <= 24) else {
            return detail(
                StatusCode::BAD_REQUEST,
                "activity_schedule must be a list with at most 24 entries",
            );
        };
        let mut entries = Vec::new();
        for item in items {
            match validate_activity_schedule_entry(item) {
                Ok(entry) => entries.push(entry),
                Err(text) => return detail(StatusCode::BAD_REQUEST, text),
            }
        }
        let data_dir = root.clone();
        let applied = tokio::task::spawn_blocking(move || {
            crate::rt::system::activity_schedule::apply_activity_schedule_in(
                &data_dir,
                None,
                Some(entries),
                None,
            )
        })
        .await;
        if !matches!(applied, Ok(Ok(_))) {
            return unhandled();
        }
        activity_applied = true;
    }

    let target = legacy_model_status_target(&key);
    if let Some((anima_name, _)) = &target
        && let Some(error) = validate_anima_name(anima_name)
    {
        return detail(StatusCode::BAD_REQUEST, error);
    }
    if !activity_applied {
        let set_key = key.clone();
        let written =
            tokio::task::spawn_blocking(move || set_config_value(&root, &set_key, value)).await;
        match written {
            Ok(Ok(())) => {}
            Ok(Err(SetError::Bad(text))) => return detail(StatusCode::BAD_REQUEST, text),
            Ok(Err(SetError::Conflict(text))) => return detail(StatusCode::CONFLICT, text),
            Err(_) => return unhandled(),
        }
    }
    let status_target = match target {
        Some((name, field)) => json!([name, field]),
        None => Value::Null,
    };
    Json(json!({"ok": true, "key": key, "status_target": status_target})).into_response()
}

/// v1 `PUT /api/system/config/wizard` (`server/routes/config_routes.py` 214-245).
pub(crate) async fn put_config_wizard(State(a): State<Shared>, req: Request) -> Response {
    let map = match validation::parse_model_request(req, validation::validate_config_wizard).await {
        Ok(map) => map,
        Err(err) => {
            return (
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY),
                Json(err.body),
            )
                .into_response();
        }
    };
    let credentials_map = map
        .get("credentials")
        .and_then(Value::as_object)
        .expect("validated credentials");
    let mut credentials = Vec::with_capacity(credentials_map.len());
    for (name, payload) in credentials_map {
        match parse_credential_config(payload) {
            Ok(config) => credentials.push((name.clone(), config)),
            Err(text) => return detail(StatusCode::BAD_REQUEST, text),
        }
    }
    let anima_names: Vec<String> = map
        .get("anima_names")
        .and_then(Value::as_array)
        .expect("validated anima_names")
        .iter()
        .map(|name| name.as_str().expect("validated string").to_string())
        .collect();
    let status_map = map
        .get("status_updates")
        .and_then(Value::as_object)
        .expect("validated status_updates");
    let mut updated_animas = Vec::with_capacity(status_map.len());
    let mut status_updates = Vec::with_capacity(status_map.len());
    for (name, payload) in status_map {
        let fields = payload.as_object().expect("validated status payload");
        let mut values = Vec::with_capacity(fields.len());
        for (field, value) in fields {
            values.push((
                field.clone(),
                value.as_str().expect("validated string").to_string(),
            ));
        }
        updated_animas.push(name.clone());
        status_updates.push((name.clone(), values));
    }

    let root = a.root.clone();
    let written = tokio::task::spawn_blocking(move || -> Result<(), SetError> {
        let config_path = crate::rt::config::config_path(Some(&root));
        crate::rt::config::update_config_at(&config_path, |config| {
            for (name, credential) in credentials {
                config.credentials.insert(name, credential);
            }
            for name in anima_names {
                if !config.animas.contains_key(&name) {
                    config.animas.insert(name, AnimaModelConfig::default());
                }
            }
            Ok(())
        })
        .map_err(config_error)?;
        let animas_dir = crate::rt::paths::animas_dir_in(&root);
        for (name, values) in status_updates {
            crate::rt::settings_store::update_status(
                &animas_dir.join(&name),
                &root,
                PROCESS_ROLE_ROOT,
                |status| {
                    for (field, value) in values {
                        status.insert(field, Value::String(value));
                    }
                },
            )
            .map_err(settings_error)?;
        }
        Ok(())
    })
    .await;
    match written {
        Ok(Ok(())) => {}
        Ok(Err(SetError::Bad(text))) => return detail(StatusCode::BAD_REQUEST, text),
        Ok(Err(SetError::Conflict(text))) => return detail(StatusCode::CONFLICT, text),
        Err(_) => return unhandled(),
    }
    Json(json!({"ok": true, "updated_animas": updated_animas})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anima_name_rule_matches_python_re_match() {
        assert_eq!(validate_anima_name("alice"), None);
        assert_eq!(validate_anima_name("alice\n"), None);
        assert_eq!(validate_anima_name("a-b_1"), None);
        assert_eq!(validate_anima_name(""), Some("Name cannot be empty"));
        assert!(validate_anima_name("Alice").is_some());
        assert!(validate_anima_name("alice\n\n").is_some());
        assert!(validate_anima_name("_x").is_some());
        assert!(validate_anima_name("1x").is_some());
    }

    #[test]
    fn legacy_target_and_set_nested() {
        assert_eq!(
            legacy_model_status_target("animas.alice.model"),
            Some(("alice".into(), "model".into()))
        );
        assert_eq!(legacy_model_status_target("animas.alice.other"), None);
        assert_eq!(legacy_model_status_target("animas.alice"), None);
        let mut data = json!({"a": 1});
        set_nested(&mut data, &["a", "b", "c"], json!(2));
        assert_eq!(data, json!({"a": {"b": {"c": 2}}}));
    }

    #[test]
    fn python_int_excludes_bool_and_float() {
        assert_eq!(as_python_int(&json!(100)), Some(100));
        assert_eq!(as_python_int(&json!(true)), None);
        assert_eq!(as_python_int(&json!(100.0)), None);
        assert_eq!(as_python_int(&json!("100")), None);
    }
}
