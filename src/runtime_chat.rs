//! CY5a-2c: the runtime-mode `ChatBackend`. v1 path: `core/runtime/runner.py` 738-760
//! (`process_message` with `stream` → `StreamingIPCHandler.handle_stream`),
//! `core/runtime/streaming_handler.py` 86-360 (params, chunk relay, terminal `done`, errors),
//! `compact_session` (`runner.py` 1025-1060), and v1's unknown-method answer.
//!
//! CY5a-2d: `display_message`/`files`, `greet`, bootstrap chunks,
//! image input, Mode S bootstrap/compression injection, and bootstrap state sync.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::rt::config::load_model_config_in;
use crate::rt::memory::conversation::HelperLlm;
use crate::rt::memory::conversation::memory::ConversationMemory;
use crate::rt::runtime::chat::{
    AnimaChat, ChatContext, ChatDepsFn, ChatMessage, ChatSender, process_greet_with,
    process_message_stream_with,
};
use crate::rt::runtime::cycle::CycleDeps;
use crate::rt::runtime::supervisor::handle::RuntimeHandle;
use crate::web_chat::{ChatBackend, ChatBackendError, IpcItem};

pub(crate) fn backend(handle: RuntimeHandle, deps: Option<ChatDepsFn>) -> ChatBackend {
    Arc::new(move |name, method, params, out| {
        let handle = handle.clone();
        let deps = deps.clone();
        Box::pin(async move {
            let Some(anima) = handle.anima(&name) else {
                return Err(ChatBackendError::AnimaNotFound.into());
            };
            match method.as_str() {
                "process_message" => {
                    let deps = deps
                        .map(|make| make())
                        .unwrap_or_else(CycleDeps::production);
                    let ctx = ChatContext::from_lane_ctx(&anima.ctx);
                    if crate::web_channels::py_truthy(params.get("stream")) {
                        handle_stream(&anima.chat, &ctx, message_from_params(&params), out, deps)
                            .await;
                    } else {
                        handle_sync(
                            &anima.chat,
                            &ctx,
                            sync_message_from_params(&params),
                            out,
                            deps,
                        )
                        .await;
                    }
                    Ok(())
                }
                "steer" => {
                    let msg = message_from_params(&params);
                    let result = anima.chat.steer_message(&msg).await;
                    let _ = out.send(IpcItem::Done(result)).await;
                    Ok(())
                }
                "greet" => {
                    let deps = deps
                        .map(|make| make())
                        .unwrap_or_else(CycleDeps::production);
                    let ctx = ChatContext::from_lane_ctx(&anima.ctx);
                    let mode = params
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("visit");
                    let user_name = params
                        .get("user_name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let user_id = params.get("user_id").and_then(Value::as_str).unwrap_or("");
                    let result =
                        process_greet_with(&anima.chat, &ctx, mode, user_name, user_id, deps).await;
                    let item = match result {
                        Ok(value) => IpcItem::Done(value),
                        Err(err) => IpcItem::Error(json!({
                            "code": "EXECUTION_ERROR",
                            "message": err.to_string(),
                        })),
                    };
                    let _ = out.send(item).await;
                    Ok(())
                }
                "compact_session" => {
                    let ctx = ChatContext::from_lane_ctx(&anima.ctx);
                    let thread_id = match v1_thread_id(params.get("thread_id")) {
                        Ok(thread_id) => thread_id,
                        Err(message) => {
                            // v1 `_handle_request`: any other exception is EXECUTION_ERROR.
                            let _ = out
                                .send(IpcItem::Error(json!({
                                    "code": "EXECUTION_ERROR",
                                    "message": message,
                                })))
                                .await;
                            return Ok(());
                        }
                    };
                    let thread_id = thread_id.as_str();
                    let (mode, ok) = anima.chat.compact_session(&ctx, thread_id).await;
                    let _ = out
                        .send(IpcItem::Done(json!({
                            "status": if ok { "ok" } else { "skipped" },
                            "thread_id": thread_id,
                            "mode": mode,
                        })))
                        .await;
                    Ok(())
                }
                "rewind" => {
                    let ctx = ChatContext::from_lane_ctx(&anima.ctx);
                    let thread_id = match v1_thread_id(params.get("thread_id")) {
                        Ok(thread_id) => thread_id,
                        Err(message) => {
                            let _ = out
                                .send(IpcItem::Error(json!({
                                    "code": "EXECUTION_ERROR",
                                    "message": message,
                                })))
                                .await;
                            return Ok(());
                        }
                    };
                    let (Some(ts), Some(text)) = (
                        params.get("ts").and_then(Value::as_str),
                        params.get("text").and_then(Value::as_str),
                    ) else {
                        let _ = out
                            .send(IpcItem::Error(json!({
                                "code": "EXECUTION_ERROR",
                                "message": "rewind requires string ts and text",
                            })))
                            .await;
                        return Ok(());
                    };
                    let item = match anima.chat.rewind(&ctx, &thread_id, ts, text).await {
                        Ok(result) => IpcItem::Done(result),
                        Err(err) => IpcItem::Error(json!({
                            "code": "EXECUTION_ERROR",
                            "message": err.to_string(),
                        })),
                    };
                    let _ = out.send(item).await;
                    Ok(())
                }
                "append_conversation_turns" => {
                    match append_conversation_turns_sync(
                        &anima.ctx.anima,
                        &anima.ctx.anima_dir,
                        &anima.ctx.data_dir,
                        &params,
                    ) {
                        Ok(result) => {
                            let _ = out.send(IpcItem::Done(result)).await;
                        }
                        Err(message) => {
                            let _ = out
                                .send(IpcItem::Error(json!({
                                    "code": "EXECUTION_ERROR",
                                    "message": message,
                                })))
                                .await;
                        }
                    }
                    Ok(())
                }
                other => {
                    let _ = out
                        .send(IpcItem::Error(json!({
                            "code": "UNKNOWN_METHOD",
                            "message": format!("Unknown method: {other}"),
                        })))
                        .await;
                    Ok(())
                }
            }
        })
    })
}

/// v1 `_handle_append_conversation_turns` (`core/runtime/runner.py` 854-875).
pub(crate) fn append_conversation_turns_sync(
    anima_name: &str,
    anima_dir: &std::path::Path,
    data_dir: &std::path::Path,
    params: &Value,
) -> Result<Value, String> {
    let require_turns = "append_conversation_turns requires a thread_id and one or two turns";
    let thread_id_value = params
        .get("thread_id")
        .cloned()
        .unwrap_or_else(|| Value::String("default".to_string()));
    let Some(thread_id_text) = thread_id_value.as_str() else {
        return Err(require_turns.to_string());
    };
    let turns = params.get("turns").and_then(Value::as_array);
    if turns.is_none() || !(1..=2).contains(&turns.map(Vec::len).unwrap_or(0)) {
        return Err(require_turns.to_string());
    }
    let turns = turns.expect("checked");
    // v1 `DigitalAnima._validate_thread_id`: the pattern only, on the string as given (no strip
    // and no "default" for an empty one, unlike `process_message`).
    let thread_id = thread_id_text.to_string();
    anima_thread_id_pattern_check(&thread_id)?;
    let mut parsed = Vec::with_capacity(turns.len());
    for turn in turns {
        let Some(object) = turn.as_object() else {
            return Err("conversation turn requires string role and content".to_string());
        };
        let Some(role) = object.get("role").and_then(Value::as_str) else {
            return Err("conversation turn requires string role and content".to_string());
        };
        let Some(content) = object.get("content").and_then(Value::as_str) else {
            return Err("conversation turn requires string role and content".to_string());
        };
        parsed.push((role.to_string(), content.to_string()));
    }
    let model_config =
        load_model_config_in(data_dir, anima_dir).map_err(|error| error.to_string())?;
    let helper: HelperLlm =
        Arc::new(|_| Box::pin(async { Ok::<String, anyhow::Error>(String::new()) }));
    let conversation = ConversationMemory::new(anima_dir, model_config, &thread_id, helper)
        .with_data_dir(data_dir);
    conversation.load();
    for (role, content) in parsed {
        conversation.append_turn(&role, &content, None, None);
    }
    conversation.save().map_err(|error| error.to_string())?;
    Ok(json!({"status": "saved", "anima": anima_name}))
}

/// v1 `DigitalAnima._THREAD_ID_PATTERN.match(thread_id)` (`core/anima/digital_anima.py` 78-87):
/// `^[a-zA-Z0-9_-]{1,36}$`, where Python's `$` also matches before one final newline.
pub(crate) fn anima_thread_id_pattern_check(thread_id: &str) -> Result<(), String> {
    let body = thread_id.strip_suffix('\n').unwrap_or(thread_id);
    let valid = (1..=36).contains(&body.chars().count())
        && body
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "Invalid thread_id: {}. Must be 1-36 alphanumeric, underscore, or hyphen characters.",
            crate::web_channels::py_repr(thread_id)
        ))
    }
}

