//! WP rt-voice VO3b-2b: tests for the meeting hooks wired into `VoiceSession`.

use super::session::{VoiceSession, VoiceSessionApi, VoiceSessionParams};
use super::session_meeting::{
    MEETING_LABEL_WAIT_SEC, MEETING_SCREEN_MAX_B64, MEETING_SCREEN_TYPES,
};
use super::session_tests::{
    ChatCalls, FakeTts, RecordingTransport, ScriptedStt, noop_chat, scripted_chat, speech_pcm,
    transcript, wav_header,
};
use crate::rt::config::VoiceConfig;
use crate::rt::voice::meeting::{MeetingClock, MeetingSettings, VoiceMeeting};
use crate::rt::voice::session::VoiceTransport;
use crate::rt::voice::tts::TtsProvider;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const ANIMA: &str = "test-anima";

fn fixed_clock() -> MeetingClock {
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00+09:00").unwrap();
    Arc::new(move || now)
}

fn meeting_settings(meeting_id: &str) -> MeetingSettings {
    let mut query = HashMap::new();
    query.insert("wake".to_string(), "テスト".to_string());
    let mut settings = MeetingSettings::from_query(ANIMA, &query, None);
    settings.meeting_id = meeting_id.to_string();
    settings.resume_grace_seconds = 0.0;
    settings
}

fn new_meeting(tmp: &tempfile::TempDir, meeting_id: &str) -> Arc<VoiceMeeting> {
    let dir = tmp.path().join("run").join("voice-meetings");
    std::fs::create_dir_all(&dir).unwrap();
    VoiceMeeting::new_with_inject(meeting_settings(meeting_id), None, fixed_clock(), Some(dir))
}

fn session_with_meeting(
    transport: Arc<dyn VoiceTransport>,
    stt: Arc<ScriptedStt>,
    tts: Arc<dyn TtsProvider>,
    chat: crate::web_chat::ChatBackend,
    animas_dir: PathBuf,
    meeting: Arc<VoiceMeeting>,
) -> VoiceSession {
    let params = VoiceSessionParams::new(
        ANIMA.to_string(),
        transport,
        stt,
        tts,
        chat,
        animas_dir,
        VoiceConfig::default(),
        "web",
        "human",
        None,
        None,
    )
    .with_meeting(meeting);
    VoiceSession::new(params)
}

async fn wait_for_event(transport: &RecordingTransport, needle: &str) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let events = transport.events();
            if events
                .iter()
                .any(|event| event.get("type").and_then(Value::as_str) == Some(needle))
            {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("expected event before timeout")
}

#[tokio::test]
async fn transcript_tap_copies_reply_text_to_the_meeting_log() {
    let tmp = tempfile::tempdir().unwrap();
    let meeting = new_meeting(&tmp, "tap-meeting");
    let inner = Arc::new(RecordingTransport::default());
    let tap = super::session_meeting::MeetingTranscriptTap {
        inner: inner.clone(),
        meeting: meeting.clone(),
        parts: std::sync::Mutex::new(Vec::new()),
    };

    tap.send_event(json!({"type": "response_start"}))
        .await
        .unwrap();
    tap.send_event(json!({"type": "response_text", "text": "こんにちは。"}))
        .await
        .unwrap();
    tap.send_event(json!({"type": "response_text", "text": null}))
        .await
        .unwrap();
    tap.send_event(json!({"type": "response_text", "text": "今日はいい天気です。"}))
        .await
        .unwrap();
    tap.send_event(json!({"type": "response_done", "emotion": "neutral"}))
        .await
        .unwrap();

    assert_eq!(inner.events().len(), 5);
    let lines = meeting.conversation();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].speaker, meeting.settings.display_name);
    assert_eq!(lines[0].text, "こんにちは。今日はいい天気です。");

    // An empty reply is not logged.
    tap.send_event(json!({"type": "response_start"}))
        .await
        .unwrap();
    tap.send_event(json!({"type": "response_text", "text": "  "}))
        .await
        .unwrap();
    tap.send_event(json!({"type": "response_done"}))
        .await
        .unwrap();
    assert_eq!(meeting.conversation().len(), 1);
}

#[tokio::test]
async fn meeting_mention_logs_transcript_without_replying() {
    let tmp = tempfile::tempdir().unwrap();
    let animas_dir = tmp.path().join("animas");
    let meeting = new_meeting(&tmp, "mention-meeting");
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(
        false,
        vec![transcript("雑談をしています")],
    ));
    let chat_calls = Arc::new(ChatCalls::default());
    let chat = scripted_chat(chat_calls.clone(), vec![], json!({}));
    let session = session_with_meeting(
        transport.clone(),
        stt.clone(),
        Arc::new(FakeTts::new(false, true)),
        chat,
        animas_dir,
        meeting.clone(),
    );

    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();
    let events = wait_for_event(&transport, "transcript").await;
    assert_eq!(
        events[0],
        json!({"type": "transcript", "text": "雑談をしています"})
    );

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(chat_calls.calls().is_empty());
    assert_eq!(stt.calls().len(), 1);
    assert_eq!(meeting.conversation().len(), 1);
    assert_eq!(meeting.conversation()[0].text, "雑談をしています");
    session.close().await.unwrap();
}

