//! Port of the five v1 character asset generation routes in
//! `server/routes/assets.py` (generate, generate-expression, regenerate-step,
//! remake-preview, remake-confirm). Generation itself runs in the Python
//! worker (`src/rt/assets_worker.rs` → `scripts/assets/image_pipeline_worker.py`).
use crate::rt::assets_worker::AssetsWorker;
use crate::rt::config::load_config;
use crate::rt::state::app_offset;
use crate::web_animas_extra::{parse_body_json, pydantic_err, unprocessable};
use crate::web_assets_extra::proxy_fetch_bytes;
use crate::{App, Shared};
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::Engine as _;
use serde_json::{Map, Value, json};
use std::path::{Path as FsPath, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const VALID_EMOTIONS: [&str; 7] = [
    "neutral",
    "smile",
    "laugh",
    "troubled",
    "surprised",
    "thinking",
    "embarrassed",
];
/// `sorted(VALID_EMOTIONS)` as v1's validation message joins it.
const VALID_EMOTIONS_SORTED: [&str; 7] = [
    "embarrassed",
    "laugh",
    "neutral",
    "smile",
    "surprised",
    "thinking",
    "troubled",
];
const ALLOWED_STEPS: [&str; 8] = [
    "fullbody",
    "bustup",
    "icon",
    "chibi",
    "pixel",
    "3d",
    "rigging",
    "animations",
];
const EXPRESSION_COPY_ORDER: [&str; 6] = [
    "smile",
    "laugh",
    "troubled",
    "surprised",
    "thinking",
    "embarrassed",
];

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/animas/{name}/assets/generate", post(generate_assets))
        .route(
            "/api/animas/{name}/assets/generate-expression",
            post(generate_expression),
        )
        .route(
            "/api/animas/{name}/assets/regenerate-step",
            post(regenerate_step),
        )
        .route(
            "/api/animas/{name}/assets/remake-confirm",
            post(remake_confirm),
        )
}

fn detail(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"detail": message.into()}))).into_response()
}

fn ok_json(value: Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

async fn read_json_body(req: Request) -> Result<Value, Response> {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 10 * 1024 * 1024)
        .await
        .map_err(|_| crate::web::internal_error().into_response())?;
    parse_body_json(&bytes, &headers).map_err(IntoResponse::into_response)
}

fn body_object(raw: Value) -> Result<Map<String, Value>, Response> {
    match raw {
        Value::Object(map) => Ok(map),
        other => Err(unprocessable(vec![pydantic_err(
            "model_attributes_type",
            json!(["body"]),
            "Input should be a valid dictionary or object to extract fields from",
            other,
        )])
        .into_response()),
    }
}

fn err_with_ctx(kind: &str, loc: Value, msg: &str, input: Value, ctx: Value) -> Value {
    let mut item = pydantic_err(kind, loc, msg, input);
    if let Value::Object(map) = &mut item {
        map.insert("ctx".into(), ctx);
    }
    item
}

fn value_error(field: &str, message: &str, input: Value) -> Value {
    err_with_ctx(
        "value_error",
        json!(["body", field]),
        &format!("Value error, {message}"),
        input,
        json!({"error": {}}),
    )
}

fn optional_string_field(
    map: &Map<String, Value>,
    field: &str,
    errors: &mut Vec<Value>,
) -> Option<String> {
    match map.get(field) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => {
            errors.push(pydantic_err(
                "string_type",
                json!(["body", field]),
                "Input should be a valid string",
                other.clone(),
            ));
            None
        }
    }
}

fn string_field(
    map: &Map<String, Value>,
    field: &str,
    default: &str,
    errors: &mut Vec<Value>,
) -> String {
    match map.get(field) {
        None => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => {
            errors.push(pydantic_err(
                "string_type",
                json!(["body", field]),
                "Input should be a valid string",
                other.clone(),
            ));
            default.to_string()
        }
    }
}

fn bool_field(
    map: &Map<String, Value>,
    field: &str,
    default: bool,
    errors: &mut Vec<Value>,
) -> bool {
    match map.get(field) {
        None => default,
        Some(value) => match crate::rt::internal_api::validation::parse_bool_value(value) {
            Ok(v) => v,
            Err((kind, msg)) => {
                errors.push(pydantic_err(
                    kind,
                    json!(["body", field]),
                    msg,
                    value.clone(),
                ));
                default
            }
        },
    }
}

