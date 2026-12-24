//! Chat SSE producer and chunk/event helpers.
use super::*;

pub(super) struct SavedAttachments {
    pub(super) paths: Vec<String>,
    pub(super) files: Vec<SavedFile>,
}

/// The DATA root and the WebSocket hub the producer writes and emits to.
pub(super) struct ProducerEnv {
    pub(super) root: PathBuf,
    pub(super) events: EventHub,
}

pub(super) async fn run_producer(
    stream: Arc<ResponseStream>,
    registry: Arc<StreamRegistry>,
    backend: ChatBackend,
    env: ProducerEnv,
    name: String,
    body: ChatRequest,
    saved: SavedAttachments,
) {
    let events = env.events.clone();
    let mut thinking = Map::new();
    thinking.insert("name".into(), Value::String(name.clone()));
    thinking.insert("status".into(), Value::String("thinking".into()));
    thinking.insert("thread_id".into(), Value::String(body.thread_id.clone()));
    events.emit("anima.status", Value::Object(thinking));
    let final_name = name.clone();
    let final_thread = body.thread_id.clone();
    let final_registry = registry.clone();
    let final_events = events.clone();
    run_producer_inner(stream, registry, backend, env, name, body, saved).await;
    let status = if final_registry.count_active(&final_name) == 0 {
        "idle"
    } else {
        "streaming"
    };
    let mut m = Map::new();
    m.insert("name".into(), Value::String(final_name));
    m.insert("status".into(), Value::String(status.into()));
    m.insert("thread_id".into(), Value::String(final_thread));
    final_events.emit("anima.status", Value::Object(m));
}

fn emit_ws_side_effects(chunk: &Value, events: &EventHub, name: &str, thread_id: &str) {
    let Some(obj) = chunk.as_object() else {
        return;
    };
    let typ = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match typ {
        "bootstrap_start" | "bootstrap_complete" => {
            let status = if typ == "bootstrap_start" {
                "started"
            } else {
                "completed"
            };
            let mut m = Map::new();
            m.insert("name".into(), Value::String(name.to_string()));
            m.insert("status".into(), Value::String(status.into()));
            events.emit("anima.bootstrap", Value::Object(m));
        }
        "notification_sent" => {
            let data = obj
                .get("data")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            events.emit_notification(data);
        }
        "tool_start" | "tool_end" | "tool_detail" => {
            let mut m = Map::new();
            m.insert("name".into(), Value::String(name.to_string()));
            m.insert("event".into(), Value::String(typ.to_string()));
            m.insert(
                "tool_name".into(),
                obj.get("tool_name")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            m.insert(
                "tool_id".into(),
                obj.get("tool_id")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            m.insert("thread_id".into(), Value::String(thread_id.to_string()));
            if typ == "tool_detail" {
                m.insert(
                    "detail".into(),
                    obj.get("detail")
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new())),
                );
            } else if typ == "tool_end"
                && let Some(Value::Object(record)) = obj.get("record")
                && truthy(record.get("is_error"))
            {
                m.insert("is_error".into(), Value::Bool(true));
            }
            events.emit("anima.tool_activity", Value::Object(m));
        }
        _ => {}
    }
}

