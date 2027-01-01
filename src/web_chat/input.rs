//! Chat request parsing and attachment helpers.
use super::*;

/// The efforts the chat offers; both the Claude and the Codex CLI accept them.
const CHAT_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

#[derive(Clone, Debug)]
pub struct ImageAttachment {
    pub data: String,
    pub media_type: String,
}

#[derive(Clone, Debug)]
pub struct FileAttachment {
    pub name: String,
    pub media_type: String,
    pub data: String,
}

#[derive(Clone, Debug)]
pub struct ChatRequest {
    pub message: String,
    pub from_person: String,
    pub intent: String,
    pub images: Vec<ImageAttachment>,
    pub files: Vec<FileAttachment>,
    pub resume: Option<String>,
    pub last_event_id: Option<String>,
    pub thread_id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Names one send. A phone that lost its connection repeats the request with the same
    /// ID, and the message still runs only once.
    pub request_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SavedFile {
    pub name: String,
    pub path: String,
    pub size: usize,
    pub media_type: String,
}

impl SavedFile {
    pub(super) fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), Value::String(self.name.clone()));
        m.insert("path".into(), Value::String(self.path.clone()));
        m.insert("size".into(), Value::from(self.size));
        m.insert("media_type".into(), Value::String(self.media_type.clone()));
        Value::Object(m)
    }
}

fn err_obj(kind: &str, loc: Value, msg: &str, input: Value) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), Value::String(kind.into()));
    m.insert("loc".into(), loc);
    m.insert("msg".into(), Value::String(msg.into()));
    m.insert("input".into(), input);
    Value::Object(m)
}

fn loc(parts: &[&str]) -> Value {
    Value::Array(parts.iter().map(|s| Value::String((*s).into())).collect())
}
fn loc_idx(parts: &[&str], idx: usize, key: &str) -> Value {
    let mut v = loc(parts);
    if let Value::Array(a) = &mut v {
        a.push(Value::from(idx));
        if !key.is_empty() {
            a.push(Value::String(key.into()));
        }
    }
    v
}

fn validate_string_field(
    body: &Map<String, Value>,
    key: &str,
    required: bool,
    default: Option<&str>,
    errors: &mut Vec<Value>,
) -> Option<String> {
    match body.get(key) {
        None if required => {
            errors.push(err_obj(
                "missing",
                loc(&["body", key]),
                "Field required",
                Value::Object(body.clone()),
            ));
            None
        }
        None => default.map(str::to_string),
        Some(Value::String(s)) => Some(s.clone()),
        Some(v) => {
            errors.push(err_obj(
                "string_type",
                loc(&["body", key]),
                "Input should be a valid string",
                v.clone(),
            ));
            None
        }
    }
}

fn validate_optional_string_field(
    body: &Map<String, Value>,
    key: &str,
    errors: &mut Vec<Value>,
) -> Option<String> {
    match body.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(v) => {
            errors.push(err_obj(
                "string_type",
                loc(&["body", key]),
                "Input should be a valid string",
                v.clone(),
            ));
            None
        }
    }
}

fn validate_list_field(
    body: &Map<String, Value>,
    key: &str,
    required_fields: &[&str],
    errors: &mut Vec<Value>,
) -> Option<Vec<Map<String, Value>>> {
    let Some(v) = body.get(key) else {
        return Some(Vec::new());
    };
    let Value::Array(items) = v else {
        errors.push(err_obj(
            "list_type",
            loc(&["body", key]),
            "Input should be a valid list",
            v.clone(),
        ));
        return None;
    };
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let Value::Object(obj) = item else {
            errors.push(err_obj(
                "model_attributes_type",
                loc_idx(&["body", key], i, ""),
                "Input should be a valid dictionary or object to extract fields from",
                item.clone(),
            ));
            continue;
        };
        let mut ok = true;
        for field in required_fields {
            match obj.get(*field) {
                None => {
                    errors.push(err_obj(
                        "missing",
                        loc_idx(&["body", key], i, field),
                        "Field required",
                        item.clone(),
                    ));
                    ok = false;
                }
                Some(Value::String(_)) => {}
                Some(val) => {
                    errors.push(err_obj(
                        "string_type",
                        loc_idx(&["body", key], i, field),
                        "Input should be a valid string",
                        val.clone(),
                    ));
                    ok = false;
                }
            }
        }
        if ok {
            out.push(obj.clone());
        }
    }
    Some(out)
}