fn int_from_value(value: &Value) -> Result<i64, (&'static str, &'static str)> {
    match value {
        Value::Number(num) => {
            if let Some(v) = num.as_i64() {
                Ok(v)
            } else if let Some(f) = num.as_f64() {
                if f.fract() == 0.0 && f.is_finite() && f >= i64::MIN as f64 && f <= i64::MAX as f64
                {
                    Ok(f as i64)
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
        Value::String(s) => s.trim().parse::<i64>().map_err(|_| {
            (
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
            )
        }),
        Value::Bool(v) => Ok(i64::from(*v)),
        _ => Err(("int_type", "Input should be a valid integer")),
    }
}

fn int_field(map: &Map<String, Value>, field: &str, default: i64, errors: &mut Vec<Value>) -> i64 {
    match map.get(field) {
        None => default,
        Some(value) => match int_from_value(value) {
            Ok(v) => v,
            Err((kind, msg)) => {
                errors.push(pydantic_err(
                    kind,
                    json!(["body", field]),
                    msg,
                    value.clone(),
                ));
                default
            }
        },
    }
}

fn optional_int_field(
    map: &Map<String, Value>,
    field: &str,
    errors: &mut Vec<Value>,
) -> Option<i64> {
    match map.get(field) {
        None | Some(Value::Null) => None,
        Some(value) => match int_from_value(value) {
            Ok(v) => Some(v),
            Err((kind, msg)) => {
                errors.push(pydantic_err(
                    kind,
                    json!(["body", field]),
                    msg,
                    value.clone(),
                ));
                None
            }
        },
    }
}

fn float_from_value(value: &Value) -> Result<f64, (&'static str, &'static str)> {
    match value {
        Value::Number(num) => num
            .as_f64()
            .ok_or(("float_type", "Input should be a valid number")),
        Value::String(s) => s.trim().parse::<f64>().map_err(|_| {
            (
                "float_parsing",
                "Input should be a valid number, unable to parse string as a number",
            )
        }),
        _ => Err(("float_type", "Input should be a valid number")),
    }
}

fn py_float_str(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

fn float_field(
    map: &Map<String, Value>,
    field: &str,
    default: f64,
    errors: &mut Vec<Value>,
) -> f64 {
    match map.get(field) {
        None => default,
        Some(value) => match float_from_value(value) {
            Ok(v) => v,
            Err((kind, msg)) => {
                errors.push(pydantic_err(
                    kind,
                    json!(["body", field]),
                    msg,
                    value.clone(),
                ));
                default
            }
        },
    }
}

fn literal_step(map: &Map<String, Value>, errors: &mut Vec<Value>) -> String {
    match map.get("step") {
        None => {
            errors.push(pydantic_err(
                "missing",
                json!(["body", "step"]),
                "Field required",
                Value::Object(map.clone()),
            ));
            String::new()
        }
        Some(Value::String(s)) if ALLOWED_STEPS.contains(&s.as_str()) => s.clone(),
        Some(other) => {
            let msg = "Input should be 'fullbody', 'bustup', 'icon', 'chibi', 'pixel', '3d', 'rigging' or 'animations'";
            let expected =
                "'fullbody', 'bustup', 'icon', 'chibi', 'pixel', '3d', 'rigging' or 'animations'";
            errors.push(err_with_ctx(
                "literal_error",
                json!(["body", "step"]),
                msg,
                other.clone(),
                json!({"expected": expected}),
            ));
            String::new()
        }
    }
}

fn is_valid_backup_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != "assets_backup_".len() + 8 + 1 + 6 {
        return false;
    }
    if !value.starts_with("assets_backup_") {
        return false;
    }
    bytes[14..22].iter().all(u8::is_ascii_digit)
        && bytes[22] == b'_'
        && bytes[23..29].iter().all(u8::is_ascii_digit)
}

fn validate_face_url(url: &str) -> Result<(), String> {
    let (scheme, rest) = match url.split_once(':') {
        Some(parts) => parts,
        None => ("", url),
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return Err("Only HTTPS URLs are allowed for face_reference_url".to_string());
    }
    let authority = if let Some(after) = rest.strip_prefix("//") {
        after.split(['/', '?', '#']).next().unwrap_or("")
    } else {
        ""
    };
    let after_user = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(rest) = after_user.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        after_user.split(':').next().unwrap_or("")
    };
    let host = host.to_ascii_lowercase();
    if host.is_empty() {
        return Err("Invalid URL: missing hostname".to_string());
    }
    if host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host.starts_with("10.")
        || host.starts_with("192.168.")
        || host.starts_with("172.")
    {
        return Err("Private network URLs are not allowed".to_string());
    }
    Ok(())
}

#[derive(Debug)]
struct AssetGenerateBody {
    prompt: Option<String>,
    negative_prompt: String,
    steps: Option<Vec<String>>,
    skip_existing: bool,
    image_style: Option<String>,
}

fn parse_generate_body(raw: Value) -> Result<AssetGenerateBody, Response> {
    let map = body_object(raw)?;
    let mut errors = Vec::new();
    let prompt = optional_string_field(&map, "prompt", &mut errors);
    let negative_prompt = string_field(&map, "negative_prompt", "", &mut errors);
    let steps = match map.get("steps") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for (idx, item) in items.iter().enumerate() {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    other => errors.push(pydantic_err(
                        "string_type",
                        json!(["body", "steps", idx]),
                        "Input should be a valid string",
                        other.clone(),
                    )),
                }
            }
            Some(out)
        }
        Some(other) => {
            errors.push(pydantic_err(
                "list_type",
                json!(["body", "steps"]),
                "Input should be a valid list",
                other.clone(),
            ));
            None
        }
    };
    let skip_existing = bool_field(&map, "skip_existing", true, &mut errors);
    let image_style = optional_string_field(&map, "image_style", &mut errors);
    if !errors.is_empty() {
        return Err(unprocessable(errors).into_response());
    }
    Ok(AssetGenerateBody {
        prompt,
        negative_prompt,
        steps,
        skip_existing,
        image_style,
    })
}

#[derive(Debug)]
struct ExpressionBody {
    expression: String,
    image_style: Option<String>,
}

fn parse_expression_body(raw: Value) -> Result<ExpressionBody, Response> {
    let map = body_object(raw)?;
    let mut errors = Vec::new();
    let expression = match map.get("expression") {
        None => {
            errors.push(pydantic_err(
                "missing",
                json!(["body", "expression"]),
                "Field required",
                Value::Object(map.clone()),
            ));
            String::new()
        }
        Some(Value::String(s)) => {
            if !VALID_EMOTIONS.contains(&s.as_str()) {
                errors.push(value_error(
                    "expression",
                    &format!(
                        "Invalid expression: {s}. Valid: {}",
                        VALID_EMOTIONS_SORTED.join(", ")
                    ),
                    json!(s),
                ));
            }
            s.clone()
        }
        Some(other) => {
            errors.push(pydantic_err(
                "string_type",
                json!(["body", "expression"]),
                "Input should be a valid string",
                other.clone(),
            ));
            String::new()
        }
    };
    let image_style = optional_string_field(&map, "image_style", &mut errors);
    if !errors.is_empty() {
        return Err(unprocessable(errors).into_response());
    }
    Ok(ExpressionBody {
        expression,
        image_style,
    })
}

#[derive(Debug)]
struct RegenerateBody {
    step: String,
    image_style: Option<String>,
    prompt: Option<String>,
    negative_prompt: String,
}

fn parse_regenerate_body(raw: Value) -> Result<RegenerateBody, Response> {
    let map = body_object(raw)?;
    let mut errors = Vec::new();
    let step = literal_step(&map, &mut errors);
    let image_style = optional_string_field(&map, "image_style", &mut errors);
    let prompt = optional_string_field(&map, "prompt", &mut errors);
    let negative_prompt = string_field(&map, "negative_prompt", "", &mut errors);
    if !errors.is_empty() {
        return Err(unprocessable(errors).into_response());
    }
    Ok(RegenerateBody {
        step,
        image_style,
        prompt,
        negative_prompt,
    })
}

#[derive(Debug)]
struct RemakePreviewBody {
    style_from: Option<String>,
    vibe_strength: f64,
    vibe_info_extracted: f64,
    prompt: Option<String>,
    seed: Option<i64>,
    image_style: Option<String>,
    backup_id: Option<String>,
    face_reference_url: Option<String>,
    import_as_is: bool,
    num_inference_steps: i64,
}

