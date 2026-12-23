//! v1 `core/voice/front.py` 26-134: front-lane constants, tool schemas and
//! text helpers. VO3c-1a ports the front lane and memory snippets only.

use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::time::Duration;

use crate::rt::engine::litellm::http::{
    LlmCallError, LlmKwargs, build_http_client, call_completion,
};

// ── Constants ──────────────────────────────────────────────────────────────

const DEFAULT_MAX_TOKENS: i64 = 2048;
const DEFAULT_TEMPERATURE: f64 = 0.7;
const HEALTH_TIMEOUT_SECS: f64 = 5.0;

/// Maximum number of tool-return rounds before the stream stops retrying
/// (initial call + 2 tool rounds).
const MAX_TOOL_ROUNDS: usize = 2;
/// Small models sometimes fall into "same paragraph again" loops.
const REPEAT_WINDOW: usize = 30;

const READ_MEMORY_SCHEMA_JA: (&str, &str) = (
    "自分の記憶（知識ノート・日々の出来事の記録・手順）を読む。\
query を空にすると最近の出来事を返す。query を指定するとその語を含む\
記憶の抜粋を返す。読み取り専用。",
    "思い出したい話題のキーワード（任意）",
);

/// OpenAI tool schema exposed to the front model (v1 `ASK_ANIMA_TOOL`).
pub fn ask_anima_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "ask_anima",
            "description": (
                "時間のかかる作業・ツール実行・記憶の検索保存・タスク化・調査・実装などを、\
    自分自身の本体（フルエージェント）に依頼する。会話で即答できないことはこれで依頼する。\
    挨拶・お礼・雑談・意見や感想・自分で即答できる質問には使わない。\
    実行中の依頼がある間は新しい依頼をせず、完了を待つ。"
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "request": {
                        "type": "string",
                        "description": "本体に依頼する内容（自然言語）",
                    }
                },
                "required": ["request"],
            },
        },
    })
}

/// Return the `ask_anima` tool schema in the configured locale.
pub fn localized_ask_anima_tool() -> Value {
    let mut tool = ask_anima_tool();
    tool["function"]["description"] = Value::String(crate::rt::assets::t(
        "voice.ask_anima_tool_description",
        &[],
    ));
    tool
}

/// The tool a front lane gets while its Anima attends a meeting.
pub fn meeting_leave_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "meeting_leave",
            "description": crate::rt::assets::t("zoom.front_leave_tool", &[]),
            "parameters": {"type": "object", "properties": {}},
        },
    })
}

pub fn read_memory_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "read_memory",
            "description": READ_MEMORY_SCHEMA_JA.0,
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": READ_MEMORY_SCHEMA_JA.1,
                    }
                },
                "required": [],
            },
        },
    })
}

/// True when the last `window` chars of `text` already occurred before.
pub fn is_repeating(text: &str, window: usize) -> bool {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < window * 2 || window == 0 {
        return false;
    }
    let tail: String = chars[chars.len() - window..].iter().collect();
    let prefix: String = chars[..chars.len() - window].iter().collect();
    !tail.trim().is_empty() && prefix.contains(&tail)
}

/// Parse the emotion tag from a front response; default to `neutral`.
pub fn extract_emotion(full_text: &str) -> String {
    // v1 delegates to `core.anima.emotion_tag.parse_emotion_value`.
    if full_text.is_empty() {
        return "neutral".to_string();
    }
    let Some(captures) = emotion_pattern().captures(full_text) else {
        return "neutral".to_string();
    };
    let raw = captures.get(1).map(|m| m.as_str()).unwrap_or("");
    parse_emotion(raw)
}

fn emotion_pattern() -> &'static regex::Regex {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::RegexBuilder::new(r"<!--\s*emotion:\s*(\{.*?\})\s*(?:-->)?")
            .dot_matches_new_line(true)
            .build()
            .expect("valid emotion regex")
    })
}