async fn run_producer_inner(
    stream: Arc<ResponseStream>,
    registry: Arc<StreamRegistry>,
    backend: ChatBackend,
    env: ProducerEnv,
    name: String,
    body: ChatRequest,
    saved: SavedAttachments,
) {
    let ProducerEnv { root, events } = env;
    let SavedAttachments {
        paths: saved_paths,
        files: saved_files,
    } = saved;
    let response_id = stream.response_id().to_string();
    let mut stream_done = false;
    let mut answered_text = String::new();
    let start_payload = {
        let mut m = Map::new();
        m.insert("response_id".into(), Value::String(response_id.clone()));
        if !saved_files.is_empty() {
            m.insert(
                "files".into(),
                Value::Array(saved_files.iter().map(SavedFile::to_value).collect()),
            );
        }
        Value::Object(m)
    };
    stream.add_event("stream_start", start_payload);

    let ipc_params = {
        let mut m = Map::new();
        m.insert(
            "message".into(),
            Value::String(build_file_message(&body.message, &saved_files)),
        );
        m.insert(
            "from_person".into(),
            Value::String(body.from_person.clone()),
        );
        m.insert("intent".into(), Value::String(body.intent.clone()));
        m.insert("stream".into(), Value::Bool(true));
        m.insert(
            "images".into(),
            Value::Array(
                body.images
                    .iter()
                    .map(|img| {
                        let mut im = Map::new();
                        im.insert("data".into(), Value::String(img.data.clone()));
                        im.insert("media_type".into(), Value::String(img.media_type.clone()));
                        Value::Object(im)
                    })
                    .collect(),
            ),
        );
        m.insert(
            "attachment_paths".into(),
            Value::Array(
                saved_paths
                    .iter()
                    .map(|p| Value::String(p.clone()))
                    .collect(),
            ),
        );
        m.insert("thread_id".into(), Value::String(body.thread_id.clone()));
        m.insert(
            "model".into(),
            body.model.clone().map(Value::String).unwrap_or(Value::Null),
        );
        if let Some(effort) = &body.effort {
            m.insert("effort".into(), Value::String(effort.clone()));
        }
        if !saved_files.is_empty() {
            m.insert(
                "display_message".into(),
                Value::String(body.message.clone()),
            );
            m.insert(
                "files".into(),
                Value::Array(saved_files.iter().map(SavedFile::to_value).collect()),
            );
        }
        Value::Object(m)
    };

    let timeout_secs = crate::rt::config::load_config(Some(root.as_path()))
        .map(|c| c.server.ipc_stream_timeout as f64)
        .unwrap_or(60.0)
        .max(0.0);
    let (tx, mut rx) = mpsc::channel::<IpcItem>(64);
    let backend_fut = backend(name.clone(), "process_message".to_string(), ipc_params, tx);
    let mut backend_task = Some(tokio::spawn(backend_fut));
    let mut deadline =
        tokio::time::Instant::now() + Duration::from_secs_f64(timeout_secs.max(120.0));
    let mut backend_error: Option<anyhow::Error> = None;
    let mut timed_out = false;
    loop {
        let recv = tokio::time::timeout_at(deadline, rx.recv()).await;
        if matches!(recv, Ok(Some(_))) {
            deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout_secs);
        }
        match recv {
            Ok(Some(IpcItem::Chunk(chunk))) => {
                if chunk.get("type").and_then(Value::as_str) == Some("keepalive") {
                    continue;
                }
                if let Value::String(raw) = &chunk {
                    stream.add_event("text_delta", json!({"text": raw}));
                    continue;
                }
                emit_ws_side_effects(&chunk, &events, &name, &body.thread_id);
                match chunk_to_event(&chunk) {
                    Ok(Some((evt, payload))) => {
                        let is_done = evt == "done";
                        stream.add_event(&evt, payload.clone());
                        if is_done {
                            answered_text = str_value(payload.get("summary"));
                            stream_done = true;
                        }
                    }
                    Ok(None) => {}
                    Err(ChunkError::Key) => {
                        let mut m = Map::new();
                        m.insert("code".into(), Value::String("ANIMA_NOT_FOUND".into()));
                        m.insert(
                            "message".into(),
                            Value::String(format!("Anima not found: {name}")),
                        );
                        stream.add_event("error", Value::Object(m));
                        registry.mark_complete(&response_id, false);
                        return;
                    }
                    Err(ChunkError::Other) => {
                        let mut m = Map::new();
                        m.insert("code".into(), Value::String("STREAM_ERROR".into()));
                        m.insert(
                            "message".into(),
                            Value::String("Internal server error".into()),
                        );
                        stream.add_event("error", Value::Object(m));
                        registry.mark_complete(&response_id, false);
                        return;
                    }
                }
            }
            Ok(Some(IpcItem::Done(result))) => {
                let (payload, clean) = done_payload(&result);
                stream.add_event("done", payload);
                answered_text = clean;
                stream_done = true;
                break;
            }
            Ok(Some(IpcItem::Error(err_val))) => {
                let msg = match err_val.get("message") {
                    Some(v) => py_str(v),
                    None => "Unknown error".to_string(),
                };
                backend_error = Some(anyhow::Error::new(ChatBackendError::Ipc(format!(
                    "Stream error: {msg}"
                ))));
                break;
            }
            Ok(None) => {
                if let Some(task) = backend_task.take() {
                    match task.await {
                        Ok(Ok(())) => break,
                        Ok(Err(e)) => {
                            backend_error = Some(e);
                            break;
                        }
                        Err(e) => {
                            backend_error =
                                Some(anyhow::Error::new(ChatBackendError::Other(e.to_string())));
                            break;
                        }
                    }
                }
                break;
            }
            Err(_) => {
                timed_out = true;
                break;
            }
        }
    }
    if let Some(task) = backend_task.take() {
        task.abort();
    }
    if timed_out {
        backend_error = Some(anyhow::Error::new(ChatBackendError::Timeout));
    }
    if let Some(err) = backend_error {
        let (code, message) = classify_backend_error(&err, &name)
            .unwrap_or_else(|| ("STREAM_ERROR", "Internal server error".to_string()));
        let mut m = Map::new();
        m.insert("code".into(), Value::String(code.into()));
        m.insert("message".into(), Value::String(message));
        stream.add_event("error", Value::Object(m));
        registry.mark_complete(&response_id, false);
        return;
    }
    if !stream_done {
        let mut m = Map::new();
        m.insert("code".into(), Value::String("STREAM_INCOMPLETE".into()));
        m.insert(
            "message".into(),
            Value::String(t("chat.stream_incomplete", &[])),
        );
        stream.add_event("error", Value::Object(m));
        registry.mark_complete(&response_id, false);
        return;
    }
    let _ = answered_text;
    registry.mark_complete(&response_id, true);
}

