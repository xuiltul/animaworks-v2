use super::*;

fn parse_sse(body: &str) -> Vec<(String, Value)> {
    body.split("\n\n")
        .filter_map(|block| {
            let mut event = None;
            let mut data = None;
            for line in block.lines() {
                if let Some(v) = line.strip_prefix("event: ") {
                    event = Some(v.to_string());
                }
                if let Some(v) = line.strip_prefix("data: ") {
                    data = Some(v.to_string());
                }
            }
            match (event, data) {
                (Some(event), Some(data)) => {
                    let value = serde_json::from_str(&data).unwrap_or(Value::String(data));
                    Some((event, value))
                }
                _ => None,
            }
        })
        .collect()
}

fn response_id_from_sse(body: &str) -> String {
    let events = parse_sse(body);
    events
        .first()
        .and_then(|(_, v)| v.get("response_id").and_then(Value::as_str))
        .expect("stream_start response_id")
        .to_string()
}

fn json_body(value: &Value) -> Option<Vec<u8>> {
    Some(serde_json::to_vec(value).unwrap())
}

#[tokio::test]
async fn fake_backend_plain_emotion_notification_and_progress() {
    let script = Arc::new(Mutex::new(vec![
        json!({"kind": "chunk", "value": {"type": "notification_sent", "data": {"title": "n"}}}),
        json!({"kind": "chunk", "value": {"type": "text_delta", "text": "Hello"}}),
        json!({
            "kind": "chunk",
            "value": {
                "type": "cycle_done",
                "cycle_result": {
                    "summary": "Hello<!-- emotion: {\"emotion\": \"smile\"} -->",
                    "thinking_text": "internal",
                    "tool_call_records": [{"tool_name": "Bash"}],
                    "extra_key": "kept",
                }
            }
        }),
    ]));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let body = json!({"message": "hi", "intent": "chat"});
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&body),
            &[],
        )
        .await;
    let (status, content_type, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "text/event-stream; charset=utf-8");
    let events = parse_sse(&text);
    let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(names, vec!["stream_start", "text_delta", "done"]);
    let done = &events[2].1;
    assert_eq!(done["summary"], "Hello");
    assert_eq!(done["emotion"], "smile");
    assert_eq!(done["thinking_summary"], "internal");
    assert_eq!(done["extra_key"], "kept");
    assert!(done.get("tool_call_records").is_none());

    let response_id = response_id_from_sse(&text);
    let resp = fixture
        .request(
            "GET",
            &format!("/api/animas/alice/stream/{response_id}/progress"),
            None,
            &[],
        )
        .await;
    let (status, _, progress_text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    let progress: Value = serde_json::from_str(&progress_text).unwrap();
    assert_eq!(progress["response_id"], response_id);
    assert_eq!(progress["status"], "complete");
    assert_eq!(progress["full_text"], "Hello");
    assert_eq!(progress["emotion"], "smile");
    assert_eq!(progress["event_count"], 3);

    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["anima_name"], "alice");
    assert_eq!(calls[0]["method"], "process_message");
    assert_eq!(calls[0]["params"]["message"], "hi");
    assert_eq!(calls[0]["params"]["from_person"], "owner");
    assert_eq!(calls[0]["params"]["stream"], true);
}

#[tokio::test]
async fn fake_backend_tool_events_update_progress_history() {
    let script = Arc::new(Mutex::new(vec![
        json!({"kind": "chunk", "value": {"type": "text_delta", "text": "tool run"}}),
        json!({
            "kind": "chunk",
            "value": {
                "type": "tool_start",
                "tool_name": "Bash",
                "tool_id": "call-1",
                "input": {"command": "ls -la", "count": 2}
            }
        }),
        json!({
            "kind": "chunk",
            "value": {"type": "tool_detail", "tool_id": "call-1", "tool_name": "Bash", "detail": "listing"}
        }),
        json!({
            "kind": "chunk",
            "value": {
                "type": "tool_end",
                "tool_id": "call-1",
                "tool_name": "Bash",
                "record": {"result_summary": "ok", "input_summary": "ls -la", "is_error": false}
            }
        }),
        json!({
            "kind": "chunk",
            "value": {"type": "cycle_done", "cycle_result": {"summary": "done", "emotion": "neutral"}}
        }),
    ]));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&json!({"message": "run tools"})),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    let events = parse_sse(&text);
    assert_eq!(
        events.iter().map(|(e, _)| e.as_str()).collect::<Vec<_>>(),
        vec![
            "stream_start",
            "text_delta",
            "tool_start",
            "tool_detail",
            "tool_end",
            "done"
        ]
    );
    assert_eq!(events[2].1["input_summary"], "ls -la");
    assert_eq!(events[3].1["detail"], "listing");
    assert_eq!(events[4].1["tool_id"], "call-1");
    assert_eq!(events[4].1["result_summary"], "ok");
    assert_eq!(events[4].1["input_summary"], "ls -la");
    assert!(events[4].1.get("is_error").is_none());

    let response_id = response_id_from_sse(&text);
    let resp = fixture
        .request(
            "GET",
            &format!("/api/animas/alice/stream/{response_id}/progress"),
            None,
            &[],
        )
        .await;
    let (_, _, progress_text) = Fixture::response_text(resp).await;
    let progress: Value = serde_json::from_str(&progress_text).unwrap();
    assert_eq!(progress["full_text"], "done");
    assert_eq!(progress["tool_history"].as_array().unwrap().len(), 1);
    let entry = &progress["tool_history"][0];
    assert_eq!(entry["tool_id"], "call-1");
    assert_eq!(entry["detail"], "listing");
    assert_eq!(entry["completed"], true);
    assert_eq!(entry["result_summary"], "ok");
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fake_backend_error_item_and_timeout() {
    let script = Arc::new(Mutex::new(vec![
        json!({"kind": "error", "message": "runner exploded"}),
    ]));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&json!({"message": "error item"})),
            &[],
        )
        .await;
    let (_, _, text) = Fixture::response_text(resp).await;
    let events = parse_sse(&text);
    assert_eq!(events.last().unwrap().0, "error");
    assert_eq!(events.last().unwrap().1["code"], "IPC_ERROR");
    assert_eq!(
        events.last().unwrap().1["message"],
        "Stream error: runner exploded"
    );

    *script.lock().unwrap() = vec![json!({"kind": "raise_timeout"})];
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&json!({"message": "timeout"})),
            &[],
        )
        .await;
    let (_, _, text) = Fixture::response_text(resp).await;
    let events = parse_sse(&text);
    assert_eq!(events.last().unwrap().0, "error");
    assert_eq!(events.last().unwrap().1["code"], "IPC_TIMEOUT");
    assert_eq!(
        events.last().unwrap().1["message"],
        Value::String(t("chat.timeout", &[]))
    );
}