fn parse_emotion(raw: &str) -> String {
    use std::sync::OnceLock;
    const VALID_EMOTIONS: [&str; 7] = [
        "neutral",
        "smile",
        "laugh",
        "troubled",
        "surprised",
        "thinking",
        "embarrassed",
    ];
    let mut emotion = String::new();
    if let Ok(Value::Object(meta)) = serde_json::from_str::<Value>(raw)
        && let Some(Value::String(value)) = meta.get("emotion")
    {
        emotion = value.clone();
    }
    if emotion.is_empty() {
        static FALLBACK: OnceLock<regex::Regex> = OnceLock::new();
        let re = FALLBACK.get_or_init(|| {
            regex::Regex::new(r#""emotion"\s*:\s*"([^"]+)""#).expect("valid fallback emotion regex")
        });
        if let Some(captures) = re.captures(raw)
            && let Some(value) = captures.get(1)
        {
            emotion = value.as_str().to_string();
        }
    }
    if VALID_EMOTIONS.contains(&emotion.as_str()) {
        emotion
    } else {
        "neutral".to_string()
    }
}

// ── Voice front lane ───────────────────────────────────────────────────────

/// Legacy `ask_anima` callback: receives the `request` argument text.
pub type ToolExecutor = Box<dyn FnMut(&str) -> String + Send + Sync>;

/// Callback keyed by tool name: receives the parsed argument object.
pub type NamedToolExecutor = Box<dyn FnMut(&Map<String, Value>) -> String + Send + Sync>;

/// Per-turn options for [`VoiceFrontLane::stream`], mirroring v1's keyword args.
#[derive(Default)]
pub struct FrontStreamOptions<'a> {
    pub tools: Option<&'a [Value]>,
    pub tool_executor: Option<&'a mut (dyn FnMut(&str) -> String + Send)>,
    pub tool_executors: Option<&'a mut HashMap<String, NamedToolExecutor>>,
    pub keep_history: Option<bool>,
    pub max_tokens: Option<i64>,
    pub temperature: Option<f64>,
}

/// Direct conversation lane to the fixed, fast front model (v1 `VoiceFrontLane`).
pub struct VoiceFrontLane {
    model: String,
    api_base: String,
    api_key: String,
    #[allow(dead_code)] // VO3c-1b
    api_version: Option<String>,
    reasoning_model: bool,
    system_prompt: String,
    max_tokens: i64,
    temperature: f64,
    timeout: f64,
    num_retries: i64,
    tool_executor: Option<ToolExecutor>,
    history: Vec<Value>,
    last_full_text: String,
    client: reqwest::Client,
    health_timeout: Duration,
}

impl VoiceFrontLane {
    pub fn new(
        model: impl Into<String>,
        api_base: impl Into<String>,
        system_prompt: impl Into<String>,
    ) -> Self {
        let model = model.into();
        let reasoning_model = is_reasoning_gpt_model(&model);
        let client = build_http_client().expect("build front HTTP client");
        Self {
            model,
            api_base: api_base.into().trim_end_matches('/').to_string(),
            api_key: "local".to_string(),
            api_version: None,
            reasoning_model,
            system_prompt: system_prompt.into(),
            max_tokens: DEFAULT_MAX_TOKENS,
            temperature: DEFAULT_TEMPERATURE,
            timeout: 120.0,
            num_retries: 1,
            tool_executor: None,
            history: Vec::new(),
            last_full_text: String::new(),
            client,
            health_timeout: Duration::from_secs_f64(HEALTH_TIMEOUT_SECS),
        }
    }

    pub fn with_max_tokens(mut self, max_tokens: i64) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn with_temperature(mut self, temperature: f64) -> Self {
        self.temperature = temperature;
        self
    }

    pub fn with_timeout(mut self, timeout: f64) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_num_retries(mut self, num_retries: i64) -> Self {
        self.num_retries = num_retries;
        self
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = api_key.into();
        self
    }

    pub fn with_api_version(mut self, api_version: impl Into<String>) -> Self {
        self.api_version = Some(api_version.into());
        self
    }

    pub fn with_tool_executor<F>(mut self, executor: F) -> Self
    where
        F: FnMut(&str) -> String + Send + Sync + 'static,
    {
        self.tool_executor = Some(Box::new(executor));
        self
    }

    pub fn with_health_timeout(mut self, timeout: Duration) -> Self {
        self.health_timeout = timeout;
        self
    }

    /// Seed the in-session conversation history (optional).
    pub fn set_history(&mut self, history: &[Value]) {
        self.history = history.to_vec();
    }