fn classify_backend_error(err: &anyhow::Error, name: &str) -> Option<(&'static str, String)> {
    match err.downcast_ref::<ChatBackendError>() {
        Some(ChatBackendError::Timeout) => Some(("IPC_TIMEOUT", t("chat.timeout", &[]))),
        Some(ChatBackendError::Runtime(msg)) => {
            if msg.contains("Process restarting") {
                Some(("ANIMA_RESTARTING", t("chat.anima_restarting", &[])))
            } else if msg.contains("Not connected") {
                Some(("ANIMA_UNAVAILABLE", t("chat.anima_unavailable", &[])))
            } else if msg.contains("Connection closed during stream") {
                Some(("CONNECTION_LOST", t("chat.connection_lost", &[])))
            } else if msg.contains("IPC protocol error") {
                Some(("IPC_PROTOCOL_ERROR", t("chat.communication_error", &[])))
            } else {
                Some(("STREAM_ERROR", t("chat.internal_error", &[])))
            }
        }
        Some(ChatBackendError::Ipc(msg)) => Some(("IPC_ERROR", msg.clone())),
        Some(ChatBackendError::AnimaNotFound) => {
            Some(("ANIMA_NOT_FOUND", format!("Anima not found: {name}")))
        }
        Some(ChatBackendError::Other(_)) | None => {
            let s = err.to_string();
            if let Some(rest) = s.strip_prefix("Stream error: ") {
                Some(("IPC_ERROR", format!("Stream error: {rest}")))
            } else if s.starts_with("Anima not found: ") {
                Some(("ANIMA_NOT_FOUND", s))
            } else if s.contains("Process restarting") {
                Some(("ANIMA_RESTARTING", t("chat.anima_restarting", &[])))
            } else if s.contains("Not connected") {
                Some(("ANIMA_UNAVAILABLE", t("chat.anima_unavailable", &[])))
            } else if s.contains("Connection closed during stream") {
                Some(("CONNECTION_LOST", t("chat.connection_lost", &[])))
            } else if s.contains("IPC protocol error") {
                Some(("IPC_PROTOCOL_ERROR", t("chat.communication_error", &[])))
            } else {
                Some(("STREAM_ERROR", "Internal server error".to_string()))
            }
        }
    }
}

