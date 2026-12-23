//! Voice STT (VO2): streaming LocalAgreement, turn detector, ElevenLabs
//! whole-utterance STT and local worker adapters.

pub mod elevenlabs;
pub mod local;
pub mod stream;
pub mod turn;

#[allow(unused_imports)]
pub use elevenlabs::{ElevenLabsStt, ElevenLabsSttError, pcm16_to_wav};
#[allow(unused_imports)]
pub use local::{LocalModelWorker, LocalVad, LocalWhisper, LocalWhisperConfig, WorkerConfig};
#[allow(unused_imports)]
pub use stream::{Decoder, PCM16_SAMPLE_RATE, StreamingTranscriber, Transcript, TranscriptSegment};
#[allow(unused_imports)]
pub use turn::{TurnDetector, TurnDetectorEvent, TurnEventType, TurnSession, Vad, drive_session};

#[cfg(test)]
mod golden_tests {
    use super::*;
    use anyhow::{Result, anyhow};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn fixture_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/voice_stt")
            .join(name)
    }

    fn load_fixture(name: &str) -> Value {
        let text = std::fs::read_to_string(fixture_path(name))
            .unwrap_or_else(|e| panic!("read fixture {name}: {e}"));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse fixture {name}: {e}"))
    }

    fn pattern_bytes(size: usize) -> Vec<u8> {
        (0..size).map(|i| (i % 251) as u8).collect()
    }

    #[derive(Clone)]
    struct ReplayDecoder {
        responses: Arc<Mutex<std::collections::VecDeque<Transcript>>>,
        calls: Arc<Mutex<Vec<Value>>>,
    }

    impl ReplayDecoder {
        fn new(responses: &Value) -> Self {
            let responses: Vec<Transcript> = serde_json::from_value(responses.clone())
                .expect("fixture decoder responses must deserialize as Transcript");
            Self {
                responses: Arc::new(Mutex::new(responses.into())),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl Decoder for ReplayDecoder {
        async fn decode(
            &self,
            pcm16: &[u8],
            sample_rate: u32,
            language: Option<&str>,
        ) -> Result<Transcript> {
            self.decode_with_prompt(pcm16, sample_rate, language, "")
                .await
        }

        async fn decode_with_prompt(
            &self,
            pcm16: &[u8],
            sample_rate: u32,
            language: Option<&str>,
            initial_prompt: &str,
        ) -> Result<Transcript> {
            assert_eq!(sample_rate, PCM16_SAMPLE_RATE);
            let _ = language;
            let head_hex = pcm16
                .iter()
                .take(16)
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let tail = if pcm16.len() > 16 {
                &pcm16[pcm16.len() - 16..]
            } else {
                pcm16
            };
            let tail_hex = tail
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            self.calls.lock().unwrap().push(json!({
                "pcm_len": pcm16.len(),
                "initial_prompt": initial_prompt,
                "pcm_head_hex": head_hex,
                "pcm_tail_hex": tail_hex,
            }));
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow!("unexpected decode call"))
        }
    }

    #[tokio::test]
    async fn stream_golden_matches_v1() {
        let fixture = load_fixture("stream.json");
        let tables = &fixture["tables"];

        for case in tables["common_prefix"].as_array().unwrap() {
            assert_eq!(
                stream::common_prefix(
                    case["left"].as_str().unwrap(),
                    case["right"].as_str().unwrap()
                ),
                case["expected"].as_str().unwrap(),
                "common_prefix case {case}"
            );
        }
        for case in tables["local_agreement"].as_array().unwrap() {
            assert_eq!(
                stream::local_agreement(
                    case["previous"].as_str().unwrap(),
                    case["current"].as_str().unwrap(),
                    case["committed"].as_str().unwrap()
                ),
                case["expected"].as_str().unwrap(),
                "local_agreement case {case}"
            );
        }
        for case in tables["bytes_trimmed_for_prefix"].as_array().unwrap() {
            let segments: Vec<TranscriptSegment> =
                serde_json::from_value(case["segments"].clone()).unwrap();
            assert_eq!(
                stream::bytes_trimmed_for_prefix(
                    &segments,
                    case["prefix_text"].as_str().unwrap(),
                    case["bytes_per_sec"].as_u64().unwrap() as usize
                ),
                case["expected"].as_u64().unwrap() as usize,
                "bytes_trimmed_for_prefix case {case}"
            );
        }
        for case in tables["remove_suffix_prefix_overlap"].as_array().unwrap() {
            assert_eq!(
                stream::remove_suffix_prefix_overlap(
                    case["left"].as_str().unwrap(),
                    case["right"].as_str().unwrap(),
                    case["max_overlap"].as_u64().unwrap() as usize
                ),
                case["expected"].as_str().unwrap(),
                "remove_suffix_prefix_overlap case {case}"
            );
        }

        let scenario = &fixture["scenario"];
        let params = &scenario["params"];
        let decoder = ReplayDecoder::new(&scenario["decoder_responses"]);
        let transcriber = StreamingTranscriber::with_params(
            decoder.clone(),
            params["sample_rate"].as_u64().unwrap() as u32,
            params["max_buffer_seconds"].as_f64().unwrap(),
            params["decode_min_sec"].as_f64().unwrap(),
            params["min_audio_seconds"].as_f64().unwrap(),
        );
        let mut steps = Vec::new();
        for operation in scenario["operations"].as_array().unwrap() {
            let op = operation["op"].as_str().unwrap();
            let step = match op {
                "feed" => {
                    let size = operation["size"].as_u64().unwrap() as usize;
                    let ready = transcriber.feed(&pattern_bytes(size));
                    json!({
                        "op": "feed",
                        "size": size,
                        "ready": ready,
                        "committed": transcriber.committed(),
                        "has_content": transcriber.has_content(),
                        "last_language": transcriber.last_language(),
                    })
                }
                "run_decode" => {
                    let result = transcriber.run_decode().await.unwrap();
                    json!({
                        "op": "run_decode",
                        "result": result,
                        "committed": transcriber.committed(),
                        "has_content": transcriber.has_content(),
                        "last_language": transcriber.last_language(),
                    })
                }
                "finalize" => {
                    let result = transcriber.finalize().await.unwrap();
                    json!({
                        "op": "finalize",
                        "result": result,
                        "committed": transcriber.committed(),
                        "has_content": transcriber.has_content(),
                        "last_language": transcriber.last_language(),
                    })
                }
                "reset" => {
                    transcriber.reset();
                    json!({
                        "op": "reset",
                        "committed": transcriber.committed(),
                        "has_content": transcriber.has_content(),
                        "last_language": transcriber.last_language(),
                    })
                }
                other => panic!("unknown stream op {other}"),
            };
            steps.push(step);
        }
        assert_eq!(Value::Array(steps), scenario["output"]["steps"]);
        let decode_calls = decoder.calls.lock().unwrap().clone();
        assert_eq!(
            Value::Array(decode_calls),
            scenario["output"]["decode_calls"]
        );
    }

    fn frame_bytes(tag: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(turn::FRAME_BYTES);
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&vec![(tag & 0xFF) as u8; 1020]);
        out
    }

    struct ReplayVad {
        probabilities: HashMap<u32, f32>,
    }

    impl Vad for ReplayVad {
        async fn speech_probability(&self, frame: &[u8], sample_rate: u32) -> Result<f32> {
            assert_eq!(sample_rate, turn::SAMPLE_RATE);
            assert_eq!(frame.len(), turn::FRAME_BYTES);
            let tag_bytes: [u8; 4] = frame[..4].try_into().unwrap();
            let tag = u32::from_le_bytes(tag_bytes);
            assert_eq!(frame, frame_bytes(tag).as_slice(), "frame layout tag {tag}");
            self.probabilities
                .get(&tag)
                .copied()
                .ok_or_else(|| anyhow!("missing probability for tag {tag}"))
        }
    }

    fn event_to_value(event: TurnDetectorEvent) -> Value {
        let audio_b64 = event.audio.as_ref().map(|audio| STANDARD.encode(audio));
        json!({"type": event.kind, "audio_b64": audio_b64})
    }

    #[tokio::test]
    async fn turn_golden_matches_v1() {
        let fixture = load_fixture("turn.json");
        assert_eq!(
            fixture["frame_layout"].as_str().unwrap(),
            "tag_u32_le_then_1020_bytes_tag_mod_256"
        );
        let inputs = fixture["inputs"]["scenarios"].as_array().unwrap();
        let outputs = fixture["output"]["scenarios"].as_array().unwrap();
        assert_eq!(inputs.len(), outputs.len());
        for (input, expected) in inputs.iter().zip(outputs) {
            assert_eq!(input["name"], expected["name"]);
            let probabilities: HashMap<u32, f32> = input["operations"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|op| op["op"] == "feed_frame")
                .map(|op| {
                    (
                        op["tag"].as_u64().unwrap() as u32,
                        op["prob"].as_f64().unwrap() as f32,
                    )
                })
                .collect();
            let clock = Arc::new(Mutex::new(0.0_f64));
            let clock_for_detector = Arc::clone(&clock);
            let mut detector = TurnDetector::with_clock(ReplayVad { probabilities }, move || {
                *clock_for_detector.lock().unwrap()
            })
            .with_redemption_ms(input["redemption_ms"].as_i64().unwrap());
            let mut steps = Vec::new();
            for operation in input["operations"].as_array().unwrap() {
                let op = operation["op"].as_str().unwrap();
                let clock_ms = operation["clock_ms"].as_i64().unwrap();
                *clock.lock().unwrap() = clock_ms as f64 / 1000.0;
                let events = match op {
                    "feed_frame" => {
                        let tag = operation["tag"].as_u64().unwrap() as u32;
                        detector
                            .feed(&frame_bytes(tag))
                            .await
                            .unwrap()
                            .into_iter()
                            .map(event_to_value)
                            .collect::<Vec<_>>()
                    }
                    "set_playback_active" => {
                        detector.set_playback_active(operation["active"].as_bool().unwrap());
                        Vec::new()
                    }
                    "resolve_barge_verdict" => {
                        detector.resolve_barge_verdict(operation["interrupt"].as_bool().unwrap());
                        Vec::new()
                    }
                    "reset" => {
                        detector.reset();
                        Vec::new()
                    }
                    other => panic!("unknown turn op {other}"),
                };
                let mut step = serde_json::Map::new();
                for (key, value) in operation.as_object().unwrap() {
                    if key != "op" && key != "prob" {
                        step.insert(key.clone(), value.clone());
                    }
                }
                step.insert("op".to_string(), json!(op));
                step.insert("events".to_string(), Value::Array(events));
                step.insert(
                    "playback_active".to_string(),
                    json!(detector.is_playback_active()),
                );
                step.insert(
                    "playback_ended_at_ms".to_string(),
                    json!(
                        detector
                            .playback_ended_at
                            .map(|ended| (ended * 1000.0).round() as i64)
                    ),
                );
                steps.push(Value::Object(step));
            }
            assert_eq!(
                Value::Array(steps),
                expected["steps"],
                "scenario {}",
                input["name"]
            );
        }
    }

    #[derive(Debug)]
    struct CapturedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    async fn handle_connection(
        mut stream: TcpStream,
        status: u16,
        response_body: Vec<u8>,
    ) -> Result<CapturedRequest> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(anyhow!("connection closed before request headers"));
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                break pos;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = head.split("\r\n");
        let request_line = lines
            .next()
            .ok_or_else(|| anyhow!("missing request line"))?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buf.len() < body_start + content_length {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        if buf.len() < body_start + content_length {
            return Err(anyhow!("incomplete request body"));
        }
        let body = buf[body_start..body_start + content_length].to_vec();
        let reason = match status {
            200 => "OK",
            422 => "Unprocessable Entity",
            500 => "Internal Server Error",
            _ => "Status",
        };
        let mut response = Vec::new();
        response.extend_from_slice(format!("HTTP/1.1 {status} {reason}\r\n").as_bytes());
        response.extend_from_slice(b"Content-Type: application/json; charset=utf-8\r\n");
        response
            .extend_from_slice(format!("Content-Length: {}\r\n", response_body.len()).as_bytes());
        response.extend_from_slice(b"Connection: close\r\n\r\n");
        response.extend_from_slice(&response_body);
        stream.write_all(&response).await?;
        stream.flush().await?;
        Ok(CapturedRequest {
            method,
            path,
            headers,
            body,
        })
    }

    async fn start_fake_server(
        status: u16,
        body: Vec<u8>,
    ) -> (String, tokio::task::JoinHandle<Result<CapturedRequest>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            handle_connection(stream, status, body).await
        });
        (format!("http://{addr}/v1/speech-to-text"), handle)
    }

    fn extract_header_quoted(header: &str, key: &str) -> Option<String> {
        for part in header.split(';') {
            let part = part.trim();
            if let Some(rest) = part.strip_prefix(&format!("{key}=")) {
                return Some(rest.trim().trim_matches('"').to_string());
            }
        }
        None
    }

    fn parse_multipart(body: &[u8], boundary: &str) -> Vec<Value> {
        let prefix = format!("--{boundary}\r\n").into_bytes();
        assert!(
            body.starts_with(&prefix),
            "multipart body lacks opening boundary: {}",
            String::from_utf8_lossy(body)
        );
        let mut rest = &body[prefix.len()..];
        let terminator = format!("\r\n--{boundary}").into_bytes();
        let mut parts = Vec::new();
        loop {
            let header_end =
                find_subslice(rest, b"\r\n\r\n").expect("multipart part lacks header terminator");
            let headers_blob = std::str::from_utf8(&rest[..header_end]).unwrap();
            rest = &rest[header_end + 4..];
            let terminator_at =
                find_subslice(rest, &terminator).expect("multipart part lacks closing boundary");
            let content = &rest[..terminator_at];
            rest = &rest[terminator_at + terminator.len()..];
            let mut headers = HashMap::new();
            for line in headers_blob.split("\r\n") {
                let (name, value) = line.split_once(':').expect("multipart header colon");
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
            let disposition = headers
                .get("content-disposition")
                .expect("multipart content-disposition");
            let name = extract_header_quoted(disposition, "name").expect("multipart name");
            if let Some(filename) = extract_header_quoted(disposition, "filename") {
                let content_type = headers.get("content-type").cloned();
                parts.push(json!({
                    "name": name,
                    "filename": filename,
                    "content_type": content_type,
                    "data_b64": STANDARD.encode(content),
                }));
            } else {
                let value = std::str::from_utf8(content).unwrap().to_string();
                parts.push(json!({"name": name, "value": value}));
            }
            if rest.starts_with(b"--") {
                rest = &rest[2..];
                assert_eq!(rest, b"\r\n", "multipart body has trailing data");
                break;
            }
            assert!(
                rest.starts_with(b"\r\n"),
                "multipart boundary separator mismatch"
            );
            rest = &rest[2..];
        }
        parts
    }

    fn normalize_captured_request(raw: &CapturedRequest, api_key: &str) -> Value {
        let content_type = raw
            .headers
            .get("content-type")
            .expect("content-type header");
        let boundary = content_type
            .split_once("boundary=")
            .expect("content-type boundary")
            .1
            .trim()
            .trim_matches('"')
            .to_string();
        let content_length = raw
            .headers
            .get("content-length")
            .expect("content-length header");
        assert_eq!(content_length, &raw.body.len().to_string());
        assert_eq!(
            raw.headers.get("xi-api-key").map(String::as_str),
            Some(api_key)
        );
        let normalized_content_type = content_type.replace(&boundary, "<boundary>");
        let multipart = parse_multipart(&raw.body, &boundary);
        json!({
            "method": raw.method.clone(),
            "path": raw.path.clone(),
            "headers": {
                "content-type": normalized_content_type,
                "content-length": content_length.clone(),
                "xi-api-key": "<redacted>",
            },
            "boundary": {
                "length": boundary.len(),
                "is_hex": boundary.chars().all(|c| c.is_ascii_hexdigit()),
            },
            "multipart": multipart,
        })
    }

    #[tokio::test]
    async fn elevenlabs_golden_matches_v1() {
        let fixture = load_fixture("elevenlabs.json");
        let inputs = &fixture["inputs"];
        let api_key = inputs["api_key"].as_str().unwrap();
        let audio = STANDARD
            .decode(inputs["audio_b64"].as_str().unwrap())
            .unwrap();
        let case_inputs = inputs["cases"].as_array().unwrap();
        let case_outputs = fixture["output"]["cases"].as_array().unwrap();
        assert_eq!(case_inputs.len(), case_outputs.len());
        for (case, expected) in case_inputs.iter().zip(case_outputs) {
            assert_eq!(case["name"], expected["name"]);
            let status = case["response"]["status"].as_u64().unwrap() as u16;
            let body = case["response"]["body"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec();
            let (url, handle) = start_fake_server(status, body).await;
            let resolver_key = api_key.to_string();
            let keyterms: Vec<String> = case["keyterms"]
                .as_array()
                .unwrap()
                .iter()
                .map(|term| term.as_str().unwrap().to_string())
                .collect();
            let stt = ElevenLabsStt::new(crate::rt::voice::tts::ProviderContext::new(
                "/nonexistent/animaworks-stt-test-data",
                std::collections::BTreeMap::new(),
            ))
            .with_model_id(case["model_id"].as_str().unwrap())
            .with_language(case["language"].as_str().unwrap())
            .with_keyterms(keyterms)
            .with_timeout(case["timeout"].as_f64().unwrap())
            .with_api_url(url)
            .with_api_key_resolver(move || Ok(resolver_key.clone()));
            let (result, error) = match case["call"].as_str().unwrap() {
                "transcribe" => match stt.transcribe_buffer(&audio).await {
                    Ok(transcript) => (serde_json::to_value(transcript).unwrap(), Value::Null),
                    Err(error) => (Value::Null, json!(error.to_string())),
                },
                "diarize" => match stt.diarize_async(&audio).await {
                    Ok(value) => (value, Value::Null),
                    Err(error) => (Value::Null, json!(error.to_string())),
                },
                other => panic!("unknown ElevenLabs call {other}"),
            };
            let raw = handle.await.unwrap().unwrap();
            let request = normalize_captured_request(&raw, api_key);
            assert_eq!(request, expected["request"], "request {}", case["name"]);
            assert_eq!(result, expected["result"], "result {}", case["name"]);
            assert_eq!(error, expected["error"], "error {}", case["name"]);
        }
    }
}