    /// Clear the previous turn's accumulator before a new stream.
    pub fn reset_turn(&mut self) {
        self.last_full_text.clear();
    }

    /// Text of the most recent assistant turn (accumulated deltas).
    pub fn last_full_text(&self) -> &str {
        &self.last_full_text
    }

    /// Copy of the in-session user/assistant message list.
    pub fn history(&self) -> Vec<Value> {
        self.history.clone()
    }

    /// Lightweight reachability check against the OpenAI-compatible API.
    pub async fn check_health(&self) -> bool {
        if self.api_base.is_empty() {
            return false;
        }
        let url = format!("{}/models", self.api_base);
        match self
            .client
            .get(url)
            .timeout(self.health_timeout)
            .send()
            .await
        {
            Ok(response) => response.status().as_u16() < 500,
            Err(_) => false,
        }
    }

    fn llm_kwargs(&self, max_tokens: Option<i64>, temperature: Option<f64>) -> LlmKwargs {
        let max_tokens = match max_tokens {
            Some(value) if value != 0 => value,
            _ => self.max_tokens,
        };
        let temperature = temperature.unwrap_or(self.temperature);
        let mut top_level = Map::new();
        let mut extra_body = Map::new();
        let body_max_tokens = if self.reasoning_model {
            top_level.insert(
                "reasoning_effort".to_string(),
                Value::String("none".to_string()),
            );
            top_level.insert("max_completion_tokens".to_string(), json!(max_tokens));
            0
        } else {
            top_level.insert("temperature".to_string(), json!(temperature));
            extra_body.insert(
                "chat_template_kwargs".to_string(),
                json!({"enable_thinking": false}),
            );
            max_tokens
        };
        LlmKwargs {
            model: self.model.clone(),
            max_tokens: body_max_tokens,
            timeout: self.timeout.ceil() as i64,
            num_retries: self.num_retries,
            api_key: if self.api_base.is_empty() {
                None
            } else {
                Some(self.api_key.clone())
            },
            api_base: if self.api_base.is_empty() {
                None
            } else {
                Some(self.api_base.clone())
            },
            top_level,
            extra_body,
        }
    }