fn value_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn str_value(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn done_payload(result: &Value) -> (Value, String) {
    let obj = result.as_object();
    let full_response = obj
        .and_then(|m| m.get("response"))
        .map(|v| value_text(Some(v)))
        .unwrap_or_default();
    let mut cycle = obj
        .and_then(|m| m.get("cycle_result"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let interrupted = cycle.get("stop_kind").and_then(Value::as_str) == Some("interrupted");
    let summary = cycle
        .get("summary")
        .map(|v| value_text(Some(v)))
        .unwrap_or(full_response);
    let (clean, emotion) = extract_emotion(&summary);
    cycle.insert("summary".into(), Value::String(clean.clone()));
    cycle.insert("emotion".into(), Value::String(emotion));
    if interrupted {
        cycle.insert("interrupted".into(), Value::Bool(true));
    }
    (Value::Object(cycle), clean)
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub(super) fn slice_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn py_repr_string(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if c == quote => {
                out.push('\\');
                out.push(c);
            }
            _ if c.is_control() => {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else {
                    out.push_str(&format!("\\u{code:04x}"));
                }
            }
            _ => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub(super) fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => (if *b { "True" } else { "False" }).into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, val)| format!("{}: {}", py_repr_string(k), py_repr_value(val)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn py_repr_value(v: &Value) -> String {
    match v {
        Value::String(s) => py_repr_string(s),
        other => py_str(other),
    }
}

fn generic_skip(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

fn or_empty(v: Option<&Value>) -> String {
    match v {
        Some(val) if truthy(Some(val)) => py_str(val),
        _ => String::new(),
    }
}

fn summarize_tool_args(tool_name: &str, args: &Map<String, Value>) -> String {
    let known = match tool_name {
        "Bash" | "execute_command" => slice_chars(&or_empty(args.get("command")), 120),
        "Read" | "read_file" | "Write" | "Edit" | "write_file" | "edit_file" => {
            if truthy(args.get("file_path")) {
                py_str(args.get("file_path").unwrap())
            } else if truthy(args.get("path")) {
                py_str(args.get("path").unwrap())
            } else {
                String::new()
            }
        }
        "Grep" | "search_files" => {
            let pattern = args.get("pattern").map(py_str).unwrap_or_default();
            let path = args.get("path").map(py_str).unwrap_or_else(|| ".".into());
            format!("{pattern} in {path}")
        }
        "Glob" | "glob_files" => {
            if truthy(args.get("pattern")) {
                py_str(args.get("pattern").unwrap())
            } else if truthy(args.get("glob_pattern")) {
                py_str(args.get("glob_pattern").unwrap())
            } else {
                String::new()
            }
        }
        "Task" | "Agent" => slice_chars(&or_empty(args.get("description")), 80),
        "send_message" => {
            let to = args.get("to").map(py_str).unwrap_or_default();
            format!("→ {to}")
        }
        "delegate_task" => {
            let name = args.get("name").map(py_str).unwrap_or_default();
            let raw = if truthy(args.get("summary")) {
                py_str(args.get("summary").unwrap())
            } else {
                args.get("instruction").map(py_str).unwrap_or_default()
            };
            format!("→ {name}: {}", slice_chars(&raw, 60))
        }
        "web_search" | "x_search" => slice_chars(&or_empty(args.get("query")), 80),
        "create_skill" => or_empty(args.get("skill_name")),
        "promote_procedure_to_skill" => {
            if truthy(args.get("skill_name")) {
                py_str(args.get("skill_name").unwrap())
            } else if truthy(args.get("path")) {
                py_str(args.get("path").unwrap())
            } else {
                String::new()
            }
        }
        "save_memory" => {
            if truthy(args.get("category")) {
                py_str(args.get("category").unwrap())
            } else {
                return generic_summary(args);
            }
        }
        "read_channel" | "post_channel" => {
            format!("#{}", args.get("channel").map(py_str).unwrap_or_default())
        }
        "manage_channel" => format!(
            "{} #{}",
            args.get("action").map(py_str).unwrap_or_default(),
            args.get("channel").map(py_str).unwrap_or_default()
        ),
        _ => return generic_summary(args),
    };
    if known.is_empty() {
        generic_summary(args)
    } else {
        known
    }
}

fn generic_summary(args: &Map<String, Value>) -> String {
    let mut parts = Vec::new();
    for (key, value) in args {
        if generic_skip(value) {
            continue;
        }
        let text = py_str(value)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let text = if text.chars().count() > 60 {
            format!("{}…", slice_chars(&text, 60))
        } else {
            text
        };
        parts.push(format!("{key}={text}"));
    }
    slice_chars(&parts.join(", "), 120)
}

pub(super) fn extract_emotion(text: &str) -> (String, String) {
    if text.is_empty() {
        return (String::new(), "neutral".to_string());
    }
    let pat = regex::Regex::new(r"(?s)<!--\s*emotion:\s*(\{.*?\})\s*(?:-->)?");
    let Ok(pat) = pat else {
        return (text.to_string(), "neutral".to_string());
    };
    let Some(caps) = pat.captures(text) else {
        return (text.to_string(), "neutral".to_string());
    };
    let raw = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let mut parsed_emotion: Option<Value> = None;
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
        parsed_emotion = obj.get("emotion").cloned();
    }
    let mut candidate = if truthy(parsed_emotion.as_ref()) {
        parsed_emotion.take()
    } else {
        None
    };
    if candidate.is_none() {
        let fallback = regex::Regex::new(r#""emotion"\s*:\s*"([^"]+)""#);
        if let Ok(fb) = fallback
            && let Some(c) = fb.captures(raw).and_then(|c| c.get(1))
        {
            candidate = Some(Value::String(c.as_str().to_string()));
        }
    }
    let emotion = match candidate {
        Some(Value::String(s)) if is_valid_emotion(&s) => s,
        _ => "neutral".to_string(),
    };
    let clean = pat.replace_all(text, "").trim_end().to_string();
    (clean, emotion)
}

fn is_valid_emotion(e: &str) -> bool {
    matches!(
        e,
        "neutral" | "smile" | "laugh" | "troubled" | "surprised" | "thinking" | "embarrassed"
    )
}

fn strip_thinking_tags(text: &str) -> (String, String) {
    let tag = regex::Regex::new(r"(?s)^(.*?)</think>\s*").unwrap();
    let close = regex::Regex::new(r"</think>\s*").unwrap();
    if let Some(caps) = tag.captures(text) {
        let full = caps.get(0).unwrap();
        let mut inner = caps.get(1).map(|g| g.as_str()).unwrap_or("");
        let stripped = inner.trim_start();
        if let Some(rest) = stripped.strip_prefix("<think>") {
            inner = rest;
        }
        let response = close.replace_all(&text[full.end()..], "");
        return (inner.to_string(), response.to_string());
    }
    (String::new(), text.to_string())
}

fn resolve_streamed_leaked_thinking(full_text: &str) -> (String, String) {
    let (leaked, clean) = strip_thinking_tags(full_text);
    if !leaked.is_empty() && !full_text.contains("<think>") {
        let close = regex::Regex::new(r"</think>\s*").unwrap();
        return (String::new(), close.replace_all(full_text, "").to_string());
    }
    (leaked, clean)
}

#[derive(Debug)]
enum ChunkError {
    Key,
    Other,
}

fn req_value<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a Value, ChunkError> {
    obj.get(key).ok_or(ChunkError::Key)
}

fn chunk_to_event(chunk: &Value) -> Result<Option<(String, Value)>, ChunkError> {
    let obj = chunk.as_object().ok_or(ChunkError::Other)?;
    let typ = obj.get("type").and_then(Value::as_str).unwrap_or("unknown");
    match typ {
        "text_delta" => {
            let mut m = Map::new();
            m.insert("text".into(), req_value(obj, "text")?.clone());
            Ok(Some(("text_delta".into(), Value::Object(m))))
        }
        "tool_start" => {
            let raw_name = req_value(obj, "tool_name")?.clone();
            let raw_id = req_value(obj, "tool_id")?.clone();
            let tool_name = raw_name.as_str().unwrap_or("").to_string();
            let mut m = Map::new();
            m.insert("tool_name".into(), raw_name);
            m.insert("tool_id".into(), raw_id);
            if let Some(Value::Object(raw_input)) = obj.get("input")
                && !raw_input.is_empty()
            {
                let summary = summarize_tool_args(&tool_name, raw_input);
                if !summary.is_empty() {
                    m.insert(
                        "input_summary".into(),
                        Value::String(slice_chars(&summary, 200)),
                    );
                }
            }
            Ok(Some(("tool_start".into(), Value::Object(m))))
        }
        "tool_detail" => {
            let mut m = Map::new();
            m.insert(
                "tool_id".into(),
                obj.get("tool_id")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            m.insert(
                "tool_name".into(),
                obj.get("tool_name")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            m.insert(
                "detail".into(),
                obj.get("detail")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            Ok(Some(("tool_detail".into(), Value::Object(m))))
        }
        "tool_end" => {
            let mut m = Map::new();
            m.insert("tool_id".into(), req_value(obj, "tool_id")?.clone());
            m.insert(
                "tool_name".into(),
                obj.get("tool_name")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            if let Some(Value::Object(rec)) = obj.get("record") {
                if truthy(rec.get("result_summary")) {
                    m.insert(
                        "result_summary".into(),
                        Value::String(slice_chars(&value_text(rec.get("result_summary")), 200)),
                    );
                }
                if truthy(rec.get("input_summary")) {
                    m.insert(
                        "input_summary".into(),
                        Value::String(slice_chars(&value_text(rec.get("input_summary")), 200)),
                    );
                }
                if truthy(rec.get("is_error")) {
                    m.insert("is_error".into(), Value::Bool(true));
                }
            }
            Ok(Some(("tool_end".into(), Value::Object(m))))
        }
        "chain_start" => {
            let mut m = Map::new();
            m.insert("chain".into(), req_value(obj, "chain")?.clone());
            Ok(Some(("chain_start".into(), Value::Object(m))))
        }
        "bootstrap_start" | "bootstrap_complete" => {
            let status = if typ == "bootstrap_start" {
                "started"
            } else {
                "completed"
            };
            let mut m = Map::new();
            m.insert("status".into(), Value::String(status.into()));
            Ok(Some(("bootstrap".into(), Value::Object(m))))
        }
        "bootstrap_busy" => {
            let mut m = Map::new();
            m.insert("status".into(), Value::String("busy".into()));
            let msg = obj
                .get("message")
                .cloned()
                .unwrap_or_else(|| Value::String(t("chat.bootstrap_busy", &[])));
            m.insert("message".into(), msg);
            Ok(Some(("bootstrap".into(), Value::Object(m))))
        }
        "slot_wait" => Ok(Some((
            "slot_wait".into(),
            json!({"waiting": obj.get("waiting").and_then(Value::as_bool).unwrap_or(false)}),
        ))),
        "compression_start" | "compression_end" => {
            Ok(Some((typ.into(), Value::Object(Map::new()))))
        }
        "heartbeat_relay_start" => {
            let mut m = Map::new();
            let msg = obj
                .get("message")
                .cloned()
                .unwrap_or_else(|| Value::String(t("chat.heartbeat_processing", &[])));
            m.insert("message".into(), msg);
            Ok(Some(("heartbeat_relay_start".into(), Value::Object(m))))
        }
        "heartbeat_relay" => {
            let mut m = Map::new();
            m.insert(
                "text".into(),
                obj.get("text")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            Ok(Some(("heartbeat_relay".into(), Value::Object(m))))
        }
        "heartbeat_relay_done" => Ok(Some((
            "heartbeat_relay_done".into(),
            Value::Object(Map::new()),
        ))),
        "thinking_start" | "thinking_end" => Ok(Some((typ.into(), Value::Object(Map::new())))),
        "thinking_delta" => {
            let mut m = Map::new();
            m.insert(
                "text".into(),
                obj.get("text")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            Ok(Some(("thinking_delta".into(), Value::Object(m))))
        }
        "context_update" => {
            let mut m = Map::new();
            for key in [
                "context_usage_ratio",
                "input_tokens",
                "context_window",
                "threshold",
            ] {
                m.insert(key.into(), obj.get(key).cloned().unwrap_or(Value::from(0)));
            }
            Ok(Some(("context_update".into(), Value::Object(m))))
        }
        "cycle_done" => {
            let mut cycle = match obj.get("cycle_result") {
                None => Map::new(),
                Some(Value::Object(m)) => m.clone(),
                Some(_) => return Err(ChunkError::Other),
            };
            let interrupted =
                cycle.get("stop_kind").and_then(Value::as_str) == Some("interrupted");
            let response_text = value_text(cycle.get("summary"));
            let (clean_text, emotion) = extract_emotion(&response_text);
            let (leaked, clean_text) = resolve_streamed_leaked_thinking(&clean_text);
            let removed = cycle.remove("thinking_text");
            let mut thinking_raw = if truthy(removed.as_ref()) {
                value_text(removed.as_ref())
            } else {
                String::new()
            };
            if !leaked.is_empty() && thinking_raw.is_empty() {
                thinking_raw = leaked;
            }
            cycle.insert("summary".into(), Value::String(clean_text));
            cycle.insert("emotion".into(), Value::String(emotion));
            cycle.remove("tool_call_records");
            cycle.insert(
                "thinking_summary".into(),
                if thinking_raw.is_empty() {
                    Value::Null
                } else {
                    Value::String(slice_chars(&thinking_raw, 5000))
                },
            );
            if interrupted {
                cycle.insert("interrupted".into(), Value::Bool(true));
            }
            Ok(Some(("done".into(), Value::Object(cycle))))
        }
        "error" => {
            let mut m = Map::new();
            m.insert(
                "message".into(),
                obj.get("message")
                    .cloned()
                    .unwrap_or_else(|| Value::String("Unknown error".into())),
            );
            if let Some(c) = obj.get("code") {
                m.insert("code".into(), c.clone());
            }
            Ok(Some(("error".into(), Value::Object(m))))
        }
        "steered" => {
            let mut m = Map::new();
            m.insert(
                "message".into(),
                obj.get("message")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            m.insert(
                "ts".into(),
                obj.get("ts")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            Ok(Some(("steered".into(), Value::Object(m))))
        }
        "steer_read" => {
            let mut m = Map::new();
            m.insert(
                "ts".into(),
                obj.get("ts")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            Ok(Some(("steer_read".into(), Value::Object(m))))
        }
        "steer_lost" => {
            let mut m = Map::new();
            m.insert(
                "ts".into(),
                obj.get("ts")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            m.insert(
                "message".into(),
                obj.get("message")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            Ok(Some(("steer_lost".into(), Value::Object(m))))
        }
        "notification_sent" => Ok(None),
        _ => Ok(None),
    }
}