pub fn parse_chat_request_bytes(bytes: &[u8]) -> Result<ChatRequest, Response> {
    let raw: Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            let mut ctx = Map::new();
            ctx.insert("error".into(), Value::String(e.to_string()));
            let mut err = Map::new();
            err.insert("type".into(), Value::String("json_invalid".into()));
            err.insert("loc".into(), loc(&["body"]));
            err.insert("msg".into(), Value::String("JSON decode error".into()));
            err.insert("input".into(), Value::Object(Map::new()));
            err.insert("ctx".into(), Value::Object(ctx));
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": [Value::Object(err)]})),
            )
                .into_response());
        }
    };
    let Value::Object(body) = &raw else {
        let e = err_obj(
            "model_attributes_type",
            loc(&["body"]),
            "Input should be a valid dictionary or object to extract fields from",
            raw.clone(),
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [e]})),
        )
            .into_response());
    };
    let mut errors = Vec::new();
    let message = validate_string_field(body, "message", true, None, &mut errors);
    let from_person = validate_string_field(body, "from_person", false, Some("human"), &mut errors);
    let intent = validate_string_field(body, "intent", false, Some(""), &mut errors);
    let images_raw = validate_list_field(body, "images", &["data", "media_type"], &mut errors);
    let files_raw =
        validate_list_field(body, "files", &["name", "media_type", "data"], &mut errors);
    let resume = validate_optional_string_field(body, "resume", &mut errors);
    let last_event_id = validate_optional_string_field(body, "last_event_id", &mut errors);
    let thread_id = validate_string_field(body, "thread_id", false, Some("default"), &mut errors);
    let model = validate_optional_string_field(body, "model", &mut errors);
    let effort =
        validate_optional_string_field(body, "effort", &mut errors).filter(|e| !e.is_empty());
    if let Some(value) = &effort
        && !CHAT_EFFORTS.contains(&value.as_str())
    {
        errors.push(err_obj(
            "literal_error",
            loc(&["body", "effort"]),
            "Input should be 'low', 'medium', 'high', 'xhigh' or 'max'",
            Value::String(value.clone()),
        ));
    }
    let request_id = validate_optional_string_field(body, "request_id", &mut errors)
        .filter(|id| !id.is_empty() && id.len() <= 100);
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": errors})),
        )
            .into_response());
    }
    let images = images_raw
        .unwrap_or_default()
        .into_iter()
        .map(|m| ImageAttachment {
            data: m["data"].as_str().unwrap_or("").to_string(),
            media_type: m["media_type"].as_str().unwrap_or("").to_string(),
        })
        .collect();
    let files = files_raw
        .unwrap_or_default()
        .into_iter()
        .map(|m| FileAttachment {
            name: m["name"].as_str().unwrap_or("").to_string(),
            media_type: m["media_type"].as_str().unwrap_or("").to_string(),
            data: m["data"].as_str().unwrap_or("").to_string(),
        })
        .collect();
    Ok(ChatRequest {
        message: message.unwrap_or_default(),
        from_person: from_person.unwrap_or_else(|| "human".into()),
        intent: intent.unwrap_or_default(),
        images,
        files,
        resume,
        last_event_id,
        thread_id: thread_id.unwrap_or_else(|| "default".into()),
        model,
        effort,
        request_id,
    })
}

pub(super) fn validate_images(images: &[ImageAttachment]) -> Option<String> {
    let total: usize = images.iter().map(|i| i.data.chars().count()).sum();
    if total > MAX_IMAGE_PAYLOAD_SIZE {
        let size_mb = (total / 1024 / 1024).to_string();
        return Some(t("chat.image_too_large", &[("size_mb", &size_mb)]));
    }
    for img in images {
        if !SUPPORTED_IMAGE_TYPES.contains(&img.media_type.as_str()) {
            return Some(t(
                "chat.unsupported_image_format",
                &[("media_type", &img.media_type)],
            ));
        }
    }
    None
}