fn parse_remake_preview_body(raw: Value) -> Result<RemakePreviewBody, Response> {
    let map = body_object(raw)?;
    let mut errors = Vec::new();
    let style_from = optional_string_field(&map, "style_from", &mut errors);
    let vibe_strength = float_field(&map, "vibe_strength", 0.6, &mut errors);
    if map.contains_key("vibe_strength")
        && float_from_value(map.get("vibe_strength").unwrap()).is_ok()
        && !(0.0..=1.0).contains(&vibe_strength)
    {
        errors.push(value_error(
            "vibe_strength",
            &format!(
                "Value must be between 0.0 and 1.0 (got {})",
                py_float_str(vibe_strength)
            ),
            map.get("vibe_strength").cloned().unwrap_or(Value::Null),
        ));
    }
    let vibe_info_extracted = float_field(&map, "vibe_info_extracted", 0.8, &mut errors);
    if map.contains_key("vibe_info_extracted")
        && float_from_value(map.get("vibe_info_extracted").unwrap()).is_ok()
        && !(0.0..=1.0).contains(&vibe_info_extracted)
    {
        errors.push(value_error(
            "vibe_info_extracted",
            &format!(
                "Value must be between 0.0 and 1.0 (got {})",
                py_float_str(vibe_info_extracted)
            ),
            map.get("vibe_info_extracted")
                .cloned()
                .unwrap_or(Value::Null),
        ));
    }
    let prompt = optional_string_field(&map, "prompt", &mut errors);
    let seed = optional_int_field(&map, "seed", &mut errors);
    let image_style = optional_string_field(&map, "image_style", &mut errors);
    let backup_id = optional_string_field(&map, "backup_id", &mut errors);
    if let Some(value) = map.get("backup_id").and_then(Value::as_str)
        && !is_valid_backup_id(value)
    {
        errors.push(value_error(
            "backup_id",
            &format!("Invalid backup_id format: {value}. Expected: assets_backup_YYYYMMDD_HHMMSS"),
            json!(value),
        ));
    }
    let face_reference_url = optional_string_field(&map, "face_reference_url", &mut errors);
    if let Some(value) = map.get("face_reference_url").and_then(Value::as_str)
        && let Err(message) = validate_face_url(value)
    {
        errors.push(value_error("face_reference_url", &message, json!(value)));
    }
    let import_as_is = bool_field(&map, "import_as_is", false, &mut errors);
    let num_inference_steps = int_field(&map, "num_inference_steps", 25, &mut errors).clamp(5, 100);
    if !errors.is_empty() {
        return Err(unprocessable(errors).into_response());
    }
    Ok(RemakePreviewBody {
        style_from,
        vibe_strength,
        vibe_info_extracted,
        prompt,
        seed,
        image_style,
        backup_id,
        face_reference_url,
        import_as_is,
        num_inference_steps,
    })
}

#[derive(Debug)]
struct RemakeConfirmBody {
    backup_id: String,
    image_style: Option<String>,
    preview_file: Option<String>,
    fullbody_only: bool,
}

fn parse_remake_confirm_body(raw: Value) -> Result<RemakeConfirmBody, Response> {
    let map = body_object(raw)?;
    let mut errors = Vec::new();
    let backup_id = match map.get("backup_id") {
        None => {
            errors.push(pydantic_err(
                "missing",
                json!(["body", "backup_id"]),
                "Field required",
                Value::Object(map.clone()),
            ));
            String::new()
        }
        Some(Value::String(s)) => {
            if !is_valid_backup_id(s) {
                errors.push(value_error(
                    "backup_id",
                    &format!(
                        "Invalid backup_id format: {s}. Expected: assets_backup_YYYYMMDD_HHMMSS"
                    ),
                    json!(s),
                ));
            }
            s.clone()
        }
        Some(other) => {
            errors.push(pydantic_err(
                "string_type",
                json!(["body", "backup_id"]),
                "Input should be a valid string",
                other.clone(),
            ));
            String::new()
        }
    };
    let image_style = optional_string_field(&map, "image_style", &mut errors);
    let preview_file = optional_string_field(&map, "preview_file", &mut errors);
    let fullbody_only = bool_field(&map, "fullbody_only", false, &mut errors);
    if !errors.is_empty() {
        return Err(unprocessable(errors).into_response());
    }
    Ok(RemakeConfirmBody {
        backup_id,
        image_style,
        preview_file,
        fullbody_only,
    })
}

fn normalize_asset_steps(steps: Option<&[String]>) -> Option<Vec<String>> {
    let steps = steps?;
    let mut normalized = Vec::new();
    for step in steps {
        if !normalized.contains(step) {
            normalized.push(step.clone());
        }
    }
    let updates_references = normalized.iter().any(|s| s == "bustup" || s == "chibi");
    if updates_references && !normalized.iter().any(|s| s == "pixel") {
        normalized.push("pixel".to_string());
    }
    Some(normalized)
}

fn normalize_single_step(step: &str) -> Vec<String> {
    let input = vec![step.to_string()];
    normalize_asset_steps(Some(&input)).unwrap_or_else(|| vec![step.to_string()])
}

fn default_image_gen_config_map() -> Map<String, Value> {
    let value = json!({
        "backend": "api",
        "image_style": "realistic",
        "prefer_codex": true,
        "style_reference": null,
        "style_prefix": "",
        "style_suffix": "",
        "negative_prompt_extra": "",
        "vibe_strength": 0.6,
        "vibe_info_extracted": 0.8,
        "enable_3d": true,
        "pixel_base_sheet": null,
        "pixel_concurrency": 4,
        "diffusers_text2img_model": "auto",
        "diffusers_img2img_model": "auto",
        "diffusers_text2img_model_realistic": "",
        "diffusers_text2img_model_anime": "",
        "diffusers_device": "auto",
        "diffusers_torch_dtype": "auto",
        "diffusers_local_files_only": true,
        "diffusers_num_inference_steps": 28,
        "diffusers_img2img_strength": 0.55,
        "ip_adapter_model": "h94/IP-Adapter",
        "ip_adapter_scale": 0.6
    });
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn normalize_config_field(key: &str, value: &Value) -> Value {
    let float_keys = [
        "vibe_strength",
        "vibe_info_extracted",
        "diffusers_img2img_strength",
        "ip_adapter_scale",
    ];
    if float_keys.contains(&key)
        && let Some(number) = value.as_f64()
    {
        return json!(number);
    }
    if key == "backend"
        && let Some(s) = value.as_str()
        && s == "atlascloud"
    {
        return json!("api");
    }
    value.clone()
}

fn base_image_config(a: &Shared) -> Map<String, Value> {
    let mut map = default_image_gen_config_map();
    if let Ok(config) = load_config(Some(a.root.as_path()))
        && let Some(Value::Object(overlay)) = config.extra.get("image_gen")
    {
        let keys: Vec<String> = map.keys().cloned().collect();
        for key in keys {
            if let Some(value) = overlay.get(&key) {
                map.insert(key.clone(), normalize_config_field(&key, value));
            }
        }
    }
    map
}

fn effective_image_config(
    a: &Shared,
    image_style: Option<&str>,
    style_reference: Option<Option<Value>>,
) -> Value {
    let mut map = base_image_config(a);
    if let Some(style) = image_style {
        map.insert("image_style".into(), json!(style));
    }
    if let Some(reference) = style_reference {
        map.insert("style_reference".into(), reference.unwrap_or(Value::Null));
    }
    Value::Object(map)
}

fn image_config_with_style(style: &str) -> Value {
    let mut map = default_image_gen_config_map();
    map.insert("image_style".into(), json!(style));
    Value::Object(map)
}

fn config_image_style(a: &Shared) -> Option<String> {
    let config = load_config(Some(a.root.as_path())).ok()?;
    let style = config
        .extra
        .get("image_gen")?
        .get("image_style")?
        .as_str()?
        .to_string();
    if style.is_empty() { None } else { Some(style) }
}

fn resolve_style(a: &Shared, requested: Option<&str>) -> String {
    if let Some(style) = requested.filter(|s| !s.is_empty()) {
        return style.to_string();
    }
    config_image_style(a).unwrap_or_else(|| "realistic".to_string())
}

fn prompt_style(is_realistic: bool) -> &'static str {
    if is_realistic { "realistic" } else { "anime" }
}