#[tokio::test]
async fn meeting_call_acknowledges_and_replies_with_screen_image() {
    let tmp = tempfile::tempdir().unwrap();
    let animas_dir = tmp.path().join("animas");
    let meeting = new_meeting(&tmp, "screen-meeting");
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("テスト")]));
    let tts = Arc::new(FakeTts::new(false, true));
    let chat_calls = Arc::new(ChatCalls::default());
    let chat = scripted_chat(
        chat_calls.clone(),
        vec![json!({"type": "text_delta", "text": "画面を確認しました。"})],
        json!({"cycle_result": {"emotion": "happy"}}),
    );
    let session = session_with_meeting(
        transport.clone(),
        stt,
        tts.clone(),
        chat,
        animas_dir.clone(),
        meeting.clone(),
    );

    let filler = session.voice_filler_cache_path("はい");
    std::fs::create_dir_all(filler.parent().unwrap()).unwrap();
    let mut wav = wav_header(16000, 1, 2, 32);
    wav.extend_from_slice(&[0u8; 32]);
    std::fs::write(&filler, wav).unwrap();

    session.enable_meeting_screen(false);
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();

    let events = wait_for_event(&transport, "meeting_screen_request").await;
    let id = events
        .iter()
        .find(|event| event["type"] == "meeting_screen_request")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    // A bogus id is ignored, the matching answer resolves the request.
    session
        .handle_page_answer(json!({"id": "bogus"}))
        .await
        .unwrap();
    session
        .handle_page_answer(json!({"id": id, "media_type": "image/png", "data": "QUJD"}))
        .await
        .unwrap();

    let events = wait_for_event(&transport, "response_done").await;
    let kinds = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds.iter().filter(|kind| **kind == "transcript").count(),
        1
    );
    assert!(
        events
            .iter()
            .any(|event| event == &json!({"type": "tts_start", "text": "はい", "ack": true}))
    );
    assert!(
        events
            .iter()
            .any(|event| event == &json!({"type": "tts_done", "ack": true}))
    );
    assert!(events.iter().any(|event| event["type"] == "response_text"));

    let calls = chat_calls.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].2["images"],
        json!([{"data": "QUJD", "media_type": "image/png"}])
    );
    assert!(calls[0].2["message"].as_str().unwrap().contains("テスト"));
    assert_eq!(tts.calls(), vec!["画面を確認しました。"]);
    assert!(
        meeting
            .conversation()
            .iter()
            .any(|line| line.speaker == meeting.settings.display_name
                && line.text.contains("画面を確認しました。"))
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn page_requests_increment_ids_and_resolve_or_time_out() {
    let tmp = tempfile::tempdir().unwrap();
    let animas_dir = tmp.path().join("animas");
    let meeting = new_meeting(&tmp, "page-meeting");
    let transport = Arc::new(RecordingTransport::default());
    let session = session_with_meeting(
        transport.clone(),
        Arc::new(ScriptedStt::new(false, vec![])),
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        animas_dir,
        meeting,
    );

    let asker = session.clone();
    let request =
        tokio::spawn(async move { asker.ask_page(json!({"type": "meeting_chat"}), 1.0).await });
    let events = wait_for_event(&transport, "meeting_chat").await;
    let first_id = events[0]["id"].as_i64().unwrap();
    assert_eq!(first_id, 1);
    // Missing/bogus ids do not resolve the pending request.
    session.handle_page_answer(json!({})).await.unwrap();
    session
        .handle_page_answer(json!({"id": "1.5"}))
        .await
        .unwrap();
    session
        .handle_page_answer(json!({"id": false}))
        .await
        .unwrap();
    session
        .handle_page_answer(json!({"id": first_id, "result": "ok"}))
        .await
        .unwrap();
    let answer = request.await.unwrap().unwrap();
    assert_eq!(answer["result"], "ok");

    let answer = session
        .ask_page(json!({"type": "meeting_screen_request"}), 0.02)
        .await;
    assert!(answer.is_none());
    assert_eq!(transport.events()[1]["id"], json!(2));
    session.close().await.unwrap();
}

#[tokio::test]
async fn meeting_participants_and_meeting_left_update_and_close_the_meeting() {
    let tmp = tempfile::tempdir().unwrap();
    let meeting = new_meeting(&tmp, "left-meeting");
    let session = session_with_meeting(
        Arc::new(RecordingTransport::default()),
        Arc::new(ScriptedStt::new(false, vec![])),
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        tmp.path().join("animas"),
        meeting.clone(),
    );

    session
        .handle_meeting_participants(json!({
            "type": "meeting_participants",
            "participants": [{"name": "Alice", "muted": false}]
        }))
        .await
        .unwrap();
    let prompt = meeting.addressed_prompt("テスト", false, false);
    assert!(prompt.contains("Alice"));

    session.handle_meeting_left().await.unwrap();
    assert!(meeting.is_closed());
    session.close().await.unwrap();
    assert!(meeting.is_closed());
}

#[tokio::test]
async fn close_releases_the_meeting_and_clears_its_page() {
    let _registry = super::meeting::tests::REGISTRY_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let animas_dir = tmp.path().join("animas");
    let dir = tmp.path().join("run").join("voice-meetings");
    std::fs::create_dir_all(&dir).unwrap();
    let (meeting, resumed) = VoiceMeeting::attach(
        meeting_settings("close-meeting"),
        None,
        fixed_clock(),
        Some(dir),
    );
    assert!(!resumed);
    assert_eq!(meeting.attached_count(), 1);
    let session = session_with_meeting(
        Arc::new(RecordingTransport::default()),
        Arc::new(ScriptedStt::new(false, vec![])),
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        animas_dir,
        meeting.clone(),
    );
    session.enable_meeting_screen(true);
    session.close().await.unwrap();
    assert_eq!(meeting.attached_count(), 0);
    assert!(meeting.is_closed());
    const {
        assert!(MEETING_LABEL_WAIT_SEC > 0.0);
    }
    assert_eq!(MEETING_SCREEN_TYPES.len(), 3);
    assert_eq!(MEETING_SCREEN_MAX_B64, 4 * 1024 * 1024);
}