fn decode_strict_b64(data: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(data.as_bytes())
        .ok()
}

fn decode_lenient_b64(data: &str) -> Option<Vec<u8>> {
    let filtered: String = data
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/' || *c == '=')
        .collect();
    let data_part = filtered.trim_end_matches('=');
    let provided_padding = filtered.len() - data_part.len();
    let rem = data_part.len() % 4;
    if rem == 1 {
        return None;
    }
    let required_padding = if rem == 0 { 0 } else { 4 - rem };
    if provided_padding < required_padding {
        return None;
    }
    let mut normalized = data_part.to_string();
    normalized.push_str(&"=".repeat(required_padding));
    base64::engine::general_purpose::STANDARD
        .decode(normalized.as_bytes())
        .ok()
}

pub(super) fn validate_files(files: &[FileAttachment]) -> Option<(String, StatusCode)> {
    if files.len() > MAX_CHAT_FILE_COUNT {
        return Some((
            t(
                "chat.attach.too_many_files",
                &[("count", &MAX_CHAT_FILE_COUNT.to_string())],
            ),
            StatusCode::PAYLOAD_TOO_LARGE,
        ));
    }
    let mut total = 0usize;
    for file in files {
        let Some(decoded) = decode_strict_b64(&file.data) else {
            return Some((
                t("chat.attach.invalid_base64", &[("name", &file.name)]),
                StatusCode::BAD_REQUEST,
            ));
        };
        if decoded.is_empty() {
            return Some((
                t("chat.attach.empty_file", &[("name", &file.name)]),
                StatusCode::BAD_REQUEST,
            ));
        }
        if decoded.len() > MAX_CHAT_FILE_SIZE {
            return Some((
                t(
                    "chat.attach.file_too_large",
                    &[("name", &file.name), ("size_mb", "25")],
                ),
                StatusCode::PAYLOAD_TOO_LARGE,
            ));
        }
        total += decoded.len();
    }
    if total > MAX_CHAT_FILES_SIZE {
        return Some((
            t("chat.attach.total_too_large", &[("size_mb", "50")]),
            StatusCode::PAYLOAD_TOO_LARGE,
        ));
    }
    None
}

fn sanitize_filename(name: &str) -> String {
    let safe: String = name
        .chars()
        .filter(|c| *c != '/' && *c != '\\' && !c.is_control())
        .collect();
    let safe = safe.trim_start_matches('.');
    if safe.is_empty() {
        return "file".into();
    }
    const MAX: usize = 120;
    let chars: Vec<char> = safe.chars().collect();
    if chars.len() > MAX {
        let Some(dot) = chars.iter().rposition(|c| *c == '.') else {
            return chars[..MAX].iter().collect();
        };
        let stem: String = chars[..dot].iter().collect();
        let suffix: String = chars[dot + 1..].iter().collect();
        let ext = format!(".{suffix}");
        if ext.chars().count() < MAX {
            let keep = MAX - ext.chars().count();
            let prefix: String = stem.chars().take(keep).collect();
            return format!("{prefix}{ext}");
        }
        return chars[..MAX].iter().collect();
    }
    chars.into_iter().collect()
}

pub(super) fn save_images(
    root: &FsPath,
    anima: &str,
    images: &[ImageAttachment],
    clock: &Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>,
) -> Result<Vec<String>, String> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let dir = root.join("animas").join(anima).join("attachments");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ts = (clock)().format("%Y%m%d_%H%M%S").to_string();
    let mut paths = Vec::new();
    for (i, img) in images.iter().enumerate() {
        let ext = match img.media_type.as_str() {
            "image/jpeg" => "jpeg",
            "image/png" => "png",
            "image/gif" => "gif",
            "image/webp" => "webp",
            _ => "png",
        };
        let filename = format!("{ts}_{i}.{ext}");
        let bytes = decode_lenient_b64(&img.data).ok_or_else(|| "invalid base64".to_string())?;
        std::fs::write(dir.join(&filename), bytes).map_err(|e| e.to_string())?;
        paths.push(format!("attachments/{filename}"));
    }
    Ok(paths)
}