fn worker_request(step: &str, anima_dir: &FsPath, options: Value, image_config: Value) -> Value {
    let mut map = Map::new();
    map.insert("step".into(), json!(step));
    map.insert(
        "anima_dir".into(),
        json!(anima_dir.to_string_lossy().into_owned()),
    );
    map.insert("options".into(), options);
    map.insert("image_config".into(), image_config);
    Value::Object(map)
}

fn internal_error_response() -> Response {
    crate::web::internal_error().into_response()
}

async fn worker_call(a: &App, request: Value) -> Result<Value, Response> {
    a.media_proxy
        .assets_worker()
        .request(request)
        .await
        .map_err(|_| internal_error_response())
}

fn anima_dir_for(a: &App, name: &str) -> Result<PathBuf, Response> {
    if crate::web::has_encoded_slash(&[name]) {
        return Err(crate::web::route_not_found().into_response());
    }
    let dir = a.root.join("animas").join(name);
    if !dir.exists() {
        return Err(detail(
            StatusCode::NOT_FOUND,
            format!("Anima not found: {name}"),
        ));
    }
    Ok(dir)
}

fn pipeline_map(result: &Value) -> Result<&Map<String, Value>, Response> {
    result
        .get("pipeline")
        .and_then(Value::as_object)
        .ok_or_else(internal_error_response)
}