#[tokio::test]
async fn fake_backend_browser_disconnect_then_resume_from_event_id() {
    let notify = Arc::new(tokio::sync::Notify::new());
    let backend: ChatBackend = {
        let notify = notify.clone();
        Arc::new(move |_name, _method, _params, tx| {
            let notify = notify.clone();
            Box::pin(async move {
                tx.send(IpcItem::Chunk(
                    json!({"type": "text_delta", "text": "partial"}),
                ))
                .await
                .map_err(|_| anyhow::anyhow!("receiver closed"))?;
                notify.notified().await;
                tx.send(IpcItem::Chunk(json!({
                    "type": "cycle_done",
                    "cycle_result": {
                        "summary": "partial done<!-- emotion: {\"emotion\": \"smile\"} -->"
                    }
                })))
                .await
                .map_err(|_| anyhow::anyhow!("receiver closed"))?;
                Ok(())
            })
        })
    };
    let fixture = Fixture::new(Some(backend));
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&json!({"message": "first"})),
            &[],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body_stream = resp.into_body().into_data_stream();
    let mut initial = String::new();
    while !initial.contains("event: text_delta") {
        let chunk = body_stream.next().await.unwrap().unwrap();
        initial.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    let response_id = response_id_from_sse(&initial);
    drop(body_stream);

    let resp = fixture
        .request("GET", "/api/animas/alice/stream/active", None, &[])
        .await;
    let (_, _, active_text) = Fixture::response_text(resp).await;
    let active: Value = serde_json::from_str(&active_text).unwrap();
    assert_eq!(active["active"], true);
    assert_eq!(active["response_id"], response_id);
    assert_eq!(active["status"], "streaming");
    assert_eq!(active["full_text"], "partial");

    notify.notify_one();
    let resume_body = json!({
        "message": "resume please",
        "resume": response_id,
        "last_event_id": format!("{response_id}:0")
    });
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&resume_body),
            &[],
        )
        .await;
    let (status, content_type, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "text/event-stream; charset=utf-8");
    let events = parse_sse(&text);
    assert_eq!(
        events.iter().map(|(e, _)| e.as_str()).collect::<Vec<_>>(),
        vec!["text_delta", "done"]
    );
    assert_eq!(events[1].1["summary"], "partial done");
    assert_eq!(events[1].1["emotion"], "smile");
    assert!(!text.contains("stream_start"));

    let resp = fixture
        .request("GET", "/api/animas/alice/stream/active", None, &[])
        .await;
    let (_, _, active_text) = Fixture::response_text(resp).await;
    assert_eq!(active_text, r#"{"active":false}"#);
}