/// v1 `validate_thread_id(params.get("thread_id", "default"))` (`core/skills/activation_state.py`
/// 21-28): `str(thread_id or "default").strip() or "default"`, then `^[a-zA-Z0-9_-]{1,36}$`.
/// For a JSON value that is not a string, Python `str()` is its `repr()`.
pub(crate) fn v1_thread_id(raw: Option<&Value>) -> Result<String, String> {
    let falsy = match raw {
        None | Some(Value::Null) | Some(Value::Bool(false)) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Number(number)) => number.as_f64() == Some(0.0),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::Object(map)) => map.is_empty(),
        Some(Value::Bool(true)) => false,
    };
    let text = match raw {
        _ if falsy => "default".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => crate::rt::internal_api::validation::py_repr(other),
        None => "default".to_string(),
    };
    let stripped = crate::auth::py_strip(&text);
    let value = if stripped.is_empty() {
        "default"
    } else {
        stripped
    };
    let valid = (1..=36).contains(&value.chars().count())
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
    if valid {
        Ok(value.to_string())
    } else {
        Err(format!(
            "Invalid thread_id: {}. Must be 1-36 alphanumeric, underscore, or hyphen characters.",
            crate::web_channels::py_repr(value)
        ))
    }
}

fn effort_from_params(params: &Value) -> Option<String> {
    params
        .get("effort")
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty())
        .map(String::from)
}