fn path_value(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn file_name_from_path(path: &str) -> String {
    FsPath::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_default()
}

fn animation_paths(map: &Map<String, Value>) -> Vec<String> {
    map.get("animations")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.values()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn errors_value(map: &Map<String, Value>) -> Value {
    map.get("errors").cloned().unwrap_or_else(|| json!([]))
}

fn errors_joined(map: &Map<String, Value>) -> String {
    map.get("errors")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default()
}

fn generated_names_for_generate(map: &Map<String, Value>) -> Vec<String> {
    let mut generated = Vec::new();
    if path_value(map, "fullbody").is_some() {
        generated.push("avatar_fullbody.png".to_string());
    }
    if path_value(map, "bustup").is_some() {
        generated.push("avatar_bustup.png".to_string());
    }
    if let Some(path) = path_value(map, "icon") {
        generated.push(file_name_from_path(&path));
    }
    if path_value(map, "chibi").is_some() {
        generated.push("avatar_chibi.png".to_string());
    }
    if path_value(map, "model").is_some() {
        generated.push("avatar_chibi.glb".to_string());
    }
    if path_value(map, "rigged_model").is_some() {
        generated.push("avatar_chibi_rigged.glb".to_string());
    }
    if let Some(path) = path_value(map, "pixel_sheet") {
        generated.push(file_name_from_path(&path));
    }
    for path in animation_paths(map) {
        generated.push(file_name_from_path(&path));
    }
    generated
}

fn generated_names_actual(map: &Map<String, Value>) -> Vec<String> {
    let mut generated = Vec::new();
    for key in [
        "fullbody",
        "bustup",
        "icon",
        "chibi",
        "model",
        "rigged_model",
        "pixel_sheet",
    ] {
        if let Some(path) = path_value(map, key) {
            generated.push(file_name_from_path(&path));
        }
    }
    for path in animation_paths(map) {
        generated.push(file_name_from_path(&path));
    }
    generated
}

async fn generate_assets(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    let raw = match read_json_body(req).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let body = match parse_generate_body(raw) {
        Ok(b) => b,
        Err(response) => return response,
    };
    let anima_dir = match anima_dir_for(&a, &name) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let prompt = match body.prompt.filter(|p| !p.is_empty()) {
        Some(p) => p,
        None => return detail(StatusCode::BAD_REQUEST, "prompt is required"),
    };
    let image_style = body.image_style.as_deref().filter(|s| !s.is_empty());
    let config = match image_style {
        Some(style) => effective_image_config(&a, Some(style), None),
        None => Value::Null,
    };
    let steps = normalize_asset_steps(body.steps.as_deref());
    let options = json!({
        "prompt": prompt,
        "negative_prompt": body.negative_prompt,
        "skip_existing": body.skip_existing,
        "steps": steps,
    });
    let request = worker_request("generate", &anima_dir, options, config);
    let result = match worker_call(&a, request).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let pipeline = match pipeline_map(&result) {
        Ok(map) => map.clone(),
        Err(response) => return response,
    };
    let generated = generated_names_for_generate(&pipeline);
    if !generated.is_empty() {
        a.events.emit(
            "anima.assets_updated",
            json!({
                "name": name,
                "assets": generated,
                "errors": errors_value(&pipeline),
            }),
        );
    }
    ok_json(Value::Object(pipeline))
}

async fn generate_expression(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    let raw = match read_json_body(req).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let body = match parse_expression_body(raw) {
        Ok(b) => b,
        Err(response) => return response,
    };
    let anima_dir = match anima_dir_for(&a, &name) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let is_realistic = body.image_style.as_deref() == Some("realistic");
    let ref_filename = if is_realistic {
        "avatar_fullbody_realistic.png"
    } else {
        "avatar_fullbody.png"
    };
    let reference_path = anima_dir.join("assets").join(ref_filename);
    if !reference_path.exists() {
        return detail(
            StatusCode::NOT_FOUND,
            format!("No reference image ({ref_filename}) found"),
        );
    }
    let reference_bytes = match std::fs::read(&reference_path) {
        Ok(bytes) => bytes,
        Err(_) => return internal_error_response(),
    };
    let style = body
        .image_style
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("anime");
    let config = effective_image_config(&a, Some(style), None);
    let options = json!({
        "expression": body.expression,
        "reference_image_b64": base64::engine::general_purpose::STANDARD.encode(&reference_bytes),
    });
    let request = worker_request("generate_expression", &anima_dir, options, config);
    let result = match worker_call(&a, request).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let path = result
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(path) = &path {
        a.events.emit(
            "anima.assets_updated",
            json!({
                "name": name,
                "assets": [file_name_from_path(path)],
                "expression": body.expression,
            }),
        );
    }
    let url = path
        .as_ref()
        .map(|path| format!("/api/animas/{name}/assets/{}", file_name_from_path(path)));
    ok_json(json!({
        "expression": body.expression,
        "path": path,
        "url": url,
    }))
}

async fn regenerate_step(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    let raw = match read_json_body(req).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let body = match parse_regenerate_body(raw) {
        Ok(b) => b,
        Err(response) => return response,
    };
    let anima_dir = match anima_dir_for(&a, &name) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let style = body
        .image_style
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("anime");
    let mut prompt = body.prompt.unwrap_or_default();
    if body.step == "fullbody" {
        if prompt.is_empty() {
            let request = worker_request(
                "resolve_prompt",
                &anima_dir,
                json!({"style": prompt_style(style == "realistic")}),
                Value::Null,
            );
            let result = match worker_call(&a, request).await {
                Ok(v) => v,
                Err(response) => return response,
            };
            prompt = result
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
        if prompt.trim().is_empty() {
            return detail(
                StatusCode::BAD_REQUEST,
                "prompt is required for fullbody regeneration (or add assets/prompt.txt)",
            );
        }
    }
    let config = image_config_with_style(style);
    let steps = normalize_single_step(&body.step);
    let options = json!({
        "prompt": prompt,
        "negative_prompt": body.negative_prompt,
        "skip_existing": false,
        "steps": steps,
    });
    let request = worker_request("regenerate_step", &anima_dir, options, config);
    let result = match worker_call(&a, request).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let pipeline = match pipeline_map(&result) {
        Ok(map) => map.clone(),
        Err(response) => return response,
    };
    let generated = generated_names_actual(&pipeline);
    if !generated.is_empty() {
        a.events.emit(
            "anima.assets_updated",
            json!({
                "name": name,
                "assets": generated,
                "errors": errors_value(&pipeline),
            }),
        );
    }
    let mut response = Map::new();
    response.insert("ok".into(), Value::Bool(true));
    for (key, value) in pipeline {
        response.insert(key, value);
    }
    ok_json(Value::Object(response))
}

fn copy_dir_all(src: &FsPath, dst: &FsPath) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_all(&path, &target)?;
        } else if file_type.is_symlink() {
            let resolved = std::fs::read_link(&path)?;
            let _ = std::fs::remove_file(&target);
            std::os::unix::fs::symlink(resolved, &target)?;
        } else {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn next_preview_counter(assets_dir: &FsPath, is_realistic: bool) -> usize {
    let mut names = Vec::new();
    let suffix = if is_realistic {
        "_realistic.png"
    } else {
        ".png"
    };
    if let Ok(entries) = std::fs::read_dir(assets_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("_preview_") && name.ends_with(suffix) {
                names.push(name);
            }
        }
    }
    names.sort();
    if names.is_empty() {
        return 1;
    }
    let last = names.last().unwrap();
    let stem = last
        .strip_suffix(".png")
        .map(|s| s.replace("_realistic", ""))
        .unwrap_or_else(|| last.clone());
    for part in stem.split('_').rev() {
        if !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && let Ok(value) = part.parse::<usize>()
        {
            return value + 1;
        }
    }
    names.len() + 1
}

fn preview_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn preview_url(name: &str, filename: &str) -> String {
    format!(
        "/api/animas/{name}/assets/{filename}?v={}",
        preview_timestamp()
    )
}

fn emit_preview_progress_error(app: &App, name: &str, error: String) {
    app.events.emit(
        "anima.image_gen_progress",
        json!({
            "name": name,
            "step": "fullbody",
            "current": -1,
            "total": -1,
            "pct": -1,
            "error": error,
        }),
    );
}

fn emit_preview_ready(
    app: &App,
    name: &str,
    assets_dir: &FsPath,
    is_realistic: bool,
    source_bytes: &[u8],
    seed: Option<i64>,
    backup_id: &str,
) -> Result<(), String> {
    std::fs::create_dir_all(assets_dir).map_err(|err| err.to_string())?;
    let counter = next_preview_counter(assets_dir, is_realistic);
    let preview_filename = if is_realistic {
        format!("_preview_{counter:03}_realistic.png")
    } else {
        format!("_preview_{counter:03}.png")
    };
    std::fs::write(assets_dir.join(&preview_filename), source_bytes)
        .map_err(|err| err.to_string())?;
    let url = preview_url(name, &preview_filename);
    app.events.emit(
        "anima.remake_preview_ready",
        json!({
            "name": name,
            "preview_url": url,
            "preview_file": preview_filename,
            "seed_used": seed,
            "backup_id": backup_id,
        }),
    );
    Ok(())
}

struct PreviewBackground {
    app: Shared,
    worker: AssetsWorker,
    name: String,
    anima_dir: PathBuf,
    assets_dir: PathBuf,
    backup_dir: PathBuf,
    backup_id: String,
    original_backup_id: Option<String>,
    is_realistic: bool,
    seed: Option<i64>,
    import_as_is: bool,
    low_vram: bool,
    vibe_b64: Option<String>,
    face_b64: Option<String>,
    request: Value,
}

impl PreviewBackground {
    async fn run(self) {
        let output_filename = if self.is_realistic {
            "avatar_fullbody_realistic.png"
        } else {
            "avatar_fullbody.png"
        };
        let style = prompt_style(self.is_realistic);

        if self.import_as_is
            && let Some(face_b64) = &self.face_b64
        {
            let request = worker_request(
                "import_as_is",
                &self.anima_dir,
                json!({"image_b64": face_b64, "style": style}),
                Value::Null,
            );
            if let Ok(result) = self.worker.request(request).await
                && let Some(encoded) = result.get("image_b64").and_then(Value::as_str)
                && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded)
                && emit_preview_ready(
                    &self.app,
                    &self.name,
                    &self.assets_dir,
                    self.is_realistic,
                    &bytes,
                    self.seed,
                    &self.backup_id,
                )
                .is_ok()
            {
                return;
            }
        }

        if self.low_vram
            && let Some(vibe_b64) = &self.vibe_b64
        {
            let request = worker_request(
                "resize_vibe",
                &self.anima_dir,
                json!({"image_b64": vibe_b64, "style": style}),
                Value::Null,
            );
            if let Ok(result) = self.worker.request(request).await
                && let Some(encoded) = result.get("image_b64").and_then(Value::as_str)
                && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded)
                && emit_preview_ready(
                    &self.app,
                    &self.name,
                    &self.assets_dir,
                    self.is_realistic,
                    &bytes,
                    self.seed,
                    &self.backup_id,
                )
                .is_ok()
            {
                return;
            }
        }

        let result = match self.worker.request(self.request.clone()).await {
            Ok(value) => value,
            Err(_) => {
                emit_preview_progress_error(
                    &self.app,
                    &self.name,
                    "Internal error during preview generation".to_string(),
                );
                return;
            }
        };
        let pipeline = match result.get("pipeline").and_then(Value::as_object) {
            Some(map) => map.clone(),
            None => {
                emit_preview_progress_error(
                    &self.app,
                    &self.name,
                    "Internal error during preview generation".to_string(),
                );
                return;
            }
        };
        let errors = pipeline
            .get("errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !errors.is_empty() {
            if self.original_backup_id.is_none() && self.backup_dir.exists() {
                if self.assets_dir.exists() {
                    let _ = std::fs::remove_dir_all(&self.assets_dir);
                }
                let _ = std::fs::rename(&self.backup_dir, &self.assets_dir);
            }
            emit_preview_progress_error(&self.app, &self.name, errors_joined(&pipeline));
            return;
        }

        if let Some(progress) = result.get("fullbody_progress").and_then(Value::as_array) {
            for item in progress {
                let current = item.get("current").and_then(Value::as_i64).unwrap_or(0);
                let total = item.get("total").and_then(Value::as_i64).unwrap_or(0);
                let pct = if total > 0 { current * 100 / total } else { 0 };
                self.app.events.emit(
                    "anima.image_gen_progress",
                    json!({
                        "name": self.name,
                        "step": "fullbody",
                        "current": current,
                        "total": total,
                        "pct": pct,
                    }),
                );
            }
        }

        let source_path = self.assets_dir.join(output_filename);
        if source_path.exists() {
            let generated_bytes = match std::fs::read(&source_path) {
                Ok(bytes) => bytes,
                Err(err) => {
                    emit_preview_progress_error(&self.app, &self.name, err.to_string());
                    return;
                }
            };
            let original_avatar = self.backup_dir.join(output_filename);
            if original_avatar.exists() {
                let original = match std::fs::read(&original_avatar) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        emit_preview_progress_error(&self.app, &self.name, err.to_string());
                        return;
                    }
                };
                if let Err(err) = std::fs::write(&source_path, original) {
                    emit_preview_progress_error(&self.app, &self.name, err.to_string());
                    return;
                }
            }
            if let Err(err) = emit_preview_ready(
                &self.app,
                &self.name,
                &self.assets_dir,
                self.is_realistic,
                &generated_bytes,
                self.seed,
                &self.backup_id,
            ) {
                emit_preview_progress_error(&self.app, &self.name, err);
            }
        }
    }
}