    /// Send a user turn through the front lane and emit text deltas to
    /// `on_delta`. Returns the full accumulated assistant text.
    pub async fn stream<F>(
        &mut self,
        user_text: &str,
        options: FrontStreamOptions<'_>,
        on_delta: &mut F,
    ) -> Result<String, LlmCallError>
    where
        F: FnMut(&str),
    {
        let FrontStreamOptions {
            tools,
            tool_executor: mut override_executor,
            mut tool_executors,
            keep_history,
            max_tokens,
            temperature,
        } = options;
        let keep_history = keep_history.unwrap_or(true);
        let tools = tools.unwrap_or(&[]);
        let mut messages = Vec::with_capacity(self.history.len() + 2);
        messages.push(json!({"role": "system", "content": self.system_prompt}));
        messages.extend(self.history.iter().cloned());
        messages.push(json!({"role": "user", "content": user_text}));

        let mut emitter = String::new();
        for round in 0..=MAX_TOOL_ROUNDS {
            let mut round_text = String::new();
            let mut repeating = false;
            let kwargs = self.llm_kwargs(max_tokens, temperature);
            let result = {
                let client = &self.client;
                let mut on_chunk = |chunk: &str| {
                    if repeating {
                        return;
                    }
                    round_text.push_str(chunk);
                    emitter.push_str(chunk);
                    on_delta(chunk);
                    if is_repeating(&round_text, REPEAT_WINDOW) {
                        repeating = true;
                    }
                };
                call_completion(
                    client,
                    &kwargs,
                    &messages,
                    tools,
                    true,
                    round,
                    false,
                    &mut on_chunk,
                )
                .await
            };
            let result = result?;
            let mut finish_reason = result.finish_reason.clone();
            if repeating {
                finish_reason = Some("stop".to_string());
            }
            if !repeating
                && finish_reason.as_deref() == Some("tool_calls")
                && !result.tool_calls.is_empty()
            {
                let mut tool_call_list = Vec::with_capacity(result.tool_calls.len());
                for (index, call) in result.tool_calls.iter().enumerate() {
                    let id = if call.id.is_empty() {
                        format!("call_{index}")
                    } else {
                        call.id.clone()
                    };
                    tool_call_list.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": call.arguments,
                        },
                    }));
                }
                let content = if round_text.is_empty() {
                    Value::Null
                } else {
                    Value::String(round_text.clone())
                };
                messages.push(json!({
                    "role": "assistant",
                    "content": content,
                    "tool_calls": tool_call_list,
                }));
                for call_value in &tool_call_list {
                    let tool_name = call_value["function"]["name"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let raw_args = call_value["function"]["arguments"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let tool_call_id = call_value["id"].as_str().unwrap_or("").to_string();
                    let args: Map<String, Value> = match if raw_args.is_empty() {
                        serde_json::from_str::<Value>("{}")
                    } else {
                        serde_json::from_str::<Value>(&raw_args)
                    } {
                        Ok(Value::Object(map)) => map,
                        Ok(_) => Map::new(),
                        Err(_) => {
                            let key = if tool_name == "read_memory" {
                                "query"
                            } else {
                                "request"
                            };
                            let mut map = Map::new();
                            map.insert(key.to_string(), Value::String(raw_args.clone()));
                            map
                        }
                    };
                    let named_result = tool_executors
                        .as_deref_mut()
                        .and_then(|executors| executors.get_mut(&tool_name))
                        .map(|executor| executor(&args));
                    let result_text = match named_result {
                        Some(value) => value,
                        None => {
                            if tool_name == "ask_anima" {
                                let fallback = override_executor.as_deref_mut().or_else(|| {
                                    self.tool_executor.as_mut().map(|executor| {
                                        executor.as_mut() as &mut (dyn FnMut(&str) -> String + Send)
                                    })
                                });
                                match fallback {
                                    Some(executor) => {
                                        let request = match args.get("request") {
                                            None => String::new(),
                                            Some(Value::String(text)) => text.clone(),
                                            Some(Value::Null) => "None".to_string(),
                                            Some(Value::Bool(true)) => "True".to_string(),
                                            Some(Value::Bool(false)) => "False".to_string(),
                                            Some(value) => value.to_string(),
                                        };
                                        executor(&request)
                                    }
                                    None => format!("error: unknown tool {tool_name}"),
                                }
                            } else {
                                format!("error: unknown tool {tool_name}")
                            }
                        }
                    };
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tool_call_id,
                        "content": result_text,
                    }));
                }
                continue;
            }
            break;
        }

        let full_text = emitter;
        if keep_history {
            self.history
                .push(json!({"role": "user", "content": user_text}));
            self.history
                .push(json!({"role": "assistant", "content": full_text}));
            if self.history.len() > 30 {
                let excess = self.history.len() - 30;
                self.history.drain(..excess);
            }
        }
        self.last_full_text = full_text.clone();
        Ok(full_text)
    }
}