/// v1 `handle_stream` param defaults (`streaming_handler.py` 136-152).
fn message_from_params(params: &Value) -> ChatMessage {
    let text = |key: &str, default: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or(default)
            .to_string()
    };
    ChatMessage {
        content: text("message", ""),
        display_message: params
            .get("display_message")
            .and_then(Value::as_str)
            .map(String::from),
        from_person: text("from_person", "human"),
        images: params
            .get("images")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        attachment_paths: params
            .get("attachment_paths")
            .and_then(Value::as_array)
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(|path| path.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        files: params
            .get("files")
            .and_then(Value::as_array)
            .filter(|files| !files.is_empty())
            .cloned()
            .unwrap_or_default(),
        intent: text("intent", ""),
        thread_id: text("thread_id", "default"),
        source: text("source", ""),
        voice_mode: params.get("voice_mode") == Some(&Value::Bool(true)),
        model: params
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
            .map(String::from),
        effort: effort_from_params(params),
        sender: ChatSender::Human,
    }
}

/// v1 `execute_chat_contract`'s blocking branch (`task_runner.py` 321-350) coerces its
/// parameters with `str(value or default)` rather than using the raw streaming values.
fn sync_message_from_params(params: &Value) -> ChatMessage {
    let truthy_str = |key: &str, default: &str| -> String {
        match params.get(key) {
            Some(value) if crate::web_channels::py_truthy(Some(value)) => {
                crate::rt::prompt_inputs::fsutil::py_str(value)
            }
            _ => default.to_string(),
        }
    };
    ChatMessage {
        content: truthy_str("message", ""),
        display_message: params
            .get("display_message")
            .filter(|value| !value.is_null())
            .map(crate::rt::prompt_inputs::fsutil::py_str),
        from_person: truthy_str("from_person", "human"),
        images: params
            .get("images")
            .filter(|value| crate::web_channels::py_truthy(Some(value)))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        attachment_paths: params
            .get("attachment_paths")
            .filter(|value| crate::web_channels::py_truthy(Some(value)))
            .and_then(Value::as_array)
            .map(|paths| {
                paths
                    .iter()
                    .map(crate::rt::prompt_inputs::fsutil::py_str)
                    .collect()
            })
            .unwrap_or_default(),
        files: params
            .get("files")
            .filter(|value| crate::web_channels::py_truthy(Some(value)))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        intent: truthy_str("intent", ""),
        thread_id: truthy_str("thread_id", "default"),
        source: truthy_str("source", ""),
        voice_mode: params.get("voice_mode") == Some(&Value::Bool(true)),
        model: params
            .get("model")
            .filter(|value| crate::web_channels::py_truthy(Some(value)))
            .map(crate::rt::prompt_inputs::fsutil::py_str),
        effort: effort_from_params(params),
        sender: ChatSender::Human,
    }
}