pub(super) fn save_files(
    root: &FsPath,
    anima: &str,
    files: &[FileAttachment],
    clock: &Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>,
) -> Result<Vec<SavedFile>, String> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let dir = root.join("animas").join(anima).join("attachments");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ts = (clock)().format("%Y%m%d_%H%M%S").to_string();
    let mut saved = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let content = decode_strict_b64(&file.data)
            .ok_or_else(|| t("chat.attach.invalid_base64", &[("name", &file.name)]))?;
        let safe_name = sanitize_filename(&file.name);
        let filename = format!("{ts}_{index}_{safe_name}");
        std::fs::write(dir.join(&filename), &content).map_err(|e| e.to_string())?;
        saved.push(SavedFile {
            name: safe_name,
            path: format!("attachments/{filename}"),
            size: content.len(),
            media_type: file.media_type.clone(),
        });
    }
    Ok(saved)
}

fn format_file_size(size: usize) -> String {
    if size >= 1024 * 1024 {
        let s = format!("{:.1}", size as f64 / (1024.0 * 1024.0));
        t("chat.attach.prompt_size_mb", &[("size", &s)])
    } else if size >= 1024 {
        let s = format!("{:.1}", size as f64 / 1024.0);
        t("chat.attach.prompt_size_kb", &[("size", &s)])
    } else {
        t(
            "chat.attach.prompt_size_bytes",
            &[("size", &size.to_string())],
        )
    }
}

pub(super) fn build_file_message(message: &str, files: &[SavedFile]) -> String {
    if files.is_empty() {
        return message.to_string();
    }
    let lines: Vec<String> = files
        .iter()
        .map(|f| {
            let media = if f.media_type.is_empty() {
                "application/octet-stream"
            } else {
                f.media_type.as_str()
            };
            let size = format_file_size(f.size);
            t(
                "chat.attach.prompt_item",
                &[
                    ("name", &f.name),
                    ("media_type", media),
                    ("size", &size),
                    ("path", &f.path),
                ],
            )
        })
        .collect();
    let header = t("chat.attach.prompt_header", &[]);
    let attachment_list = format!("{header}\n{}", lines.join("\n"));
    if !message.trim().is_empty() {
        format!("{message}\n\n{attachment_list}")
    } else {
        attachment_list
    }
}

fn parse_greet_json(bytes: &[u8]) -> Result<Option<Value>, Response> {
    if bytes.is_empty() {
        return Ok(None);
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(v) => Ok(Some(v)),
        Err(e) => {
            let mut ctx = Map::new();
            ctx.insert("error".into(), Value::String(e.to_string()));
            let mut err = Map::new();
            err.insert("type".into(), Value::String("json_invalid".into()));
            err.insert("loc".into(), loc(&["body"]));
            err.insert("msg".into(), Value::String("JSON decode error".into()));
            err.insert("input".into(), Value::Object(Map::new()));
            err.insert("ctx".into(), Value::Object(ctx));
            Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": [Value::Object(err)]})),
            )
                .into_response())
        }
    }
}

pub fn parse_greet_request_bytes(bytes: &[u8]) -> Result<String, Response> {
    let raw = parse_greet_json(bytes)?;
    let Some(raw) = raw else {
        return Ok("visit".to_string());
    };
    if raw.is_null() {
        return Ok("visit".to_string());
    }
    let Value::Object(body) = &raw else {
        let e = err_obj(
            "model_attributes_type",
            loc(&["body"]),
            "Input should be a valid dictionary or object to extract fields from",
            raw.clone(),
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [e]})),
        )
            .into_response());
    };
    let Some(mode) = body.get("mode") else {
        return Ok("visit".to_string());
    };
    if let Value::String(s) = mode
        && (s == "visit" || s == "first_meeting")
    {
        return Ok(s.clone());
    }
    let mut e = Map::new();
    e.insert("type".into(), Value::String("literal_error".into()));
    e.insert("loc".into(), loc(&["body", "mode"]));
    e.insert(
        "msg".into(),
        Value::String("Input should be 'visit' or 'first_meeting'".into()),
    );
    e.insert("input".into(), mode.clone());
    let mut ctx = Map::new();
    ctx.insert(
        "expected".into(),
        Value::String("'visit' or 'first_meeting'".into()),
    );
    e.insert("ctx".into(), Value::Object(ctx));
    Err((
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": [Value::Object(e)]})),
    )
        .into_response())
}