#[tokio::test]
async fn two_streams_on_one_anima_are_independent() {
    let backend: ChatBackend = Arc::new(move |_name, _method, params, tx| {
        let message = params["message"].as_str().unwrap_or("").to_string();
        Box::pin(async move {
            tx.send(IpcItem::Chunk(
                json!({"type": "text_delta", "text": format!("echo:{message}")}),
            ))
            .await
            .map_err(|_| anyhow::anyhow!("receiver closed"))?;
            tx.send(IpcItem::Chunk(json!({
                "type": "cycle_done",
                "cycle_result": {"summary": format!("done:{message}"), "emotion": "neutral"}
            })))
            .await
            .map_err(|_| anyhow::anyhow!("receiver closed"))?;
            Ok(())
        })
    });
    let fixture = Fixture::new(Some(backend));
    let body_one = json!({"message": "one"});
    let body_two = json!({"message": "two"});
    let (resp_one, resp_two) = tokio::join!(
        fixture.request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&body_one),
            &[]
        ),
        fixture.request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&body_two),
            &[]
        )
    );
    let ((status_one, _, text_one), (status_two, _, text_two)) = tokio::join!(
        Fixture::response_text(resp_one),
        Fixture::response_text(resp_two)
    );
    assert_eq!(status_one, StatusCode::OK);
    assert_eq!(status_two, StatusCode::OK);
    let id_one = response_id_from_sse(&text_one);
    let id_two = response_id_from_sse(&text_two);
    assert_ne!(id_one, id_two);
    assert!(text_one.contains("echo:one"));
    assert!(text_one.contains("done:one"));
    assert!(!text_one.contains("echo:two"));
    assert!(text_two.contains("echo:two"));
    assert!(text_two.contains("done:two"));
    assert!(!text_two.contains("echo:one"));

    for (id, expected) in [(&id_one, "done:one"), (&id_two, "done:two")] {
        let resp = fixture
            .request(
                "GET",
                &format!("/api/animas/alice/stream/{id}/progress"),
                None,
                &[],
            )
            .await;
        let (status, _, progress_text) = Fixture::response_text(resp).await;
        assert_eq!(status, StatusCode::OK);
        let progress: Value = serde_json::from_str(&progress_text).unwrap();
        assert_eq!(progress["response_id"], id.as_str());
        assert_eq!(progress["full_text"], expected);
    }
    let fixture_has_tmp = fixture.tmp.path().exists();
    assert!(fixture_has_tmp);
}

#[tokio::test]
async fn files_and_images_are_saved_and_forwarded() {
    let script = Arc::new(Mutex::new(vec![json!({
        "kind": "done",
        "result": {"response": "saved", "cycle_result": {"summary": "attachments saved", "emotion": "neutral"}}
    })]));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let image_b64 = base64::engine::general_purpose::STANDARD.encode(b"png-bytes");
    let file_b64 = base64::engine::general_purpose::STANDARD.encode(b"small note body\n");
    let body = json!({
        "message": "see attachments",
        "intent": "attach",
        "thread_id": "thread-files",
        "images": [{"data": image_b64, "media_type": "image/png"}],
        "files": [{"name": "notes.txt", "media_type": "text/plain", "data": file_b64}]
    });
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&body),
            &[],
        )
        .await;
    let (status, _, text) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    let events = parse_sse(&text);
    assert_eq!(events[0].0, "stream_start");
    assert_eq!(
        events[0].1["files"],
        json!([{
            "name": "notes.txt",
            "path": "attachments/20261220_120000_0_notes.txt",
            "size": 16,
            "media_type": "text/plain"
        }])
    );
    let attachments = fixture.data.join("animas/alice/attachments");
    assert_eq!(
        fs::read(attachments.join("20261220_120000_0.png")).unwrap(),
        b"png-bytes"
    );
    assert_eq!(
        fs::read_to_string(attachments.join("20261220_120000_0_notes.txt")).unwrap(),
        "small note body\n"
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let params = &calls[0]["params"];
    assert_eq!(
        params["attachment_paths"],
        json!([
            "attachments/20261220_120000_0.png",
            "attachments/20261220_120000_0_notes.txt"
        ])
    );
    assert_eq!(params["display_message"], "see attachments");
    assert!(
        params["message"]
            .as_str()
            .unwrap()
            .contains("notes.txt（text/plain, 16 B）: attachments/20261220_120000_0_notes.txt")
    );
    assert_eq!(params["files"][0]["name"], "notes.txt");
}

#[tokio::test]
async fn sanitize_filename_long_name_with_dot_keeps_dot_suffix() {
    let script = Arc::new(Mutex::new(vec![json!({
        "kind": "done",
        "result": {"response": "ok", "cycle_result": {"summary": "ok", "emotion": "neutral"}}
    })]));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fixture = Fixture::new(Some(scripted_backend(script.clone(), calls.clone())));
    let long_name = format!("{}.", "a".repeat(121));
    let file_b64 = base64::engine::general_purpose::STANDARD.encode(b"x");
    let body = json!({
        "message": "long",
        "files": [{"name": long_name, "media_type": "text/plain", "data": file_b64}]
    });
    let resp = fixture
        .request(
            "POST",
            "/api/animas/alice/chat/stream",
            json_body(&body),
            &[],
        )
        .await;
    let (status, _, _) = Fixture::response_text(resp).await;
    assert_eq!(status, StatusCode::OK);
    let expected_name = format!("{}.", "a".repeat(119));
    assert_eq!(expected_name.chars().count(), 120);
    let saved = fixture
        .data
        .join("animas/alice/attachments")
        .join(format!("20261220_120000_0_{expected_name}"));
    assert_eq!(fs::read(&saved).unwrap(), b"x");
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0]["params"]["files"][0]["name"], expected_name);
    // Keep `app` alive and touch it for registry assertions available to other tests.
    assert!(fixture.app.chat.backend.is_some());
}