/// v1 non-streaming chat contract (`core/runtime/task_runner.py` 290-350): the result is the
/// full `cycle_result` plus images/files/notifications drained after the run.
async fn handle_sync(
    chat: &AnimaChat,
    ctx: &ChatContext,
    msg: ChatMessage,
    out: mpsc::Sender<IpcItem>,
    deps: CycleDeps,
) {
    let item = match crate::rt::runtime::chat::process_message_with_deps(chat, ctx, msg, deps).await
    {
        Ok(cycle_result) => {
            let response = cycle_result.get("summary").cloned().unwrap_or(json!(""));
            let images = cycle_result
                .get("images")
                .filter(|value| crate::web_channels::py_truthy(Some(value)))
                .cloned()
                .unwrap_or_else(|| json!([]));
            let files = cycle_result
                .get("files")
                .filter(|value| crate::web_channels::py_truthy(Some(value)))
                .cloned()
                .unwrap_or_else(|| json!([]));
            let notifications: Vec<Value> =
                crate::rt::memory::conversation::prompt::consume_chat_notifications(
                    &ctx.spec.anima_dir,
                )
                .into_iter()
                .map(Value::String)
                .collect();
            IpcItem::Done(json!({
                "response": response,
                "cycle_result": cycle_result,
                "images": images,
                "files": files,
                "replied_to": [],
                "notifications": notifications,
            }))
        }
        Err(err) => IpcItem::Error(json!({
            "code": "EXECUTION_ERROR",
            "message": err.to_string(),
        })),
    };
    let _ = out.send(item).await;
}