pub fn parse_compact_request_bytes(bytes: &[u8]) -> Result<String, Response> {
    if bytes.is_empty() {
        let mut e = Map::new();
        e.insert("type".into(), Value::String("missing".into()));
        e.insert("loc".into(), loc(&["body"]));
        e.insert("msg".into(), Value::String("Field required".into()));
        e.insert("input".into(), Value::Object(Map::new()));
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [Value::Object(e)]})),
        )
            .into_response());
    }
    let raw: Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            let mut ctx = Map::new();
            ctx.insert("error".into(), Value::String(e.to_string()));
            let mut err = Map::new();
            err.insert("type".into(), Value::String("json_invalid".into()));
            err.insert("loc".into(), loc(&["body"]));
            err.insert("msg".into(), Value::String("JSON decode error".into()));
            err.insert("input".into(), Value::Object(Map::new()));
            err.insert("ctx".into(), Value::Object(ctx));
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": [Value::Object(err)]})),
            )
                .into_response());
        }
    };
    let Value::Object(body) = &raw else {
        let e = err_obj(
            "model_attributes_type",
            loc(&["body"]),
            "Input should be a valid dictionary or object to extract fields from",
            raw.clone(),
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [e]})),
        )
            .into_response());
    };
    match body.get("thread_id") {
        None => Ok("default".to_string()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(v) => {
            let e = err_obj(
                "string_type",
                loc(&["body", "thread_id"]),
                "Input should be a valid string",
                v.clone(),
            );
            Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": [e]})),
            )
                .into_response())
        }
    }
}

#[derive(Debug, Clone)]
pub struct RewindRequest {
    pub thread_id: String,
    pub ts: String,
    pub text: String,
}

pub fn parse_rewind_request_bytes(bytes: &[u8]) -> Result<RewindRequest, Response> {
    if bytes.is_empty() {
        let mut e = Map::new();
        e.insert("type".into(), Value::String("missing".into()));
        e.insert("loc".into(), loc(&["body"]));
        e.insert("msg".into(), Value::String("Field required".into()));
        e.insert("input".into(), Value::Object(Map::new()));
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [Value::Object(e)]})),
        )
            .into_response());
    }
    let raw: Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            let mut ctx = Map::new();
            ctx.insert("error".into(), Value::String(e.to_string()));
            let mut err = Map::new();
            err.insert("type".into(), Value::String("json_invalid".into()));
            err.insert("loc".into(), loc(&["body"]));
            err.insert("msg".into(), Value::String("JSON decode error".into()));
            err.insert("input".into(), Value::Object(Map::new()));
            err.insert("ctx".into(), Value::Object(ctx));
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": [Value::Object(err)]})),
            )
                .into_response());
        }
    };
    let Value::Object(body) = &raw else {
        let e = err_obj(
            "model_attributes_type",
            loc(&["body"]),
            "Input should be a valid dictionary or object to extract fields from",
            raw.clone(),
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [e]})),
        )
            .into_response());
    };
    let mut errors = Vec::new();
    let thread_id = validate_string_field(body, "thread_id", false, Some("default"), &mut errors);
    let ts = validate_string_field(body, "ts", true, None, &mut errors);
    let text = validate_string_field(body, "text", true, None, &mut errors);
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": errors})),
        )
            .into_response());
    }
    Ok(RewindRequest {
        thread_id: thread_id.expect("default thread id"),
        ts: ts.expect("validated ts"),
        text: text.expect("validated text"),
    })
}