async fn low_vram_mode(a: &App, anima_dir: &FsPath) -> bool {
    let request = worker_request("low_vram", anima_dir, json!({}), Value::Null);
    match a.media_proxy.assets_worker().request(request).await {
        Ok(result) => result
            .get("low_vram")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        Err(_) => false,
    }
}

async fn resolve_prompt_worker(
    a: &App,
    anima_dir: &FsPath,
    style: &str,
) -> Result<Option<String>, Response> {
    let request = worker_request(
        "resolve_prompt",
        anima_dir,
        json!({"style": style}),
        Value::Null,
    );
    let result = worker_call(a, request).await?;
    Ok(result
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string))
}

async fn extract_prompt_worker(
    a: &App,
    anima_dir: &FsPath,
    style: &str,
) -> Result<Option<String>, Response> {
    let request = worker_request(
        "extract_prompt",
        anima_dir,
        json!({"style": style, "synthesize": true}),
        Value::Null,
    );
    let worker = a.media_proxy.assets_worker().clone();
    let future = worker.request(request);
    match tokio::time::timeout(std::time::Duration::from_secs(45), future).await {
        Ok(Ok(result)) => Ok(result
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)),
        Ok(Err(_)) => Err(internal_error_response()),
        Err(_) => Ok(None),
    }
}

fn default_prompt(name: &str, is_realistic: bool) -> String {
    if is_realistic {
        format!(
            "realistic full-length full-body photo of a professional young Japanese person \
             named {name}, solo, single subject, one person only, standing naturally, \
             centered composition, facing camera, plain modern office lobby background, \
             minimal background clutter, friendly approachable expression, neat appearance, \
             clean professional attire, polished office style, natural lighting, high detail, \
             no other people, no crowd, no duplicate body, no extra limbs"
        )
    } else {
        format!(
            "1girl, {name}, solo, standing, full body, simple background, \
             office lady, professional attire, neat hair, smile, looking at viewer, \
             high quality, detailed"
        )
    }
}