/// v1 `_stream_producer` (`streaming_handler.py` 170-360): every chunk but `cycle_done` is
/// relayed; `cycle_done` becomes the terminal `done` result after the run finished; a run
/// that ends without it answers `{"response", "replied_to"}`; a failed run answers
/// `STREAM_ERROR`.
async fn handle_stream(
    chat: &AnimaChat,
    ctx: &ChatContext,
    msg: ChatMessage,
    out: mpsc::Sender<IpcItem>,
    deps: CycleDeps,
) {
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    let run = process_message_stream_with(chat, ctx, msg, tx, deps, false);
    let relay = async {
        let mut full_response = String::new();
        let mut terminal = None;
        while let Some(chunk) = rx.recv().await {
            match chunk
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
            {
                "text_delta" => {
                    full_response.push_str(chunk.get("text").and_then(Value::as_str).unwrap_or(""));
                    let _ = out.send(IpcItem::Chunk(chunk)).await;
                }
                "cycle_done" => {
                    let cycle_result = chunk
                        .get("cycle_result")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let response = cycle_result
                        .get("summary")
                        .cloned()
                        .unwrap_or_else(|| json!(full_response));
                    terminal = Some(json!({
                        "response": response,
                        "replied_to": [],
                        "cycle_result": cycle_result,
                    }));
                }
                _ => {
                    let _ = out.send(IpcItem::Chunk(chunk)).await;
                }
            }
        }
        (full_response, terminal)
    };
    let (result, (full_response, terminal)) = tokio::join!(run, relay);
    let item = match result {
        Err(err) => IpcItem::Error(json!({"code": "STREAM_ERROR", "message": err.to_string()})),
        Ok(()) => IpcItem::Done(
            terminal.unwrap_or_else(|| json!({"response": full_response, "replied_to": []})),
        ),
    };
    let _ = out.send(item).await;
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use std::fs;

    use super::{anima_thread_id_pattern_check, append_conversation_turns_sync, v1_thread_id};

    /// Expected values from v1 `validate_thread_id` (run on the v1 tree, 2026-12-21).

    #[test]
    fn append_conversation_turns_validates_and_saves_v1_shape() {
        let tmp = tempfile::TempDir::new().unwrap();
        let data_dir = tmp.path();
        let anima_dir = data_dir.join("animas").join("aoi");
        let require = "append_conversation_turns requires a thread_id and one or two turns";
        let turn_error = "conversation turn requires string role and content";

        assert_eq!(
            append_conversation_turns_sync("aoi", &anima_dir, data_dir, &json!({"turns": []})),
            Err(require.to_string())
        );
        assert_eq!(
            append_conversation_turns_sync(
                "aoi",
                &anima_dir,
                data_dir,
                &json!({"thread_id": null, "turns": [{"role": "human", "content": "hi"}]})
            ),
            Err(require.to_string())
        );
        assert_eq!(
            append_conversation_turns_sync(
                "aoi",
                &anima_dir,
                data_dir,
                &json!({"thread_id": "a/b", "turns": [{"role": "human", "content": "hi"}]})
            ),
            Err(
                "Invalid thread_id: 'a/b'. Must be 1-36 alphanumeric, underscore, or hyphen characters."
                    .to_string()
            )
        );
        // Unlike process_message: no strip and no "default" for an empty id.
        for (raw, shown) in [("", "''"), (" abc", "' abc'"), ("abc ", "'abc '")] {
            assert_eq!(
                append_conversation_turns_sync(
                    "aoi",
                    &anima_dir,
                    data_dir,
                    &json!({"thread_id": raw, "turns": [{"role": "human", "content": "hi"}]})
                ),
                Err(format!(
                    "Invalid thread_id: {shown}. Must be 1-36 alphanumeric, underscore, or hyphen characters."
                ))
            );
        }
        assert!(anima_thread_id_pattern_check("abc\n").is_ok());
        assert!(anima_thread_id_pattern_check(&"a".repeat(36)).is_ok());
        assert!(anima_thread_id_pattern_check(&"a".repeat(37)).is_err());
        assert!(anima_thread_id_pattern_check("abc\n\n").is_err());
        assert_eq!(
            append_conversation_turns_sync(
                "aoi",
                &anima_dir,
                data_dir,
                &json!({"thread_id": "abc", "turns": [
                    {"role": "human", "content": "a"},
                    {"role": "assistant", "content": "b"},
                    {"role": "human", "content": "c"}
                ]})
            ),
            Err(require.to_string())
        );
        assert_eq!(
            append_conversation_turns_sync(
                "aoi",
                &anima_dir,
                data_dir,
                &json!({"thread_id": "abc", "turns": [{"role": "human"}]})
            ),
            Err(turn_error.to_string())
        );

        let result = append_conversation_turns_sync(
            "aoi",
            &anima_dir,
            data_dir,
            &json!({"thread_id": "abc", "turns": [
                {"role": "human", "content": "こんにちは"},
                {"role": "assistant", "content": "やあ"}
            ]}),
        )
        .unwrap();
        assert_eq!(result, json!({"status": "saved", "anima": "aoi"}));
        let saved_path = anima_dir.join("state/conversations/abc.json");
        let saved: Value = serde_json::from_str(&fs::read_to_string(saved_path).unwrap()).unwrap();
        assert_eq!(saved["turns"][0]["role"], "human");
        assert_eq!(saved["turns"][0]["content"], "こんにちは");
        assert_eq!(saved["turns"][1]["role"], "assistant");
        assert_eq!(saved["turns"][1]["content"], "やあ");
    }

    #[test]
    fn compact_thread_id_follows_v1_validate_thread_id() {
        let message = |shown: &str| {
            format!(
                "Invalid thread_id: {shown}. Must be 1-36 alphanumeric, underscore, or hyphen characters."
            )
        };
        let ok: [(Option<Value>, &str); 10] = [
            (None, "default"),
            (Some(Value::Null), "default"),
            (Some(json!("")), "default"),
            (Some(json!("  ")), "default"),
            (Some(json!(" abc ")), "abc"),
            (Some(json!(true)), "True"),
            (Some(json!(5)), "5"),
            (Some(json!(0)), "default"),
            (Some(json!([])), "default"),
            (Some(json!("\u{1c}q\u{1d}")), "q"),
        ];
        for (raw, want) in ok {
            assert_eq!(v1_thread_id(raw.as_ref()), Ok(want.to_string()), "{raw:?}");
        }
        let long = "x".repeat(37);
        let refused: [(Value, String); 5] = [
            (json!("a/b"), message("'a/b'")),
            (json!(long), message(&format!("'{long}'"))),
            (json!("日本"), message("'日本'")),
            (json!("it's"), message("\"it's\"")),
            (json!(["a"]), message("\"['a']\"")),
        ];
        for (raw, want) in refused {
            assert_eq!(v1_thread_id(Some(&raw)), Err(want), "{raw:?}");
        }
    }
}
