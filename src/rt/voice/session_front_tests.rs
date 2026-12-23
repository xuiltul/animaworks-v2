use super::session::{
    VoiceSession, VoiceSessionApi, VoiceSessionParams, VoiceTurnTiming, monotonic_secs, wav_seconds,
};
use super::session_front::{FrontTurnOptions, build_proactive_prompt};
use super::session_tests::{
    ChatCalls, FakeTts, RecordingTransport, ScriptedStt, noop_chat, scripted_chat, speech_pcm,
    wav_header,
};
use crate::rt::assets::t;
use crate::rt::config::{HumanNotificationConfig, VoiceConfig};
use crate::rt::phone::speech::TtsConfig;
use crate::rt::voice::tts::{TtsChunkStream, TtsError, TtsFuture, TtsProvider, VoiceInfo};
use crate::web_chat::{ChatBackend, IpcItem};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

fn sse_events(events: &[Value]) -> String {
    let mut body = String::new();
    for event in events {
        body.push_str(&format!("data: {event}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn text_sse(text: &str) -> String {
    sse_events(&[
        json!({"choices": [{"delta": {"content": text}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    ])
}

struct FakeFront {
    base: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

async fn spawn_front(responses: Vec<String>) -> FakeFront {
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let queue_for_handler = queue.clone();
    let requests_for_handler = requests.clone();
    let app = Router::new()
        .route("/v1/models", get(|| async { StatusCode::OK }))
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let queue = queue_for_handler.clone();
                let requests = requests_for_handler.clone();
                async move {
                    requests.lock().unwrap().push(body);
                    let response = queue.lock().unwrap().pop_front().unwrap_or_default();
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        response,
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    FakeFront {
        base: format!("http://{addr}"),
        requests,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_params(
    transport: Arc<RecordingTransport>,
    stt: Arc<ScriptedStt>,
    tts: Arc<dyn TtsProvider>,
    chat: ChatBackend,
    animas_dir: PathBuf,
    channel: &str,
    front_base: Option<&str>,
    proactive: bool,
) -> VoiceSessionParams {
    let voice_config = VoiceConfig {
        proactive_initial_delay_sec: 0.0,
        ..Default::default()
    };
    let mut params = VoiceSessionParams::new(
        "test-anima".to_string(),
        transport,
        stt,
        tts,
        chat,
        animas_dir,
        voice_config,
        channel,
        "human",
        None,
        Some(proactive),
    );
    params.front_model = front_base.map(|_| "front-model".to_string());
    params.front_api_base = front_base.map(|base| format!("{base}/v1"));
    params.proactive_enabled = Some(proactive);
    params.report_delegations_on_close = Some(false);
    params
}

fn make_session(
    tmp: &TempDir,
    transport: Arc<RecordingTransport>,
    tts: Arc<dyn TtsProvider>,
    chat: ChatBackend,
    channel: &str,
    front_base: Option<&str>,
    proactive: bool,
) -> VoiceSession {
    let animas_dir = tmp.path().join("animas");
    std::fs::create_dir_all(&animas_dir).unwrap();
    VoiceSession::new(make_params(
        transport,
        Arc::new(ScriptedStt::new(false, vec![])),
        tts,
        chat,
        animas_dir,
        channel,
        front_base,
        proactive,
    ))
}

fn valid_wav(seconds: f64) -> Vec<u8> {
    let rate = 16_000u32;
    let samples = (rate as f64 * seconds.max(0.01)) as u32;
    let data_len = samples * 2;
    let mut wav = wav_header(rate, 1, 2, data_len);
    wav.extend(vec![0u8; data_len as usize]);
    wav
}

struct WavTts {
    prefers_whole: bool,
    healthy: bool,
    calls: Mutex<Vec<String>>,
    health_calls: AtomicUsize,
}

impl WavTts {
    fn new(prefers_whole: bool) -> Self {
        Self {
            prefers_whole,
            healthy: true,
            calls: Mutex::new(Vec::new()),
            health_calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl TtsProvider for WavTts {
    fn prefers_whole_reply(&self) -> bool {
        self.prefers_whole
    }

    fn synthesize<'a>(&'a self, text: &'a str, _config: &'a TtsConfig) -> TtsChunkStream<'a> {
        self.calls.lock().unwrap().push(text.to_string());
        let audio = valid_wav(1.0);
        Box::pin(futures_util::stream::iter(vec![Ok(audio)]))
    }

    fn synthesize_full<'a>(
        &'a self,
        text: &'a str,
        _config: &'a TtsConfig,
    ) -> TtsFuture<'a, Result<Vec<u8>, TtsError>> {
        self.calls.lock().unwrap().push(text.to_string());
        Box::pin(async move { Ok(valid_wav(1.0)) })
    }

    fn list_voices<'a>(&'a self) -> TtsFuture<'a, Vec<VoiceInfo>> {
        Box::pin(async { Vec::new() })
    }

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool> {
        Box::pin(async move {
            self.health_calls.fetch_add(1, Ordering::SeqCst);
            self.healthy
        })
    }
}

#[test]
fn proactive_prompt_first_later_topics_and_dedupe() {
    let first = build_proactive_prompt(0, &["ignored".to_string()]);
    assert_eq!(
        first,
        "しばらく会話が途切れたので、流れに合う軽い一言を1文だけ。会話前なら短く挨拶する。返事を求めたり引き止めたりしない。"
    );
    let later = build_proactive_prompt(
        1,
        &[
            "コーヒーとコーヒー、English と English 123 を話した a <!-- hidden --> 珈琲"
                .to_string(),
            "別の コーヒー 話題".to_string(),
        ],
    );
    assert_eq!(
        later,
        format!(
            "{}\n{}",
            t("voice.idle_later", &[]),
            t(
                "voice.idle_topics",
                &[("topics", "コーヒー, English, 123, hidden, 珈琲, 話題")]
            )
        )
    );
    assert_eq!(
        build_proactive_prompt(2, &["a".to_string(), "x".to_string()]),
        t("voice.idle_later", &[])
    );
}

#[tokio::test]
async fn should_proactive_guards() {
    let tmp = TempDir::new().unwrap();
    let front = spawn_front(vec![]).await;
    let transport = Arc::new(RecordingTransport::default());
    let session = make_session(
        &tmp,
        transport,
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        "web",
        Some(&front.base),
        true,
    );
    {
        let mut state = session.state.lock().await;
        state.last_activity = monotonic_secs() - 100.0;
        state.proactive_delay = 10.0;
    }
    assert!(session.should_proactive(None).await);
    assert!(!session.should_proactive(Some(true)).await);

    {
        let mut state = session.state.lock().await;
        state.tts_playing = true;
    }
    assert!(!session.should_proactive(None).await);
    {
        let mut state = session.state.lock().await;
        state.tts_playing = false;
        state.playback_end_at = monotonic_secs() + session.proactive_lead_sec + 1.0;
    }
    assert!(!session.should_proactive(None).await);
    {
        let mut state = session.state.lock().await;
        state.playback_end_at = 0.0;
        state.streaming_busy = true;
    }
    assert!(!session.should_proactive(None).await);
    {
        let mut state = session.state.lock().await;
        state.streaming_busy = false;
        state.processing = true;
    }
    assert!(!session.should_proactive(None).await);
    {
        let mut state = session.state.lock().await;
        state.processing = false;
        state.last_activity = monotonic_secs();
    }
    assert!(!session.should_proactive(None).await);

    let transport2 = Arc::new(RecordingTransport::default());
    let disabled = make_session(
        &tmp,
        transport2,
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        "web",
        Some(&front.base),
        false,
    );
    {
        let mut state = disabled.state.lock().await;
        state.last_activity = monotonic_secs() - 100.0;
    }
    assert!(!disabled.should_proactive(None).await);

    let transport3 = Arc::new(RecordingTransport::default());
    let no_front = make_session(
        &tmp,
        transport3,
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        "web",
        None,
        true,
    );
    {
        let mut state = no_front.state.lock().await;
        state.last_activity = monotonic_secs() - 100.0;
    }
    assert!(!no_front.should_proactive(None).await);
}

#[tokio::test]
async fn front_turn_streams_text_and_audio() {
    let tmp = TempDir::new().unwrap();
    let front = spawn_front(vec![text_sse("こんにちは、元気？")]).await;
    let transport = Arc::new(RecordingTransport::default());
    let tts = Arc::new(FakeTts::new(false, true));
    let session = make_session(
        &tmp,
        transport.clone(),
        tts.clone(),
        noop_chat(),
        "web",
        Some(&front.base),
        false,
    );
    session
        .respond_to_text_opts("こんにちは".to_string(), "human", false)
        .await
        .unwrap();
    let requests = front.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], "front-model");
    let messages = requests[0]["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], "こんにちは");
    let events = transport.events();
    assert!(events.iter().any(|event| {
        event["type"] == "response_text"
            && event["text"].as_str().unwrap_or("").contains("こんにちは")
    }));
    assert!(events.iter().any(|event| event["type"] == "response_start"));
    assert!(events.iter().any(|event| event["type"] == "response_done"));
    assert!(!transport.audio().is_empty());
    assert_eq!(
        session.front_conversation.last_full_text(),
        "こんにちは、元気？"
    );
    assert!(session.front_conversation.existing_lane().await);
}

#[tokio::test]
async fn front_turn_falls_back_to_full_agent_when_front_unreachable() {
    let tmp = TempDir::new().unwrap();
    let transport = Arc::new(RecordingTransport::default());
    let calls = Arc::new(ChatCalls::default());
    let chat = scripted_chat(
        calls.clone(),
        vec![json!({"type": "text_delta", "text": "fallback reply"})],
        json!({"cycle_result": {"summary": "fallback reply", "emotion": "happy"}}),
    );
    let session = make_session(
        &tmp,
        transport.clone(),
        Arc::new(FakeTts::new(false, true)),
        chat,
        "web",
        Some("http://127.0.0.1:1"),
        false,
    );
    session
        .respond_to_text_opts("こんにちは".to_string(), "human", false)
        .await
        .unwrap();
    let events = transport.events();
    assert!(events.iter().any(|event| {
        event["type"] == "response_text"
            && event["text"]
                .as_str()
                .unwrap_or("")
                .contains("fallback reply")
    }));
    assert!(events.iter().any(|event| event["type"] == "response_done"));
    let recorded = calls.calls();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].1, "process_message");
}

#[tokio::test]
async fn proactive_front_turn_uses_monologue_options_without_recording() {
    let tmp = TempDir::new().unwrap();
    let front = spawn_front(vec![text_sse("静かな午後だね<!-- comment -->")]).await;
    let transport = Arc::new(RecordingTransport::default());
    let calls = Arc::new(ChatCalls::default());
    let session = make_session(
        &tmp,
        transport.clone(),
        Arc::new(FakeTts::new(false, true)),
        scripted_chat(calls.clone(), vec![], json!({})),
        "web",
        Some(&front.base),
        true,
    );
    let prompt = build_proactive_prompt(0, &[]);
    let ok = session
        .run_front_turn(
            &prompt,
            "human",
            true,
            FrontTurnOptions {
                record_user: false,
                record: false,
                tools: Some(vec![super::front::read_memory_tool()]),
                keep_history: false,
                max_tokens: Some(160),
                temperature: Some(0.9),
                drain_results: false,
            },
        )
        .await
        .unwrap();
    assert!(ok);
    let requests = front.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["max_tokens"], 160);
    assert!((requests[0]["temperature"].as_f64().unwrap() - 0.9).abs() < 1e-9);
    let tool_names = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(tool_names, vec!["read_memory"]);
    assert!(calls.calls().is_empty());
    assert_eq!(
        session.front_conversation.last_full_text(),
        "静かな午後だね<!-- comment -->"
    );
    assert!(!transport.audio().is_empty());
}

#[tokio::test]
async fn delegation_result_spoken_and_marked_reported() {
    let tmp = TempDir::new().unwrap();
    let tool_call = sse_events(&[
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "ask_anima", "arguments": "{\"request\""}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": ":\"調べて\"}"}}]}, "finish_reason": "tool_calls"}]}),
    ]);
    let front = spawn_front(vec![tool_call, text_sse("任せて"), text_sse("完了したよ")]).await;
    let transport = Arc::new(RecordingTransport::default());
    let chat: ChatBackend = Arc::new(|_anima, method, _params, tx| {
        Box::pin(async move {
            if method == "process_message" {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let _ = tx
                    .send(IpcItem::Done(
                        json!({"cycle_result": {"summary": "delegated-result"}}),
                    ))
                    .await;
            }
            Ok(())
        })
    });
    let session = make_session(
        &tmp,
        transport.clone(),
        Arc::new(FakeTts::new(false, true)),
        chat,
        "web",
        Some(&front.base),
        false,
    );
    session
        .respond_to_text_opts("調べて".to_string(), "human", false)
        .await
        .unwrap();
    let mut events = Vec::new();
    for _ in 0..200 {
        events = transport.events();
        if events.iter().any(|event| {
            event["type"] == "response_text"
                && event["text"].as_str().unwrap_or("").contains("完了したよ")
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(events.iter().any(|event| {
        event["type"] == "response_text"
            && event["text"].as_str().unwrap_or("").contains("完了したよ")
    }));
    let requests = front.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let report_messages = requests[2]["messages"].as_array().unwrap();
    let report_user = report_messages.last().unwrap()["content"].as_str().unwrap();
    assert!(report_user.contains("delegated-result"));
    assert!(report_user.contains("この結果を自分の言葉で短く報告して"));
    assert!(!session.front_conversation.has_pending_delegations());
    assert!(!session.front_conversation.has_delegation_results());
    assert!(!session.front_conversation.has_unreported_delegations());
}

#[tokio::test]
async fn close_front_teardown_and_delegation_report_task() {
    let tmp = TempDir::new().unwrap();
    let front = spawn_front(vec![]).await;
    let transport = Arc::new(RecordingTransport::default());
    let mut params = make_params(
        transport,
        Arc::new(ScriptedStt::new(false, vec![])),
        Arc::new(FakeTts::new(false, true)),
        Arc::new(|_anima, method, _params, tx| {
            Box::pin(async move {
                if method == "process_message" {
                    let _ = tx
                        .send(IpcItem::Done(
                            json!({"cycle_result": {"summary": "late result"}}),
                        ))
                        .await;
                }
                Ok(())
            })
        }),
        tmp.path().join("animas"),
        "web",
        Some(&front.base),
        true,
    );
    std::fs::create_dir_all(&params.animas_dir).unwrap();
    params.human_notification_config = Some(HumanNotificationConfig::default());
    params.report_delegations_on_close = Some(true);
    let session = VoiceSession::new(params);
    assert!(session.front_conversation.check_health().await);
    session.state.lock().await.processing = true;
    session.front_conversation.ask_anima("late job");
    for _ in 0..100 {
        if session.front_conversation.has_unreported_delegations() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(session.front_conversation.has_unreported_delegations());

    session.ensure_idle_watcher();
    session.ensure_delegation_watcher().await;
    assert!(session.front_tasks.lock().unwrap().idle_watcher.is_some());
    assert!(
        session
            .front_tasks
            .lock()
            .unwrap()
            .delegation_watcher
            .is_some()
    );

    // v1 `close()` runs this teardown: go through the session's own `close` (VO3a-4
    // `close_impl` calls `close_front`).
    VoiceSessionApi::close(&session).await.unwrap();
    assert!(session.state.lock().await.closed);
    assert!(session.state.lock().await.interrupted);
    assert!(!session.front_conversation.existing_lane().await);
    {
        let tasks = session.front_tasks.lock().unwrap();
        assert!(tasks.idle_watcher.is_none());
        assert!(tasks.delegation_watcher.is_none());
        assert!(tasks.delegation_report_task.is_some());
        assert!(tasks.front_closed);
    }
    session.close_front().await;
}

#[tokio::test]
async fn phone_barge_cutoff_carries_unanswered_and_trims_lane_history() {
    let tmp = TempDir::new().unwrap();
    let front = spawn_front(vec![]).await;
    let transport = Arc::new(RecordingTransport::default());
    let session = make_session(
        &tmp,
        transport.clone(),
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        "phone",
        Some(&front.base),
        false,
    );
    assert!(session.front_conversation.check_health().await);
    session
        .front_conversation
        .set_lane_history(&[
            json!({"role": "user", "content": "before こんにちは"}),
            json!({"role": "assistant", "content": "やあ"}),
            json!({"role": "user", "content": "続き こんにちは"}),
            json!({"role": "assistant", "content": "earlier reply"}),
        ])
        .await;
    let now = monotonic_secs();
    {
        let mut state = session.state.lock().await;
        state.playback_end_at = now + 10.0;
        state.audio_buffer = speech_pcm(4000);
        state.last_turn_text = "こんにちは".to_string();
        state.last_turn_at = now;
        let mut turn = VoiceTurnTiming::new(now);
        turn.delegation_counter_at_start = 0;
        state.active_turn = Some(turn);
    }
    session.cut_off_playing_reply().await.unwrap();
    assert_eq!(
        transport.events().last().unwrap(),
        &json!({"type": "barge_verdict", "interrupt": true})
    );
    let state = session.state.lock().await;
    assert_eq!(state.playback_end_at, 0.0);
    assert_eq!(state.last_turn_text, "");
    assert_eq!(state.carry_transcript, "こんにちは");
    assert!(state.carry_at > 0.0);
    drop(state);
    let history = session.front_conversation.lane_history().await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1]["content"], "やあ");

    // Silence and already-ended playback are no-ops.
    {
        let mut state = session.state.lock().await;
        state.playback_end_at = monotonic_secs() + 10.0;
        state.audio_buffer = vec![0u8; 4000];
        state.last_turn_text = "こんにちは".to_string();
    }
    session.cut_off_playing_reply().await.unwrap();
    assert_eq!(transport.events().len(), 1);
}

async fn wait_for_filler_files(paths: &[PathBuf]) {
    for _ in 0..200 {
        if paths.iter().all(|path| path.is_file()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("filler cache files were not created: {paths:?}");
}

#[tokio::test]
async fn phone_filler_cache_prepares_skips_valid_and_sends_cached_wav() {
    let tmp = TempDir::new().unwrap();
    let phrases = [
        t("phone.voice_filler_1", &[]),
        t("phone.voice_filler_2", &[]),
        t("phone.voice_filler_3", &[]),
    ];
    assert!(phrases.iter().all(|phrase| !phrase.is_empty()));

    // Compute cache paths with a non-whole provider and pre-populate one valid WAV.
    let transport_pre = Arc::new(RecordingTransport::default());
    let pre = make_session(
        &tmp,
        transport_pre,
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        "phone",
        None,
        false,
    );
    let pre_path: PathBuf = pre.voice_filler_cache_path(&phrases[0]);
    assert!(pre_path.starts_with(tmp.path().join("cache").join("voice_fillers")));
    assert!(pre_path.extension().is_some_and(|ext| ext == "wav"));
    let marker = valid_wav(2.0);
    std::fs::create_dir_all(pre_path.parent().unwrap()).unwrap();
    std::fs::write(&pre_path, &marker).unwrap();

    let transport = Arc::new(RecordingTransport::default());
    let tts = Arc::new(WavTts::new(true));
    let session = make_session(
        &tmp,
        transport.clone(),
        tts.clone(),
        noop_chat(),
        "phone",
        None,
        false,
    );
    let paths: Vec<PathBuf> = phrases
        .iter()
        .map(|phrase| session.voice_filler_cache_path(phrase))
        .collect();
    wait_for_filler_files(&paths).await;
    assert_eq!(std::fs::read(&pre_path).unwrap(), marker);
    assert_eq!(
        tts.calls().len(),
        phrases.len() - 1,
        "pre-populated valid WAV should not be re-synthesized"
    );
    for path in &paths {
        let audio = std::fs::read(path).unwrap();
        assert!(wav_seconds(&audio).is_some_and(|seconds| seconds > 0.0));
    }

    {
        let mut state = session.state.lock().await;
        state.active_turn = Some(VoiceTurnTiming::new(monotonic_secs()));
        state.recent_tts_text.clear();
    }
    session.maybe_send_voice_filler().await;
    let audio = transport.audio();
    assert_eq!(audio.len(), 1);
    assert!(
        paths
            .iter()
            .any(|path| std::fs::read(path).unwrap() == audio[0])
    );
    let state = session.state.lock().await;
    let turn = state.active_turn.as_ref().unwrap();
    assert!(phrases.iter().any(|phrase| phrase == &turn.filler));
    assert!(
        state
            .recent_tts_text
            .iter()
            .any(|text| text == &turn.filler)
    );
    assert!(state.playback_end_at > monotonic_secs());
}