pub(crate) async fn remake_preview(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    let client_host = crate::web_assets_extra::request_client_host(&req);
    let raw = match read_json_body(req).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let body = match parse_remake_preview_body(raw) {
        Ok(b) => b,
        Err(response) => return response,
    };
    let anima_dir = match anima_dir_for(&a, &name) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let style = resolve_style(&a, body.image_style.as_deref());
    let is_realistic = style == "realistic";
    let style_prompt = prompt_style(is_realistic);
    let animas_dir = a.root.join("animas");

    let mut vibe_image: Option<Vec<u8>> = None;
    if let Some(style_from) = body.style_from.as_deref().filter(|s| !s.is_empty()) {
        let style_dir = animas_dir.join(style_from);
        if !style_dir.exists() {
            return detail(
                StatusCode::NOT_FOUND,
                format!("Style reference anima not found: {style_from}"),
            );
        }
        let style_ref_filename = if is_realistic {
            "avatar_fullbody_realistic.png"
        } else {
            "avatar_fullbody.png"
        };
        let style_fullbody = style_dir.join("assets").join(style_ref_filename);
        if !style_fullbody.exists() {
            return detail(
                StatusCode::NOT_FOUND,
                format!("Style reference has no {style_ref_filename}: {style_from}"),
            );
        }
        vibe_image = match std::fs::read(&style_fullbody) {
            Ok(bytes) => Some(bytes),
            Err(_) => return internal_error_response(),
        };
    }

    let mut face_reference_bytes: Option<Vec<u8>> = None;
    if let Some(url) = body.face_reference_url.as_deref().filter(|s| !s.is_empty()) {
        match proxy_fetch_bytes(&a, url, &client_host).await {
            Ok((bytes, _)) => face_reference_bytes = Some(bytes),
            Err((status, message, retry_after)) => {
                let mut response = detail(status, message);
                if let Some(seconds) = retry_after
                    && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
                {
                    response
                        .headers_mut()
                        .insert(header::HeaderName::from_static("retry-after"), value);
                }
                return response;
            }
        }
    }

    let mut prompt = body.prompt.clone().filter(|p| !p.is_empty());
    if prompt.is_none() {
        prompt = match resolve_prompt_worker(&a, &anima_dir, style_prompt).await {
            Ok(value) => value,
            Err(response) => return response,
        };
        if prompt.is_none() {
            prompt = match extract_prompt_worker(&a, &anima_dir, style_prompt).await {
                Ok(value) => value,
                Err(response) => return response,
            };
        }
        if prompt.is_none() {
            let fallback = default_prompt(&name, is_realistic);
            let assets_dir = anima_dir.join("assets");
            let _ = std::fs::create_dir_all(&assets_dir);
            let cache_name = if is_realistic {
                "prompt_realistic.txt"
            } else {
                "prompt.txt"
            };
            let _ = std::fs::write(assets_dir.join(cache_name), format!("{fallback}\n"));
            prompt = Some(fallback);
        }
    }
    let prompt = prompt.unwrap_or_default();

    let assets_dir = anima_dir.join("assets");
    let original_backup_id = body.backup_id.clone().filter(|s| !s.is_empty());
    let backup_id = if let Some(id) = &original_backup_id {
        let backup_dir = anima_dir.join(id);
        if !backup_dir.exists() {
            return detail(StatusCode::NOT_FOUND, format!("Backup not found: {id}"));
        }
        id.clone()
    } else {
        let ts = (a.now)()
            .with_timezone(&app_offset())
            .format("%Y%m%d_%H%M%S");
        let id = format!("assets_backup_{ts}");
        let backup_dir = anima_dir.join(&id);
        if assets_dir.exists() && copy_dir_all(&assets_dir, &backup_dir).is_err() {
            return internal_error_response();
        }
        id
    };
    let backup_dir = anima_dir.join(&backup_id);

    let config = effective_image_config(&a, Some(&style), Some(None));
    let vibe_b64 = vibe_image
        .as_ref()
        .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes));
    let face_b64 = face_reference_bytes
        .as_ref()
        .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes));
    let mut options = Map::new();
    options.insert("prompt".into(), json!(prompt));
    options.insert("negative_prompt".into(), json!(""));
    options.insert("skip_existing".into(), json!(false));
    options.insert("steps".into(), json!(["fullbody"]));
    options.insert("seed".into(), json!(body.seed));
    if let Some(encoded) = &vibe_b64 {
        options.insert("vibe_image_b64".into(), json!(encoded));
    }
    if let Some(encoded) = &face_b64 {
        options.insert("face_reference_image_b64".into(), json!(encoded));
    }
    if vibe_b64.is_some() || face_b64.is_some() {
        options.insert("vibe_strength".into(), json!(body.vibe_strength));
        options.insert(
            "vibe_info_extracted".into(),
            json!(body.vibe_info_extracted),
        );
    }
    options.insert(
        "num_inference_steps".into(),
        json!(body.num_inference_steps),
    );
    let request = worker_request("remake_preview", &anima_dir, Value::Object(options), config);

    let low_vram = low_vram_mode(&a, &anima_dir).await;
    a.events.emit(
        "anima.image_gen_progress",
        json!({
            "name": name,
            "step": "fullbody",
            "current": 0,
            "total": 0,
            "pct": 0,
            "low_vram": low_vram,
        }),
    );

    let background = PreviewBackground {
        app: a.clone(),
        worker: a.media_proxy.assets_worker().clone(),
        name: name.clone(),
        anima_dir,
        assets_dir,
        backup_dir,
        backup_id: backup_id.clone(),
        original_backup_id,
        is_realistic,
        seed: body.seed,
        import_as_is: body.import_as_is,
        low_vram,
        vibe_b64,
        face_b64,
        request,
    };
    tokio::spawn(background.run());

    (
        StatusCode::ACCEPTED,
        Json(json!({"status": "generating", "backup_id": backup_id})),
    )
        .into_response()
}

struct FullbodyCopyBackground {
    app: Shared,
    name: String,
    fullbody_path: PathBuf,
    assets_dir: PathBuf,
    backup_dir: PathBuf,
    is_realistic: bool,
}

impl FullbodyCopyBackground {
    fn emit(&self, event: &str, data: Value) {
        self.app.events.emit(event, data);
    }