/// v1 `_REASONING_GPT_RE = re.compile(r"gpt-(?:[5-9]|\d{2,})(?!\d)")`.
fn is_reasoning_gpt_model(model: &str) -> bool {
    for (index, _) in model.match_indices("gpt-") {
        let after = &model[index + 4..];
        let digits: Vec<char> = after
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect();
        if digits.len() >= 2 {
            return true;
        }
        if digits.len() == 1 && matches!(digits[0], '5'..='9') {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::voice::front_memory::read_memory_snippets;
    use axum::http::StatusCode;
    use axum::http::header::CONTENT_TYPE;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::collections::VecDeque;
    use std::fs::FileTimes;
    use std::fs::{self, File};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration as StdDuration, UNIX_EPOCH};

    async fn spawn(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    fn sse_events(events: &[Value]) -> String {
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        body
    }

    async fn spawn_chat(
        responses: Vec<String>,
        fallback: String,
    ) -> (String, Arc<Mutex<Vec<Value>>>) {
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let queue_for_handler = queue.clone();
        let seen_for_handler = seen.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let queue = queue_for_handler.clone();
                let seen = seen_for_handler.clone();
                let fallback = fallback.clone();
                async move {
                    seen.lock().unwrap().push(body);
                    let response = queue.lock().unwrap().pop_front().unwrap_or(fallback);
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        response,
                    )
                }
            }),
        );
        (spawn(app).await, seen)
    }

    #[test]
    fn read_memory_tool_matches_v1_schema() {
        assert_eq!(
            read_memory_tool(),
            json!({
                "type": "function",
                "function": {
                    "name": "read_memory",
                    "description": "自分の記憶（知識ノート・日々の出来事の記録・手順）を読む。query を空にすると最近の出来事を返す。query を指定するとその語を含む記憶の抜粋を返す。読み取り専用。",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "思い出したい話題のキーワード（任意）",
                            }
                        },
                        "required": [],
                    },
                },
            })
        );
    }

    #[test]
    fn ask_anima_tool_matches_v1_schema() {
        assert_eq!(
            ask_anima_tool(),
            json!({
                "type": "function",
                "function": {
                    "name": "ask_anima",
                    "description": "時間のかかる作業・ツール実行・記憶の検索保存・タスク化・調査・実装などを、自分自身の本体（フルエージェント）に依頼する。会話で即答できないことはこれで依頼する。挨拶・お礼・雑談・意見や感想・自分で即答できる質問には使わない。実行中の依頼がある間は新しい依頼をせず、完了を待つ。",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "request": {
                                "type": "string",
                                "description": "本体に依頼する内容（自然言語）",
                            }
                        },
                        "required": ["request"],
                    },
                },
            })
        );
    }

    #[test]
    fn localized_ask_anima_tool_replaces_description() {
        let tool = localized_ask_anima_tool();
        assert_eq!(tool["function"]["name"], "ask_anima");
        assert_eq!(
            tool["function"]["description"],
            crate::rt::assets::t("voice.ask_anima_tool_description", &[])
        );
        assert_eq!(
            tool["function"]["parameters"],
            ask_anima_tool()["function"]["parameters"]
        );
    }

    #[test]
    fn meeting_leave_tool_matches_v1_schema() {
        assert_eq!(
            meeting_leave_tool(),
            json!({
                "type": "function",
                "function": {
                    "name": "meeting_leave",
                    "description": "出席中の会議から退出する。会議から抜けるように頼まれたときに使う。ひとことあいさつを返すと、その声が終わってから退出する。本体への依頼は要らない。",
                    "parameters": {"type": "object", "properties": {}},
                },
            })
        );
    }

    #[test]
    fn is_repeating_detects_tail_loops_only() {
        assert!(!is_repeating("short", 30));
        assert!(!is_repeating(&"a".repeat(59), 30));
        let repeated = format!("{}{}", "a".repeat(40), "b".repeat(60));
        assert!(is_repeating(&repeated, 30));
        let spaced = format!("{}     ", "x".repeat(60));
        assert!(!is_repeating(&spaced, 5));
        let unicode = format!("{}あいう{}あいう", "漢".repeat(20), "");
        assert!(is_repeating(&unicode, 3));
    }

    #[test]
    fn extract_emotion_reads_valid_tag_and_falls_back() {
        assert_eq!(extract_emotion(""), "neutral");
        assert_eq!(extract_emotion("こんにちは"), "neutral");
        assert_eq!(
            extract_emotion("こんにちは <!-- emotion: {\"emotion\": \"smile\"} -->"),
            "smile"
        );
        assert_eq!(
            extract_emotion("こんにちは\n<!-- emotion: {\n  \"emotion\": \"laugh\"\n} -->"),
            "laugh"
        );
        assert_eq!(
            extract_emotion("こんにちは <!-- emotion: {\"emotion\": \"unknown\"} -->"),
            "neutral"
        );
        assert_eq!(
            extract_emotion("こんにちは <!-- emotion: {\"emotion\": \"thinking\"} "),
            "thinking"
        );
        assert_eq!(
            extract_emotion("こんにちは <!-- emotion: {broken \"emotion\": \"surprised\"} -->"),
            "surprised"
        );
    }
    #[tokio::test]
    async fn stream_plain_answer_updates_history_and_request_body() {
        let response = sse_events(&[
            json!({"choices": [{"delta": {"content": "こん"}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"content": "にちは"}, "finish_reason": "stop"}]}),
        ]);
        let (base, seen) = spawn_chat(vec![response], String::new()).await;
        let mut lane = VoiceFrontLane::new("local-model", format!("{base}/v1"), "system prompt");
        let mut deltas = Vec::new();
        let text = lane
            .stream(
                "こんにちは",
                FrontStreamOptions::default(),
                &mut |delta| deltas.push(delta.to_string()),
            )
            .await
            .unwrap();
        assert_eq!(deltas, vec!["こん", "にちは"]);
        assert_eq!(text, "こんにちは");
        assert_eq!(lane.last_full_text(), "こんにちは");
        assert_eq!(
            lane.history(),
            vec![
                json!({"role": "user", "content": "こんにちは"}),
                json!({"role": "assistant", "content": "こんにちは"}),
            ]
        );
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let body = &requests[0];
        assert_eq!(body["model"], "local-model");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], 2048);
        assert_eq!(body["temperature"], json!(0.7));
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "system prompt");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"], "こんにちは");
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[tokio::test]
    async fn set_history_reset_turn_and_keep_history_false() {
        let responses = vec![
            sse_events(&[
                json!({"choices": [{"delta": {"content": "first"}, "finish_reason": "stop"}]}),
            ]),
            sse_events(&[
                json!({"choices": [{"delta": {"content": "second"}, "finish_reason": "stop"}]}),
            ]),
            sse_events(&[
                json!({"choices": [{"delta": {"content": "third"}, "finish_reason": "stop"}]}),
            ]),
        ];
        let (base, seen) = spawn_chat(responses, String::new()).await;
        let mut lane = VoiceFrontLane::new("m", format!("{base}/v1"), "sys");
        lane.stream("one", FrontStreamOptions::default(), &mut |_| {})
            .await
            .unwrap();
        lane.reset_turn();
        assert_eq!(lane.last_full_text(), "");
        lane.set_history(&[
            json!({"role": "user", "content": "old user"}),
            json!({"role": "assistant", "content": "old assistant"}),
        ]);
        let second = lane
            .stream("two", FrontStreamOptions::default(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(second, "second");
        assert_eq!(lane.history().len(), 4);
        let third = lane
            .stream(
                "three",
                FrontStreamOptions {
                    keep_history: Some(false),
                    ..Default::default()
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(third, "third");
        assert_eq!(lane.last_full_text(), "third");
        assert_eq!(lane.history().len(), 4);
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let second_messages = requests[1]["messages"].as_array().unwrap();
        assert_eq!(
            second_messages
                .iter()
                .map(|message| message["content"].as_str().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["sys", "old user", "old assistant", "two"]
        );
    }

    #[tokio::test]
    async fn tool_round_read_memory_then_final_answer() {
        let first = sse_events(&[
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "read_memory", "arguments": "{\"query\""}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": ":\"foo\"}"}}]}, "finish_reason": "tool_calls"}]}),
        ]);
        let second = sse_events(&[
            json!({"choices": [{"delta": {"content": "メモ: "}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"content": "foo の話"}, "finish_reason": "stop"}]}),
        ]);
        let (base, seen) = spawn_chat(vec![first, second], String::new()).await;
        let mut lane = VoiceFrontLane::new("m", format!("{base}/v1"), "sys");
        let tools = [read_memory_tool()];
        let mut executors: HashMap<String, NamedToolExecutor> = HashMap::new();
        let called = Arc::new(AtomicUsize::new(0));
        let called_clone = called.clone();
        executors.insert(
            "read_memory".to_string(),
            Box::new(move |args: &Map<String, Value>| {
                called_clone.fetch_add(1, Ordering::SeqCst);
                assert_eq!(args.get("query").and_then(Value::as_str), Some("foo"));
                "思い出した内容".to_string()
            }),
        );
        let mut deltas = Vec::new();
        let text = lane
            .stream(
                "fooを思い出して",
                FrontStreamOptions {
                    tools: Some(&tools),
                    tool_executors: Some(&mut executors),
                    ..Default::default()
                },
                &mut |delta| deltas.push(delta.to_string()),
            )
            .await
            .unwrap();
        assert_eq!(deltas.concat(), "メモ: foo の話");
        assert_eq!(text, "メモ: foo の話");
        assert_eq!(called.load(Ordering::SeqCst), 1);
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["tools"][0]["function"]["name"], "read_memory");
        let messages = requests[1]["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], Value::Null);
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(
            messages[2]["tool_calls"][0]["function"]["name"],
            "read_memory"
        );
        assert_eq!(
            messages[2]["tool_calls"][0]["function"]["arguments"],
            "{\"query\":\"foo\"}"
        );
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call_1");
        assert_eq!(messages[3]["content"], "思い出した内容");
    }

    #[tokio::test]
    async fn tool_rounds_stop_after_max_tool_rounds() {
        let always = sse_events(&[
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c", "function": {"name": "ping", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}]}),
        ]);
        let (base, seen) = spawn_chat(Vec::new(), always).await;
        let mut lane = VoiceFrontLane::new("m", format!("{base}/v1"), "sys");
        let mut executors: HashMap<String, NamedToolExecutor> = HashMap::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        executors.insert(
            "ping".to_string(),
            Box::new(move |_args: &Map<String, Value>| {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                "pong".to_string()
            }),
        );
        let text = lane
            .stream(
                "hi",
                FrontStreamOptions {
                    tool_executors: Some(&mut executors),
                    ..Default::default()
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(text, "");
        assert_eq!(seen.lock().unwrap().len(), MAX_TOOL_ROUNDS + 1);
        assert_eq!(calls.load(Ordering::SeqCst), MAX_TOOL_ROUNDS + 1);
    }

    #[tokio::test]
    async fn repeat_guard_truncates_stream_and_skips_tool_calls() {
        let response = sse_events(&[
            json!({"choices": [{"delta": {"content": "A".repeat(30)}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"content": "B".repeat(30)}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"content": "B".repeat(30)}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {"content": "TAIL", "tool_calls": [{"index": 0, "id": "c", "function": {"name": "ping", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}]}),
        ]);
        let (base, seen) = spawn_chat(vec![response], String::new()).await;
        let mut lane = VoiceFrontLane::new("m", format!("{base}/v1"), "sys");
        let mut executors: HashMap<String, NamedToolExecutor> = HashMap::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        executors.insert(
            "ping".to_string(),
            Box::new(move |_args: &Map<String, Value>| {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                "should not run".to_string()
            }),
        );
        let mut deltas = Vec::new();
        let text = lane
            .stream(
                "hi",
                FrontStreamOptions {
                    tool_executors: Some(&mut executors),
                    ..Default::default()
                },
                &mut |delta| deltas.push(delta.to_string()),
            )
            .await
            .unwrap();
        let expected = format!("{}{}", "A".repeat(30), "B".repeat(60));
        assert_eq!(text, expected);
        assert_eq!(deltas.len(), 3);
        assert_eq!(deltas.concat(), expected);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ask_anima_fallback_executor_and_unknown_tool() {
        let first = sse_events(&[
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "ask_anima", "arguments": "not json"}}, {"index": 1, "id": "b", "function": {"name": "mystery", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}]}),
        ]);
        let second = sse_events(&[
            json!({"choices": [{"delta": {"content": "final"}, "finish_reason": "stop"}]}),
        ]);
        let (base, seen) = spawn_chat(vec![first, second], String::new()).await;
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_clone = received.clone();
        let mut lane = VoiceFrontLane::new("m", format!("{base}/v1"), "sys").with_tool_executor(
            move |request: &str| {
                received_clone.lock().unwrap().push(request.to_string());
                "delegated".to_string()
            },
        );
        let text = lane
            .stream("hi", FrontStreamOptions::default(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(text, "final");
        assert_eq!(*received.lock().unwrap(), vec!["not json"]);
        let requests = seen.lock().unwrap();
        let messages = requests[1]["messages"].as_array().unwrap();
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "a");
        assert_eq!(messages[3]["content"], "delegated");
        assert_eq!(messages[4]["tool_call_id"], "b");
        assert_eq!(messages[4]["content"], "error: unknown tool mystery");
    }

    #[tokio::test]
    async fn reasoning_model_request_body_omits_temperature_and_extra_body() {
        let response = sse_events(&[
            json!({"choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]}),
        ]);
        let (base, seen) = spawn_chat(vec![response], String::new()).await;
        let mut lane = VoiceFrontLane::new("azure/gpt-5.6-luna", format!("{base}/v1"), "sys");
        let text = lane
            .stream("hi", FrontStreamOptions::default(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(text, "ok");
        let requests = seen.lock().unwrap();
        let body = &requests[0];
        assert_eq!(body["model"], "gpt-5.6-luna");
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["max_completion_tokens"], 2048);
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("temperature").is_none());
        assert!(body.get("chat_template_kwargs").is_none());
    }

    #[test]
    fn reasoning_model_regex_matches_v1() {
        assert!(is_reasoning_gpt_model("gpt-5"));
        assert!(is_reasoning_gpt_model("azure/gpt-5.6-luna"));
        assert!(is_reasoning_gpt_model("gpt-55"));
        assert!(is_reasoning_gpt_model("gpt-10"));
        assert!(!is_reasoning_gpt_model("gpt-4"));
        assert!(!is_reasoning_gpt_model("gpt-4.1"));
        assert!(!is_reasoning_gpt_model("gpt-0"));
        assert!(!is_reasoning_gpt_model("local-model"));
    }

    #[tokio::test]
    async fn health_check_status_and_timeout() {
        let app = Router::new()
            .route("/v1/models", get(|| async { (StatusCode::OK, "ok") }))
            .route(
                "/err/models",
                get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "err") }),
            )
            .route(
                "/slow/models",
                get(|| async {
                    tokio::time::sleep(StdDuration::from_millis(250)).await;
                    (StatusCode::OK, "ok")
                }),
            );
        let base = spawn(app).await;
        let healthy = VoiceFrontLane::new("m", format!("{base}/v1"), "sys");
        assert!(healthy.check_health().await);
        let unhealthy = VoiceFrontLane::new("m", format!("{base}/err"), "sys");
        assert!(!unhealthy.check_health().await);
        let slow = VoiceFrontLane::new("m", format!("{base}/slow"), "sys")
            .with_health_timeout(StdDuration::from_millis(50));
        assert!(!slow.check_health().await);
        let empty = VoiceFrontLane::new("m", "", "sys");
        assert!(!empty.check_health().await);
    }

    #[test]
    fn golden_voice_front_a_replays_v1() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/voice_front_a/golden.json");
        let raw = fs::read_to_string(fixture).unwrap();
        let golden: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(ask_anima_tool(), golden["tool_schemas"]["ask_anima"]);
        assert_eq!(
            localized_ask_anima_tool(),
            golden["tool_schemas"]["localized_ask_anima"]
        );
        assert_eq!(
            meeting_leave_tool(),
            golden["tool_schemas"]["meeting_leave"]
        );
        assert_eq!(read_memory_tool(), golden["tool_schemas"]["read_memory"]);

        for case in golden["emotion_cases"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let expected = case["expected"].as_str().unwrap();
            assert_eq!(extract_emotion(input), expected, "emotion input {input:?}");
        }
        for case in golden["repeat_cases"].as_array().unwrap() {
            let text = case["text"].as_str().unwrap();
            let window = case["window"].as_u64().unwrap() as usize;
            let expected = case["expected"].as_bool().unwrap();
            assert_eq!(is_repeating(text, window), expected, "repeat case {case}");
        }

        let tmp = tempfile::TempDir::new().unwrap();
        for entry in golden["memory_tree"].as_array().unwrap() {
            let path = tmp.path().join(entry["path"].as_str().unwrap());
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, entry["content"].as_str().unwrap().as_bytes()).unwrap();
            let mtime = UNIX_EPOCH + StdDuration::from_secs(entry["mtime"].as_u64().unwrap());
            let file = File::open(&path).unwrap();
            file.set_times(FileTimes::new().set_modified(mtime))
                .unwrap();
        }
        for case in golden["memory_cases"].as_array().unwrap() {
            let query = case["query"].as_str().unwrap();
            let max_chars = case["max_chars"].as_u64().unwrap() as usize;
            let page = case["page"].as_u64().unwrap() as usize;
            let expected = case["output"].as_str().unwrap();
            assert_eq!(
                read_memory_snippets(tmp.path(), query, max_chars, page),
                expected,
                "memory case {case}"
            );
        }
    }
}