    fn run(self) {
        let bustup_name = if self.is_realistic {
            "avatar_bustup_realistic.png"
        } else {
            "avatar_bustup.png"
        };
        let style_suffix = if self.is_realistic { "_realistic" } else { "" };
        let result: Result<(), std::io::Error> = (|| {
            std::fs::copy(&self.fullbody_path, self.assets_dir.join(bustup_name))?;
            self.emit(
                "anima.remake_progress",
                json!({
                    "name": self.name,
                    "step": "bustup",
                    "status": "completed",
                    "progress_pct": 100,
                }),
            );
            for expr in EXPRESSION_COPY_ORDER {
                let expr_name = format!("avatar_bustup_{expr}{style_suffix}.png");
                std::fs::copy(&self.fullbody_path, self.assets_dir.join(expr_name))?;
                self.emit(
                    "anima.remake_progress",
                    json!({
                        "name": self.name,
                        "step": format!("expression:{expr}"),
                        "status": "completed",
                        "progress_pct": 100,
                    }),
                );
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                if self.backup_dir.exists() {
                    let _ = std::fs::remove_dir_all(&self.backup_dir);
                }
                self.emit(
                    "anima.remake_complete",
                    json!({
                        "name": self.name,
                        "steps_completed": ["fullbody_copy"],
                        "errors": [],
                    }),
                );
            }
            Err(_) => {
                self.emit(
                    "anima.remake_complete",
                    json!({
                        "name": self.name,
                        "steps_completed": [],
                        "errors": ["Internal error during fullbody copy"],
                    }),
                );
            }
        }
    }
}

struct CascadeBackground {
    app: Shared,
    worker: AssetsWorker,
    name: String,
    backup_dir: PathBuf,
    assets_dir: PathBuf,
    request: Value,
}

impl CascadeBackground {
    async fn run(self) {
        let result = match self.worker.request(self.request).await {
            Ok(value) => value,
            Err(_) => {
                self.app.events.emit(
                    "anima.remake_complete",
                    json!({
                        "name": self.name,
                        "steps_completed": [],
                        "errors": ["Internal error during cascade rebuild"],
                    }),
                );
                return;
            }
        };
        let pipeline = match result.get("pipeline").and_then(Value::as_object) {
            Some(map) => map.clone(),
            None => {
                self.app.events.emit(
                    "anima.remake_complete",
                    json!({
                        "name": self.name,
                        "steps_completed": [],
                        "errors": ["Internal error during cascade rebuild"],
                    }),
                );
                return;
            }
        };
        if let Some(progress) = result.get("progress").and_then(Value::as_array) {
            for item in progress {
                let step = item.get("step").and_then(Value::as_str).unwrap_or("");
                let status = item.get("status").and_then(Value::as_str).unwrap_or("");
                let pct = item.get("pct").and_then(Value::as_i64).unwrap_or(0);
                self.app.events.emit(
                    "anima.remake_progress",
                    json!({
                        "name": self.name,
                        "step": step,
                        "status": status,
                        "progress_pct": pct,
                    }),
                );
            }
        }
        let mut completed = Vec::new();
        let has_bustup = pipeline
            .get("bustup_expressions")
            .and_then(Value::as_object)
            .is_some_and(|map| !map.is_empty());
        if has_bustup {
            completed.push("bustup");
        }
        if path_value(&pipeline, "chibi").is_some() {
            completed.push("chibi");
        }
        if path_value(&pipeline, "model").is_some() {
            completed.push("3d");
        }
        if path_value(&pipeline, "rigged_model").is_some() {
            completed.push("rigging");
        }
        if path_value(&pipeline, "pixel_sheet").is_some() {
            completed.push("pixel");
        }
        let has_animations = pipeline
            .get("animations")
            .and_then(Value::as_object)
            .is_some_and(|map| !map.is_empty());
        if has_animations {
            completed.push("animations");
        }
        if self.backup_dir.exists() {
            let _ = std::fs::remove_dir_all(&self.backup_dir);
        }
        let slack_request = worker_request(
            "update_slack_avatar",
            self.assets_dir.parent().unwrap_or(&self.assets_dir),
            json!({
                "name": self.name,
                "assets_dir": self.assets_dir.to_string_lossy().into_owned(),
            }),
            Value::Null,
        );
        let _ = self.worker.request(slack_request).await;
        self.app.events.emit(
            "anima.remake_complete",
            json!({
                "name": self.name,
                "steps_completed": completed,
                "errors": errors_value(&pipeline),
            }),
        );
    }
}

async fn remake_confirm(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    let raw = match read_json_body(req).await {
        Ok(v) => v,
        Err(response) => return response,
    };
    let body = match parse_remake_confirm_body(raw) {
        Ok(b) => b,
        Err(response) => return response,
    };
    let anima_dir = match anima_dir_for(&a, &name) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    let backup_dir = anima_dir.join(&body.backup_id);
    if !backup_dir.exists() {
        return detail(
            StatusCode::NOT_FOUND,
            format!("Backup not found: {}", body.backup_id),
        );
    }
    let style = resolve_style(&a, body.image_style.as_deref());
    let is_realistic = style == "realistic";
    let style_prompt = prompt_style(is_realistic);
    let fullbody_filename = if is_realistic {
        "avatar_fullbody_realistic.png"
    } else {
        "avatar_fullbody.png"
    };
    let assets_dir = anima_dir.join("assets");

    if let Some(preview_file) = body.preview_file.as_deref().filter(|s| !s.is_empty()) {
        let safe_preview = FsPath::new(preview_file)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if safe_preview != preview_file || preview_file.contains("..") {
            return detail(StatusCode::BAD_REQUEST, "Invalid preview filename");
        }
        let preview_path = assets_dir.join(safe_preview);
        if !preview_path.exists() {
            return detail(
                StatusCode::NOT_FOUND,
                format!("Preview file not found: {safe_preview}"),
            );
        }
        if std::fs::copy(&preview_path, assets_dir.join(fullbody_filename)).is_err() {
            return internal_error_response();
        }
    }

    let fullbody_path = assets_dir.join(fullbody_filename);
    if !fullbody_path.exists() {
        return detail(
            StatusCode::BAD_REQUEST,
            format!("No {fullbody_filename} preview found. Run remake-preview first."),
        );
    }

    if body.fullbody_only {
        let remaining_steps = {
            let mut steps = vec!["bustup".to_string()];
            for expr in EXPRESSION_COPY_ORDER {
                steps.push(format!("expression:{expr}"));
            }
            steps
        };
        let background = FullbodyCopyBackground {
            app: a.clone(),
            name: name.clone(),
            fullbody_path,
            assets_dir,
            backup_dir,
            is_realistic,
        };
        tokio::spawn(async move { background.run() });
        return ok_json(json!({
            "status": "started",
            "steps": remaining_steps,
            "mode": "fullbody_only",
        }));
    }

    let prompt = match resolve_prompt_worker(&a, &anima_dir, style_prompt).await {
        Ok(Some(prompt)) => prompt,
        Ok(None) => {
            return detail(
                StatusCode::BAD_REQUEST,
                "No prompt available in assets. Cannot cascade rebuild.",
            );
        }
        Err(response) => return response,
    };
    let remaining_steps: Vec<String> = if is_realistic {
        vec!["bustup".to_string(), "pixel".to_string()]
    } else {
        vec![
            "bustup".to_string(),
            "chibi".to_string(),
            "pixel".to_string(),
            "3d".to_string(),
            "rigging".to_string(),
            "animations".to_string(),
        ]
    };
    let config = effective_image_config(&a, Some(&style), None);
    let options = json!({
        "prompt": prompt,
        "negative_prompt": "",
        "skip_existing": false,
        "steps": remaining_steps,
    });
    let request = worker_request("remake_cascade", &anima_dir, options, config);
    let background = CascadeBackground {
        app: a.clone(),
        worker: a.media_proxy.assets_worker().clone(),
        name: name.clone(),
        backup_dir,
        assets_dir,
        request,
    };
    tokio::spawn(background.run());
    ok_json(json!({
        "status": "started",
        "steps": remaining_steps,
    }))
}
