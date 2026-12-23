use super::*;

#[test]
fn normalize_folds_width_case_and_whitespace() {
    assert_eq!(normalize(" さくら さん　？"), "さくらさん?");
    assert_eq!(normalize("ＳＡＫＵＲＡ\t\n"), "sakura");
    assert_eq!(normalize("桜井"), "桜井");
    assert_eq!(normalize(""), "");
}

#[test]
fn strings_accepts_csv_string_arrays_and_other_values() {
    assert_eq!(
        strings(&serde_json::json!(" a, b ,, c ")),
        vec!["a", "b", "c"]
    );
    assert_eq!(
        strings(&serde_json::json!([" a ", "b", "", 3, true])),
        vec!["a", "b", "3", "True"]
    );
    assert_eq!(strings(&serde_json::json!(42)), Vec::<String>::new());
    assert_eq!(strings(&serde_json::json!({"a": 1})), Vec::<String>::new());
    assert_eq!(strings(&serde_json::json!(null)), Vec::<String>::new());
}

use std::collections::HashMap;

fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn profile_from_dict_matches_v1_fields() {
    let p = MeetingProfile::from_dict(&serde_json::json!({
        "display_name": " さくら ",
        "wake_words": "さくら, 桜 ,, ",
        "wake_exclude": ["桜井", 3, ""],
        "tts": {"provider": " elevenlabs ", "voice_id": "v1"},
        "look": "anime",
        "keyterms": [" VOICE ", "meeting"],
        "greeting": " こんにちは {name} ",
        "instructions": " 丁寧に ",
        "ack": " 了解 "
    }));
    assert_eq!(p.display_name, "さくら");
    assert_eq!(p.wake_words, vec!["さくら", "桜"]);
    assert_eq!(p.wake_exclude, vec!["桜井", "3"]);
    assert_eq!(p.tts_provider, "elevenlabs");
    assert_eq!(p.tts_voice_id, "v1");
    assert_eq!(p.look, "anime");
    assert_eq!(p.keyterms, vec!["VOICE", "meeting"]);
    assert_eq!(p.greeting.as_deref(), Some("こんにちは {name}"));
    assert_eq!(p.instructions, "丁寧に");
    assert_eq!(p.ack.as_deref(), Some("了解"));
}

#[test]
fn profile_empty_greeting_and_ack_stay_some_empty() {
    let p = MeetingProfile::from_dict(&serde_json::json!({"greeting": "  ", "ack": ""}));
    assert_eq!(p.greeting.as_deref(), Some(""));
    assert_eq!(p.ack.as_deref(), Some(""));
    let missing = MeetingProfile::from_dict(&serde_json::json!({}));
    assert_eq!(missing.greeting, None);
    assert_eq!(missing.ack, None);
    assert_eq!(
        MeetingProfile::from_dict(&serde_json::json!("x")),
        MeetingProfile::default()
    );
}

#[test]
fn load_profile_reads_animas_dir_only_and_defaults_on_bad_json() {
    let dir = tempfile::tempdir().unwrap();
    let anima = dir.path().join("animas").join("sakura");
    std::fs::create_dir_all(&anima).unwrap();
    assert_eq!(
        load_meeting_profile(dir.path().join("animas").as_path(), "sakura"),
        MeetingProfile::default()
    );
    std::fs::write(
        anima.join("meeting.json"),
        r#"{"display_name":"桜","wake_words":"さくら"}"#,
    )
    .unwrap();
    let p = load_meeting_profile(dir.path().join("animas").as_path(), "sakura");
    assert_eq!(p.display_name, "桜");
    assert_eq!(p.wake_words, vec!["さくら"]);
    std::fs::write(anima.join("meeting.json"), "{bad").unwrap();
    assert_eq!(
        load_meeting_profile(dir.path().join("animas").as_path(), "sakura"),
        MeetingProfile::default()
    );
}

#[test]
fn settings_from_query_defaults_and_profile() {
    let profile = MeetingProfile {
        display_name: "桜".into(),
        wake_words: vec!["さくら".into(), "桜".into()],
        wake_exclude: vec!["桜井".into()],
        greeting: Some("ようこそ {name}".into()),
        instructions: "短く".into(),
        ack: None,
        ..Default::default()
    };
    let s = MeetingSettings::from_query("sakura", &params(&[]), Some(&profile));
    assert_eq!(s.anima_name, "sakura");
    assert_eq!(s.display_name, "桜");
    assert_eq!(s.wake_words, vec!["さくら", "桜", "sakura"]);
    assert_eq!(s.title, "会議");
    assert_eq!(s.meeting_id, "voice-bridge");
    assert_eq!(s.chunk_interval_seconds, 60.0);
    assert_eq!(s.resume_grace_seconds, 90.0);
    assert_eq!(s.chunk_max_chars, 4000);
    assert_eq!(s.context_lines, 15);
    assert_eq!(s.speaker_interval_seconds, 30.0);
    assert_eq!(s.speaker_batch_seconds, 90.0);
    assert_eq!(s.context_max_chars, 24000);
    assert_eq!(s.greeting.as_deref(), Some("ようこそ {name}"));
    assert_eq!(s.wake_exclude, vec!["桜井"]);
    assert_eq!(s.instructions, "短く");
    assert_eq!(s.ack, "はい");

    let empty_profile = MeetingProfile {
        ack: Some(String::new()),
        ..Default::default()
    };
    let s2 = MeetingSettings::from_query("sakura", &params(&[]), Some(&empty_profile));
    assert_eq!(s2.ack, "");
    assert_eq!(s2.display_name, "sakura");
    assert_eq!(s2.wake_words, vec!["sakura"]);
}

#[test]
fn settings_from_query_parses_and_clamps() {
    let s = MeetingSettings::from_query(
        "alice",
        &params(&[
            ("wake", " a , b ,a "),
            ("display_name", " Alice "),
            ("title", " Weekly "),
            ("meeting_id", " m1 "),
            ("chunk_seconds", "1"),
            ("resume_seconds", "9999"),
            ("wake_exclude", "ignored"),
        ]),
        None,
    );
    assert_eq!(s.display_name, "Alice");
    assert_eq!(s.wake_words, vec!["Alice", "a", "b", "a", "alice"]);
    assert_eq!(s.title, "Weekly");
    assert_eq!(s.meeting_id, "m1");
    assert_eq!(s.chunk_interval_seconds, 10.0);
    assert_eq!(s.resume_grace_seconds, 600.0);

    let s3 = MeetingSettings::from_query(
        "alice",
        &params(&[
            ("wake", "a"),
            ("display_name", "Alice"),
            ("chunk_seconds", "abc"),
            ("resume_seconds", "abc"),
        ]),
        None,
    );
    assert_eq!(s3.wake_words, vec!["Alice", "a", "alice"]);
    assert_eq!(s3.chunk_interval_seconds, 60.0);
    assert_eq!(s3.resume_grace_seconds, 90.0);
    let s4 = MeetingSettings::from_query(
        "alice",
        &params(&[("chunk_seconds", "6000"), ("resume_seconds", "-5")]),
        None,
    );
    assert_eq!(s4.chunk_interval_seconds, 600.0);
    assert_eq!(s4.resume_grace_seconds, 0.0);
}

#[test]
fn parse_attendees_cleans_names_and_muted() {
    assert_eq!(parse_attendees(&serde_json::json!(null)), vec![]);
    assert_eq!(parse_attendees(&serde_json::json!("x")), vec![]);
    let long_name = "あ".repeat(120);
    let list = serde_json::json!([
        {"name": " 佐藤   太郎 ", "muted": true},
        {"name": "鈴木", "muted": false},
        {"name": "高橋", "muted": "yes"},
        {"name": "   ", "muted": true},
        {"name": 123},
        "not-a-dict",
        {"name": long_name}
    ]);
    let got = parse_attendees(&list);
    assert_eq!(
        got,
        vec![
            Attendee {
                name: "佐藤 太郎".into(),
                muted: Some(true)
            },
            Attendee {
                name: "鈴木".into(),
                muted: Some(false)
            },
            Attendee {
                name: "高橋".into(),
                muted: None
            },
            Attendee {
                name: "123".into(),
                muted: None
            },
            Attendee {
                name: "あ".repeat(100),
                muted: None
            },
        ]
    );
    let many: Vec<serde_json::Value> = (0..205)
        .map(|i| serde_json::json!({"name": format!("p{i}")}))
        .collect();
    assert_eq!(parse_attendees(&serde_json::Value::Array(many)).len(), 200);
}

#[test]
fn write_private_is_0600_and_replaces() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.json");
    write_private(&path, "one").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    write_private(&path, "two").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
    assert!(!dir.path().join("session.json.tmp").exists());
}

#[test]
fn keyterms_for_orders_and_dedups() {
    let profile = MeetingProfile {
        display_name: "桜".into(),
        ..Default::default()
    };
    let settings = MeetingSettings::from_query(
        "sakura",
        &params(&[("wake", " さくら , Sakura ")]),
        Some(&profile),
    );
    assert_eq!(
        keyterms_for(&settings, [" Sakura ", "Zoom", "", "桜", "  "]),
        vec!["桜", "さくら", "Sakura", "sakura", "Zoom"]
    );
    let plain = MeetingSettings::from_query("alice", &params(&[]), None);
    assert_eq!(keyterms_for(&plain, Vec::<String>::new()), vec!["alice"]);
}

#[test]
fn constants_match_v1() {
    assert_eq!(PARTICIPANT_LABEL, "参加者");
    assert_eq!(GAP_NOTICE, "[接続断により一部欠落]");
    assert_eq!(DEFAULT_ACK, "はい");
    assert_eq!(SILENT_REPLY, "[silent]");
    assert_eq!(
        HONORIFICS,
        &["さん", "ちゃん", "くん", "君", "様", "さま", "san", "chan"]
    );
    assert_eq!(CALL_MARKS, &['ー', '~']);
    assert_eq!(CHAT_MAX_CHARS, 1000);
    assert_eq!(CHAT_WAIT_SEC, 15.0);
    assert_eq!(BOARD_MAX_CHARS, 8000);
    assert_eq!(BOARD_WAIT_SEC, 40.0);
    assert_eq!(BOARD_LOG_CHARS, 1000);
    assert_eq!(LEAVE_WAIT_SEC, 5.0);
    assert_eq!(RESTORE_MAX_AGE, Duration::from_secs(1800));
    assert_eq!(SAVE_DELAY_SEC, 2.0);
    assert_eq!(MEETING_PROFILE_FILE, "meeting.json");
}

fn profile_to_value(p: &MeetingProfile) -> serde_json::Value {
    serde_json::json!({
        "display_name": p.display_name,
        "wake_words": p.wake_words,
        "wake_exclude": p.wake_exclude,
        "tts_provider": p.tts_provider,
        "tts_voice_id": p.tts_voice_id,
        "look": p.look,
        "keyterms": p.keyterms,
        "greeting": p.greeting,
        "instructions": p.instructions,
        "ack": p.ack,
    })
}

fn settings_to_value(s: &MeetingSettings) -> serde_json::Value {
    serde_json::json!({
        "anima_name": s.anima_name,
        "display_name": s.display_name,
        "title": s.title,
        "meeting_id": s.meeting_id,
        "wake_words": s.wake_words,
        "chunk_interval_seconds": s.chunk_interval_seconds,
        "chunk_max_chars": s.chunk_max_chars,
        "context_lines": s.context_lines,
        "resume_grace_seconds": s.resume_grace_seconds,
        "speaker_interval_seconds": s.speaker_interval_seconds,
        "speaker_batch_seconds": s.speaker_batch_seconds,
        "context_max_chars": s.context_max_chars,
        "greeting": s.greeting,
        "wake_exclude": s.wake_exclude,
        "instructions": s.instructions,
        "ack": s.ack,
    })
}

fn parse_params(value: &serde_json::Value) -> HashMap<String, String> {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
        .collect()
}

fn case_profile(value: &serde_json::Value) -> Option<MeetingProfile> {
    if value.is_null() {
        None
    } else {
        Some(MeetingProfile::from_dict(value))
    }
}

fn settings_from_value(value: &serde_json::Value) -> MeetingSettings {
    MeetingSettings {
        anima_name: value["anima_name"].as_str().unwrap().to_string(),
        display_name: value["display_name"].as_str().unwrap().to_string(),
        title: value["title"].as_str().unwrap().to_string(),
        meeting_id: value["meeting_id"].as_str().unwrap().to_string(),
        wake_words: value["wake_words"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect(),
        chunk_interval_seconds: value["chunk_interval_seconds"].as_f64().unwrap(),
        chunk_max_chars: value["chunk_max_chars"].as_u64().unwrap() as usize,
        context_lines: value["context_lines"].as_u64().unwrap() as usize,
        resume_grace_seconds: value["resume_grace_seconds"].as_f64().unwrap(),
        speaker_interval_seconds: value["speaker_interval_seconds"].as_f64().unwrap(),
        speaker_batch_seconds: value["speaker_batch_seconds"].as_f64().unwrap(),
        context_max_chars: value["context_max_chars"].as_u64().unwrap() as usize,
        greeting: value["greeting"].as_str().map(|s| s.to_string()),
        wake_exclude: value["wake_exclude"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect(),
        instructions: value["instructions"].as_str().unwrap().to_string(),
        ack: value["ack"].as_str().unwrap().to_string(),
    }
}

#[tokio::test]
async fn voice_meeting_a_golden_replay() {
    use crate::rt::voice::meeting_speakers::{
        Diarize, HeardUtterance, MeetingSpeakers, SpeakerOptions,
    };
    use chrono::{TimeZone, Utc};
    use sha2::{Digest, Sha256};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/voice_meeting_a/golden.json");
    let golden: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

    for case in golden["profile_cases"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let animas = dir.path().join("animas");
        let anima_dir = animas.join(case["anima"].as_str().unwrap());
        if case["has_anima_dir"].as_bool().unwrap() {
            std::fs::create_dir_all(&anima_dir).unwrap();
        }
        if let Some(contents) = case["contents"].as_str() {
            std::fs::create_dir_all(&anima_dir).unwrap();
            std::fs::write(anima_dir.join("meeting.json"), contents).unwrap();
        }
        let profile = load_meeting_profile(&animas, case["anima"].as_str().unwrap());
        assert_eq!(
            profile_to_value(&profile),
            case["expected"],
            "profile case {}",
            case["name"]
        );
    }

    for case in golden["settings_cases"].as_array().unwrap() {
        let profile = case_profile(&case["profile_dict"]);
        let settings = MeetingSettings::from_query(
            case["anima_name"].as_str().unwrap(),
            &parse_params(&case["params"]),
            profile.as_ref(),
        );
        assert_eq!(
            settings_to_value(&settings),
            case["expected"],
            "settings case {}",
            case["name"]
        );
    }

    for case in golden["attendees_cases"].as_array().unwrap() {
        let got: Vec<serde_json::Value> = parse_attendees(&case["input"])
            .into_iter()
            .map(|a| serde_json::json!({"name": a.name, "muted": a.muted}))
            .collect();
        assert_eq!(
            serde_json::json!(got),
            case["expected"],
            "attendees case {}",
            case["name"]
        );
    }

    for case in golden["keyterms_cases"].as_array().unwrap() {
        let profile = case_profile(&case["profile_dict"]);
        let settings = MeetingSettings::from_query(
            case["anima_name"].as_str().unwrap(),
            &parse_params(&case["params"]),
            profile.as_ref(),
        );
        let extra: Vec<String> = case["extra"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let got = keyterms_for(&settings, extra);
        assert_eq!(
            serde_json::json!(got),
            case["expected"],
            "keyterms case {}",
            case["name"]
        );
    }

    for case in golden["speaker_cases"].as_array().unwrap() {
        let options = if case["options"].is_null() {
            SpeakerOptions::default()
        } else {
            let opts = &case["options"];
            SpeakerOptions {
                ref_seconds: opts["ref_seconds"].as_f64().unwrap(),
                min_ref_seconds: opts["min_ref_seconds"].as_f64().unwrap(),
                max_refs: opts["max_refs"].as_u64().unwrap() as usize,
                gap_seconds: opts["gap_seconds"].as_f64().unwrap(),
            }
        };
        let answers: Arc<Mutex<VecDeque<serde_json::Value>>> = Arc::new(Mutex::new(
            case["answers"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect(),
        ));
        let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let diarize: Diarize = {
            let answers = answers.clone();
            let requests = requests.clone();
            Arc::new(move |pcm: Vec<u8>| {
                let answers = answers.clone();
                let requests = requests.clone();
                Box::pin(async move {
                    let mut hash = Sha256::new();
                    hash.update(&pcm);
                    let digest = hash.finalize();
                    let hex = digest
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .join("");
                    requests
                        .lock()
                        .unwrap()
                        .push(serde_json::json!({"len": pcm.len(), "sha256": hex}));
                    let answer = answers.lock().unwrap().pop_front();
                    answer.ok_or_else(|| anyhow::anyhow!("diarize called with no fake answer left"))
                })
            })
        };
        let mut speakers = MeetingSpeakers::with_options(diarize, options);
        if !case["state"].is_null() {
            speakers.restore_state(&case["state"]);
        }
        let mut lines_by_call = Vec::new();
        for call in case["calls"].as_array().unwrap() {
            let utterances: Vec<HeardUtterance> = call
                .as_array()
                .unwrap()
                .iter()
                .map(|u| {
                    let at = Utc.timestamp_micros(u["at_us"].as_i64().unwrap()).unwrap();
                    let len = u["pcm_len"].as_u64().unwrap() as usize;
                    let fill = u["pcm_fill"].as_u64().unwrap() as u8;
                    HeardUtterance::new(at, vec![fill; len], u["text"].as_str().unwrap())
                })
                .collect();
            let lines = speakers.label(&utterances).await.unwrap();
            let lines_val: Vec<serde_json::Value> = lines
                .iter()
                .map(|line| {
                    serde_json::json!({
                        "at_us": line.at.timestamp_micros(),
                        "speaker": line.speaker,
                        "text": line.text,
                    })
                })
                .collect();
            lines_by_call.push(serde_json::Value::Array(lines_val));
        }
        assert!(
            answers.lock().unwrap().is_empty(),
            "speaker case {}: unused fake answers",
            case["name"]
        );
        let got = serde_json::json!({
            "lines_by_call": lines_by_call,
            "requests": requests.lock().unwrap().clone(),
            "state": speakers.export_state(),
            "known": speakers.known(),
            "version": speakers.version,
        });
        assert_eq!(got, case["expected"], "speaker case {}", case["name"]);
    }

    // The fixture must contain more than a dozen fixed inputs in total.
    let total: usize = [
        "profile_cases",
        "settings_cases",
        "attendees_cases",
        "keyterms_cases",
        "speaker_cases",
    ]
    .iter()
    .map(|k| golden[k].as_array().unwrap().len())
    .sum();
    assert!(
        total > 12,
        "golden should cover more than a dozen inputs, got {total}"
    );
}

#[tokio::test]
async fn voice_meeting_b_golden_replay() {
    use crate::rt::voice::meeting_speakers::Diarize;
    use chrono::{TimeZone, Utc};
    use sha2::{Digest, Sha256};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/voice_meeting_b/golden.json");
    let golden: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let local_base = base_time();
    let offset = *local_base.offset();
    let clock: MeetingClock = Arc::new(move || local_base);

    fn conversation_value(meeting: &VoiceMeeting) -> serde_json::Value {
        serde_json::Value::Array(
            meeting
                .conversation()
                .into_iter()
                .map(|line| {
                    serde_json::json!({
                        "at_us": line.at.timestamp_micros(),
                        "speaker": line.speaker,
                        "text": line.text,
                    })
                })
                .collect(),
        )
    }

    fn recent_value(meeting: &VoiceMeeting) -> serde_json::Value {
        serde_json::json!(meeting.recent_lines())
    }

    for case in golden["matching_cases"].as_array().unwrap() {
        let meeting =
            VoiceMeeting::new(settings_from_value(&case["settings"]), clock.clone(), None);
        for check in case["checks"].as_array().unwrap() {
            let kind = check["kind"].as_str().unwrap();
            let text = check["text"].as_str().unwrap();
            let got = match kind {
                "addressed" => meeting.is_addressed(text),
                "called" => meeting.is_called(text),
                _ => panic!("unknown check kind {kind}"),
            };
            assert_eq!(
                serde_json::json!(got),
                check["expected"],
                "matching case {} check {kind}({text})",
                case["name"]
            );
        }
    }

    for case in golden["greeting_cases"].as_array().unwrap() {
        let meeting =
            VoiceMeeting::new(settings_from_value(&case["settings"]), clock.clone(), None);
        assert_eq!(
            serde_json::json!(meeting.greeting()),
            case["expected"],
            "greeting case {}",
            case["name"]
        );
    }

    for case in golden["meeting_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let meeting =
            VoiceMeeting::new(settings_from_value(&case["settings"]), clock.clone(), None);
        let answers: Arc<Mutex<VecDeque<Option<serde_json::Value>>>> = Arc::new(Mutex::new(
            case["answers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| if v.is_null() { None } else { Some(v.clone()) })
                .collect(),
        ));
        let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let diarize: Diarize = {
            let answers = answers.clone();
            let requests = requests.clone();
            Arc::new(move |pcm: Vec<u8>| {
                let answers = answers.clone();
                let requests = requests.clone();
                Box::pin(async move {
                    let mut hash = Sha256::new();
                    hash.update(&pcm);
                    let digest = hash.finalize();
                    let hex = digest
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .join("");
                    requests
                        .lock()
                        .unwrap()
                        .push(serde_json::json!({"len": pcm.len(), "sha256": hex}));
                    let answer = answers.lock().unwrap().pop_front();
                    match answer {
                        None => Err(anyhow::anyhow!("diarize called with no fake answer left")),
                        Some(None) => Err(anyhow::anyhow!("scripted diarization failure")),
                        Some(Some(value)) => Ok(value),
                    }
                })
            })
        };

        for step in case["steps"].as_array().unwrap() {
            let op = step["op"].as_str().unwrap();
            let mut result = serde_json::Value::Null;
            match op {
                "add_utterance" => {
                    let text = step["text"].as_str().unwrap();
                    let audio: Option<Vec<u8>> = step["audio"].as_object().map(|audio| {
                        let len = audio["len"].as_u64().unwrap() as usize;
                        let fill = audio["fill"].as_u64().unwrap() as u8;
                        vec![fill; len]
                    });
                    let started_at = step["started_at_us"]
                        .as_i64()
                        .map(|us| Utc.timestamp_micros(us).unwrap().with_timezone(&offset));
                    result = serde_json::json!(meeting.add_utterance(
                        text,
                        audio.as_deref(),
                        started_at
                    ));
                }
                "add_own" => {
                    meeting.add_own(
                        step["text"].as_str().unwrap(),
                        step["chat"].as_bool().unwrap_or(false),
                        step["board"].as_bool().unwrap_or(false),
                    );
                }
                "note_attendees" => {
                    let attendees: Vec<Attendee> = step["attendees"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|attendee| Attendee {
                            name: attendee["name"].as_str().unwrap().to_string(),
                            muted: attendee["muted"].as_bool(),
                        })
                        .collect();
                    meeting.note_attendees(attendees);
                }
                "use_speakers" => meeting.use_speakers(diarize.clone()),
                "label_pending" => meeting.label_pending().await,
                "recent_lines" => result = serde_json::json!(meeting.recent_lines()),
                "addressed_prompt" => {
                    result = serde_json::json!(meeting.addressed_prompt(
                        step["text"].as_str().unwrap(),
                        step["screen"].as_bool().unwrap_or(false),
                        step["acked"].as_bool().unwrap_or(false),
                    ));
                }
                "greeting" => result = serde_json::json!(meeting.greeting()),
                _ => panic!("unknown op {op} in meeting case {name}"),
            }
            let expected = &step["expected"];
            assert_eq!(
                result, expected["result"],
                "meeting case {name} step {op} result"
            );
            assert_eq!(
                conversation_value(&meeting),
                expected["conversation"],
                "meeting case {name} step {op} conversation"
            );
            assert_eq!(
                recent_value(&meeting),
                expected["recent"],
                "meeting case {name} step {op} recent"
            );
        }
        assert!(
            answers.lock().unwrap().is_empty(),
            "meeting case {name}: unused fake answers"
        );
        assert_eq!(
            serde_json::json!(requests.lock().unwrap().clone()),
            case["expected_requests"],
            "meeting case {name} requests"
        );
    }
}

fn base_time() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-01-01T09:00:00+09:00").unwrap()
}

fn fixed_clock() -> MeetingClock {
    let t = base_time();
    Arc::new(move || t)
}

fn test_settings() -> MeetingSettings {
    let profile = MeetingProfile {
        display_name: "さくら".into(),
        wake_words: vec!["さくら".into(), "桜".into()],
        wake_exclude: vec!["桜井".into(), "井".into()],
        ..Default::default()
    };
    MeetingSettings::from_query("sakura", &params(&[]), Some(&profile))
}

fn test_line(offset_secs: i64, speaker: &str, text: &str) -> SpeakerLine {
    let at = base_time().with_timezone(&Utc) + chrono::Duration::seconds(offset_secs);
    SpeakerLine::new(at, speaker, text)
}

#[test]
fn constructor_sets_uuid_wake_words_and_state() {
    let meeting = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    assert!(meeting.meeting_uuid.starts_with("bridge-"));
    assert_eq!(meeting.meeting_uuid.len(), 7 + 12);
    assert!(
        meeting.meeting_uuid[7..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(meeting.started, base_time());
    assert_eq!(meeting.wake, vec!["さくら", "桜", "sakura"]);
    assert_eq!(meeting.wake_exclude, vec!["桜井", "井"]);
    let state = meeting.state.lock().unwrap();
    assert_eq!(state.seq, 1);
    assert_eq!(state.delivered, 0);
    assert_eq!(state.speakers_saved, -1);
    assert!(!state.heard);
    assert!(!state.closed);
    assert!(state.buffer.is_empty());
    assert!(state.lines.is_empty());
    assert!(state.pending.is_empty());
    assert!(state.attendees.is_empty());
}

#[test]
fn add_utterance_and_add_own_record_lines_and_recent() {
    let mut settings = test_settings();
    settings.context_lines = 2;
    let meeting = VoiceMeeting::new(settings, fixed_clock(), None);
    let line = meeting.add_utterance("  こんにちは  ", None, None);
    assert_eq!(line, "参加者(09:00:00): こんにちは");
    {
        let state = meeting.state.lock().unwrap();
        assert!(state.heard);
        assert_eq!(state.buffer, vec!["参加者(09:00:00): こんにちは"]);
        assert_eq!(state.buffer_chars, line.chars().count() + 1);
        assert_eq!(state.lines.len(), 1);
        assert_eq!(state.lines[0].at, base_time().with_timezone(&Utc));
        assert_eq!(state.lines[0].speaker, "参加者");
        assert_eq!(state.lines[0].text, "こんにちは");
    }
    // A supplied start time does not change the displayed clock time.
    let past = base_time() - chrono::Duration::seconds(5);
    let line2 = meeting.add_utterance("遅れて", Some(&[0u8; 32000]), Some(past));
    assert_eq!(line2, "参加者(09:00:00): 遅れて");
    meeting.add_own("  こんにちは   みんな\n", false, false);
    meeting.add_own("短く", true, false);
    meeting.add_own("ボード", false, true);
    meeting.add_own("   ", false, false);
    let state = meeting.state.lock().unwrap();
    let speakers: Vec<&str> = state.lines.iter().map(|l| l.speaker.as_str()).collect();
    assert_eq!(
        speakers,
        vec!["参加者", "参加者", "さくら", "さくら", "さくら"]
    );
    let texts: Vec<&str> = state.lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "こんにちは",
            "遅れて",
            "こんにちは みんな",
            "[チャットに書き込み] 短く",
            "[ボードに記載] ボード",
        ]
    );
    assert_eq!(state.recent.len(), 2);
    assert_eq!(state.buffer.len(), 5);
}

#[test]
fn is_self_name_matches_own_and_ai_suffix() {
    let meeting = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    assert!(meeting.is_self_name("さくら"));
    assert!(meeting.is_self_name(" さくら（AI） "));
    assert!(meeting.is_self_name("さくらAI"));
    assert!(meeting.is_self_name(" さくら Ai"));
    assert!(!meeting.is_self_name("さくらこ"));
    assert!(!meeting.is_self_name("桜"));
    assert!(!meeting.is_self_name(""));
}

#[test]
fn note_attendees_logs_only_changes_and_only_speaker_window() {
    let meeting = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    let attendees = vec![
        Attendee {
            name: "さくら（AI）".into(),
            muted: None,
        },
        Attendee {
            name: "佐藤".into(),
            muted: Some(false),
        },
        Attendee {
            name: "鈴木".into(),
            muted: Some(true),
        },
        Attendee {
            name: "高橋".into(),
            muted: None,
        },
    ];
    meeting.note_attendees(attendees.clone());
    {
        let state = meeting.state.lock().unwrap();
        assert_eq!(state.attendees, attendees);
        assert_eq!(state.mic_log.len(), 1);
        assert_eq!(state.mic_log[0].1, vec!["佐藤", "高橋"]);
    }
    meeting.note_attendees(attendees);
    assert_eq!(meeting.state.lock().unwrap().mic_log.len(), 1);
    meeting.note_attendees(vec![Attendee {
        name: "佐藤".into(),
        muted: Some(false),
    }]);
    assert_eq!(meeting.state.lock().unwrap().mic_log.len(), 2);

    let base = base_time().with_timezone(&Utc);
    let mic_log = vec![
        (base, vec!["A".to_string()]),
        (base + chrono::Duration::seconds(1), vec!["B".to_string()]),
    ];
    assert_eq!(only_speaker_in(&mic_log, base), None);
    assert_eq!(
        only_speaker_in(&mic_log, base + chrono::Duration::seconds(2)),
        Some("B".to_string())
    );
    assert_eq!(
        only_speaker_in(&mic_log, base + chrono::Duration::seconds(10)),
        Some("B".to_string())
    );
    assert_eq!(
        only_speaker_in(&mic_log, base - chrono::Duration::seconds(4)),
        None
    );
    assert_eq!(only_speaker_in(&[], base), None);
    assert_eq!(only_speaker_in(&[(base, vec![])], base), None);
}

#[test]
fn vote_names_and_name_of_use_weight_threshold() {
    let meeting = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    let base = base_time().with_timezone(&Utc);
    {
        let mut state = meeting.state.lock().unwrap();
        state.mic_log.push((base, vec!["佐藤".to_string()]));
    }
    let lines = vec![
        test_line(0, "話者A", "あいうえおか"), // 6 chars -> name
        test_line(0, "話者未確定", "あいうえおか"),
        test_line(0, "佐藤", "あいうえおか"),
    ];
    meeting.vote_names(&lines);
    {
        let state = meeting.state.lock().unwrap();
        assert_eq!(
            state.name_votes.get("話者A"),
            Some(&vec![("佐藤".to_string(), 6.0)])
        );
        assert_eq!(state.name_votes.len(), 1);
    }
    assert_eq!(meeting.name_of("話者A"), Some("佐藤".to_string()));
    assert_eq!(meeting.name_of("話者B"), None);
    assert_eq!(meeting.who(&test_line(0, "話者A", "x")), "佐藤".to_string());
    assert_eq!(
        meeting.who(&test_line(0, "さくら", "x")),
        "さくら".to_string()
    );
    // With no microphone log and no vote: falls back to the label.
    let no_mic = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    assert_eq!(no_mic.who(&test_line(0, "話者C", "x")), "話者C".to_string());
    // Below the absolute threshold.
    meeting.vote_names(&[test_line(0, "話者D", "あいうえ")]); // 5 chars
    assert_eq!(meeting.name_of("話者D"), None);
    // Dominant share is required (6 of 9 is < 70%).
    {
        let mut state = meeting.state.lock().unwrap();
        state.name_votes.insert(
            "話者E".into(),
            vec![("佐藤".into(), 6.0), ("鈴木".into(), 3.0)],
        );
        state.name_votes.insert(
            "話者F".into(),
            vec![("佐藤".into(), 7.0), ("鈴木".into(), 3.0)],
        );
        state.name_votes.insert(
            "話者G".into(),
            vec![("佐藤".into(), 5.0), ("鈴木".into(), 5.0)],
        );
    }
    assert_eq!(meeting.name_of("話者E"), None);
    assert_eq!(meeting.name_of("話者F"), Some("佐藤".to_string()));
    assert_eq!(meeting.name_of("話者G"), None);
}

#[test]
fn attendee_note_formats_self_and_microphone_states() {
    let meeting = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    assert_eq!(meeting.attendee_note(), "");
    meeting.note_attendees(vec![
        Attendee {
            name: "さくら（AI）".into(),
            muted: Some(true),
        },
        Attendee {
            name: "佐藤".into(),
            muted: Some(false),
        },
        Attendee {
            name: "鈴木".into(),
            muted: Some(true),
        },
        Attendee {
            name: "高橋".into(),
            muted: None,
        },
    ]);
    assert_eq!(
        meeting.attendee_note(),
        "今の参加者（Zoom の表示名）: さくら（AI）（あなた）・佐藤（マイクオン）・鈴木（マイクオフ）・高橋（マイク不明）"
    );
}

fn fake_answers(answers: Vec<serde_json::Value>) -> Diarize {
    let queue: Arc<Mutex<VecDeque<serde_json::Value>>> =
        Arc::new(Mutex::new(answers.into_iter().collect()));
    Arc::new(move |_pcm: Vec<u8>| {
        let queue = queue.clone();
        Box::pin(async move {
            queue
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("diarize called with no fake answer left"))
        })
    })
}

#[tokio::test]
async fn use_speakers_restores_and_label_pending_moves_utterances_to_lines() {
    let meeting = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    let answer = serde_json::json!({
        "words": [
            {"type": "word", "text": "こんにちは", "start": 0.1, "end": 0.5, "speaker_id": "s0"}
        ]
    });
    meeting.use_speakers(fake_answers(vec![answer]));
    let audio = vec![1u8; 32000];
    let line = meeting.add_utterance("こんにちは", Some(&audio), Some(base_time()));
    assert_eq!(line, "参加者(09:00:00): こんにちは");
    {
        let state = meeting.state.lock().unwrap();
        assert_eq!(state.lines.len(), 0);
        assert_eq!(state.pending.len(), 1);
        assert_eq!(state.pending[0].text, "こんにちは");
    }
    let waiting = meeting.conversation();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].speaker, UNLABELED);
    assert_eq!(waiting[0].text, "こんにちは");
    assert_eq!(waiting[0].at, base_time().with_timezone(&Utc));

    meeting.label_pending().await;
    let expected_at = base_time().with_timezone(&Utc) + chrono::Duration::milliseconds(100);
    let state = meeting.state.lock().unwrap();
    assert_eq!(state.pending.len(), 0);
    assert_eq!(state.speaker_failures, 0);
    assert_eq!(
        state.lines,
        vec![SpeakerLine::new(expected_at, "話者A", "こんにちは")]
    );
    drop(state);
    assert_eq!(
        meeting.conversation(),
        vec![SpeakerLine::new(expected_at, "話者A", "こんにちは")]
    );
}

#[tokio::test]
async fn label_pending_batches_and_falls_back_after_three_failures() {
    let mut settings = test_settings();
    settings.speaker_batch_seconds = 1.5;
    let meeting = VoiceMeeting::new(settings.clone(), fixed_clock(), None);
    let answers = vec![
        serde_json::json!({"words": [
            {"type": "word", "text": "いち", "start": 0.1, "end": 0.5, "speaker_id": "s0"}
        ]}),
        serde_json::json!({"words": [
            {"type": "word", "text": "に", "start": 0.1, "end": 0.5, "speaker_id": "s1"}
        ]}),
    ];
    meeting.use_speakers(fake_answers(answers));
    let audio = vec![1u8; 32000];
    meeting.add_utterance("いち", Some(&audio), Some(base_time()));
    meeting.add_utterance(
        "に",
        Some(&audio),
        Some(base_time() + chrono::Duration::seconds(5)),
    );
    meeting.label_pending().await;
    {
        let state = meeting.state.lock().unwrap();
        assert_eq!(state.pending.len(), 1);
        assert_eq!(state.lines.len(), 1);
        assert_eq!(state.lines[0].speaker, "話者A");
        assert_eq!(state.lines[0].text, "いち");
    }
    meeting.label_pending().await;
    {
        let state = meeting.state.lock().unwrap();
        assert_eq!(state.pending.len(), 0);
        assert_eq!(state.lines.len(), 2);
        assert_eq!(state.lines[0].text, "いち");
        assert_eq!(state.lines[1].text, "に");
    }

    // Three consecutive diarization failures fall back to unlabeled lines.
    let failing = VoiceMeeting::new(settings, fixed_clock(), None);
    let fail_diarize: Diarize =
        Arc::new(|_pcm: Vec<u8>| Box::pin(async move { Err(anyhow::anyhow!("boom")) }));
    failing.use_speakers(fail_diarize);
    failing.add_utterance("声だけ", Some(&audio), Some(base_time()));
    failing.label_pending().await;
    assert_eq!(failing.state.lock().unwrap().speaker_failures, 1);
    assert_eq!(failing.state.lock().unwrap().pending.len(), 1);
    failing.label_pending().await;
    assert_eq!(failing.state.lock().unwrap().speaker_failures, 2);
    failing.label_pending().await;
    {
        let state = failing.state.lock().unwrap();
        assert_eq!(state.speaker_failures, 0);
        assert_eq!(state.pending.len(), 0);
        assert_eq!(
            state.lines,
            vec![SpeakerLine::new(
                base_time().with_timezone(&Utc),
                UNLABELED,
                "声だけ"
            )]
        );
    }
}

#[tokio::test]
async fn use_speakers_keeps_existing_speakers_and_restores_saved_state() {
    let meeting = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    meeting.state.lock().unwrap().restored_speakers =
        Some(serde_json::json!({"count": 2, "refs": {}}));
    let first = fake_answers(vec![serde_json::json!({"words": [
        {"type": "word", "text": "こんにちは", "start": 0.1, "end": 0.5, "speaker_id": "s0"}
    ]})]);
    meeting.use_speakers(first);
    let speakers = {
        let state = meeting.state.lock().unwrap();
        assert_eq!(state.speakers_saved, 0);
        state.speakers.clone().unwrap()
    };
    {
        let speakers = speakers.lock().await;
        assert_eq!(speakers.export_state()["count"], 2);
        assert_eq!(speakers.version, 0);
    }
    // A second use_speakers keeps the first diarizer.
    let never: Diarize = Arc::new(|_pcm: Vec<u8>| {
        Box::pin(async move { Err(anyhow::anyhow!("must not be called")) })
    });
    meeting.use_speakers(never);
    let audio = vec![1u8; 32000];
    meeting.add_utterance("こんにちは", Some(&audio), Some(base_time()));
    meeting.label_pending().await;
    {
        let state = meeting.state.lock().unwrap();
        assert_eq!(state.lines.len(), 1);
        assert_eq!(state.lines[0].speaker, "話者C");
    }
}

#[tokio::test]
async fn speaker_loop_runs_when_flush_task_is_present() {
    let mut settings = test_settings();
    settings.speaker_interval_seconds = 0.01;
    let meeting = VoiceMeeting::new(settings, fixed_clock(), None);
    let answer = serde_json::json!({"words": [
        {"type": "word", "text": "こんにちは", "start": 0.1, "end": 0.5, "speaker_id": "s0"}
    ]});
    meeting.use_speakers(fake_answers(vec![answer]));
    assert!(meeting.speaker_task.lock().unwrap().is_none());
    meeting.state.lock().unwrap().flush_task =
        Some(tokio::spawn(async { std::future::pending::<()>().await }));
    meeting.use_speakers(fake_answers(vec![]));
    assert!(meeting.speaker_task.lock().unwrap().is_some());
    let audio = vec![1u8; 32000];
    meeting.add_utterance("こんにちは", Some(&audio), Some(base_time()));
    let mut done = false;
    for _ in 0..100 {
        if meeting.state.lock().unwrap().lines.len() == 1 {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(done, "speaker loop did not label pending utterances");
    meeting.state.lock().unwrap().closed = true;
    if let Some(handle) = meeting.speaker_task.lock().unwrap().take() {
        handle.abort();
    }
}

#[test]
fn is_addressed_and_is_called_match_wake_words_exclusions_and_honorifics() {
    let meeting = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    assert!(meeting.is_addressed("さくら、元気？"));
    assert!(meeting.is_addressed("ＳＡＫＵＲＡ"));
    assert!(meeting.is_addressed("さ く ら"));
    assert!(meeting.is_addressed("桜です"));
    assert!(!meeting.is_addressed("桜井さん"));
    assert!(!meeting.is_addressed("佐藤"));

    assert!(meeting.is_called("さくら"));
    assert!(meeting.is_called("さくら、自己紹介して"));
    assert!(meeting.is_called("さくらさん？"));
    assert!(meeting.is_called("さくらー"));
    assert!(meeting.is_called("さくら~"));
    assert!(meeting.is_called("さくらちゃん"));
    assert!(meeting.is_called("さくら。自己紹介"));
    assert!(meeting.is_called("さくら！"));
    assert!(meeting.is_called("さくら（呼んだ）"));
    assert!(meeting.is_called("ＳＡＫＵＲＡ？"));
    assert!(meeting.is_called("さくらさくら"));
    assert!(!meeting.is_called("サクラちゃんが参加してますね"));
    assert!(!meeting.is_called("サクラに指示して"));
    assert!(!meeting.is_called("桜井さん？"));
    assert!(!meeting.is_called("さくら ？"));
}

#[test]
fn conversation_since_last_call_tracks_given_and_omits_old_lines() {
    let mut settings = test_settings();
    settings.context_lines = 2;
    settings.context_max_chars = 4000;
    let meeting = VoiceMeeting::new(settings.clone(), fixed_clock(), None);
    meeting.add_own("最初", false, false);
    meeting.add_utterance("質問", None, None);
    assert_eq!(
        meeting.recent_lines(),
        vec![
            "さくら(09:00:00): 最初".to_string(),
            "参加者(09:00:00): 質問".to_string()
        ]
    );
    let (lines, first) = meeting.conversation_since_last_call();
    assert!(first);
    assert_eq!(
        lines,
        vec![
            "さくら(09:00:00): 最初".to_string(),
            "参加者(09:00:00): 質問".to_string()
        ]
    );
    let (lines, first) = meeting.conversation_since_last_call();
    assert!(!first);
    assert!(lines.is_empty());
    meeting.add_own("次", false, false);
    let (lines, first) = meeting.conversation_since_last_call();
    assert!(!first);
    assert_eq!(lines, vec!["さくら(09:00:00): 次".to_string()]);

    // Long conversation keeps the newest lines and marks the omitted part.
    let mut small = settings.clone();
    small.context_max_chars = 25;
    let meeting = VoiceMeeting::new(small, fixed_clock(), None);
    meeting.add_own("あいうえお", false, false);
    meeting.add_own("かきくけこ", false, false);
    let (lines, first) = meeting.conversation_since_last_call();
    assert!(first);
    assert_eq!(
        lines,
        vec![
            crate::rt::assets::t("zoom.bridge_omitted", &[]),
            "さくら(09:00:00): かきくけこ".to_string()
        ]
    );

    // A single line longer than the limit is still kept.
    let mut tiny = settings.clone();
    tiny.context_max_chars = 5;
    let meeting = VoiceMeeting::new(tiny, fixed_clock(), None);
    meeting.add_own("あいうえお", false, false);
    let (lines, first) = meeting.conversation_since_last_call();
    assert!(first);
    assert_eq!(lines, vec!["さくら(09:00:00): あいうえお".to_string()]);
}

#[test]
fn unlabeled_line_is_given_again_after_labeling() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let meeting = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    let answer = serde_json::json!({"words": [
        {"type": "word", "text": "こんにちは", "start": 0.1, "end": 0.5, "speaker_id": "s0"}
    ]});
    meeting.use_speakers(fake_answers(vec![answer]));
    let audio = vec![1u8; 32000];
    meeting.add_utterance("こんにちは", Some(&audio), Some(base_time()));
    let (lines, first) = meeting.conversation_since_last_call();
    assert!(first);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("話者未確定"));
    rt.block_on(meeting.label_pending());
    let (lines, first) = meeting.conversation_since_last_call();
    assert!(!first);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("話者A"));
    assert!(!lines[0].contains("話者未確定"));
}

#[test]
fn addressed_prompt_variants_match_v1_template() {
    let mut settings = test_settings();
    settings.title = "定例".into();
    settings.meeting_id = "m1".into();
    settings.instructions = "短く".into();
    settings.ack = "了解".into();
    settings.context_max_chars = 1000;
    let meeting = VoiceMeeting::new(settings, fixed_clock(), None);
    meeting.add_own("こんにちは", false, false);
    let prompt = meeting.addressed_prompt("  さくら、質問  ", false, false);
    let t = |key: &str| crate::rt::assets::t(key, &[]);
    assert!(prompt.contains("会議: 定例 (m1)"));
    assert!(prompt.contains("「さくら（AI）」"));
    assert!(prompt.contains("短く\n"));
    assert!(prompt.contains(&t("zoom.bridge_since_start")));
    assert!(prompt.contains(&crate::rt::assets::t(
        "zoom.bridge_about_none",
        &[("label", PARTICIPANT_LABEL)]
    )));
    assert!(prompt.contains("さくら(09:00:00): こんにちは"));
    assert!(prompt.contains("あなたの名前が出た発言: さくら、質問"));
    assert!(!prompt.contains(&t("zoom.bridge_ack_given")));
    assert!(!prompt.contains(&t("zoom.bridge_screen")));
    assert!(!prompt.contains(&t("zoom.bridge_chat_and_leave")));

    meeting.note_attendees(vec![Attendee {
        name: "佐藤".into(),
        muted: Some(false),
    }]);
    let prompt = meeting.addressed_prompt("また", true, true);
    assert!(prompt.contains(&t("zoom.bridge_since_last_call")));
    assert!(!prompt.contains(&t("zoom.bridge_since_start")));
    assert!(prompt.contains(&t("zoom.bridge_no_lines")));
    assert!(prompt.contains(&t("zoom.bridge_screen")));
    assert!(prompt.contains("呼ばれてすぐに「了解」とだけ返事"));
    assert!(prompt.contains("佐藤（マイクオン）"));
    assert!(prompt.contains(&crate::rt::assets::t(
        "zoom.bridge_about_mic_only",
        &[("label", PARTICIPANT_LABEL)]
    )));
    assert!(!prompt.contains(&t("zoom.bridge_chat_and_leave")));

    meeting.set_server_url("http://example.test");
    meeting.set_page(
        Some(
            Arc::new(|_: Value, _: f64| -> BoxFuture<Option<Value>> { Box::pin(async { None }) })
                as PageAsk,
        ),
        true,
    );
    let prompt = meeting.addressed_prompt("呼び出し", false, false);
    assert!(prompt.contains(&crate::rt::assets::t(
        "zoom.bridge_chat_and_leave",
        &[("server", "http://example.test")]
    )));
    let max = BOARD_MAX_CHARS.to_string();
    assert!(prompt.contains(&crate::rt::assets::t(
        "zoom.bridge_board",
        &[("server", "http://example.test"), ("max", &max)]
    )));

    // Speaker labelling branch, with and without a microphone log.
    let speaking = VoiceMeeting::new(test_settings(), fixed_clock(), None);
    speaking.use_speakers(fake_answers(vec![]));
    let prompt = speaking.addressed_prompt("さくら", false, false);
    assert!(prompt.contains(&crate::rt::assets::t(
        "zoom.bridge_about_voices",
        &[("prefix", LABEL_PREFIX), ("unlabeled", UNLABELED)]
    )));
    assert!(!prompt.contains(&t("zoom.bridge_named_by_mic")));
    speaking.note_attendees(vec![Attendee {
        name: "佐藤".into(),
        muted: Some(false),
    }]);
    let prompt = speaking.addressed_prompt("さくら", false, false);
    assert!(prompt.contains(&t("zoom.bridge_named_by_mic")));
    assert!(prompt.contains(&crate::rt::assets::t(
        "zoom.bridge_about_voices",
        &[("prefix", LABEL_PREFIX), ("unlabeled", UNLABELED)]
    )));

    // acked is ignored when the ack is empty.
    let mut no_ack = test_settings();
    no_ack.ack = String::new();
    let meeting = VoiceMeeting::new(no_ack, fixed_clock(), None);
    let prompt = meeting.addressed_prompt("さくら", false, true);
    assert!(!prompt.contains(&t("zoom.bridge_ack_given")));
}

#[test]
fn greeting_uses_profile_or_default_introduction() {
    let mut settings = test_settings();
    settings.greeting = None;
    let meeting = VoiceMeeting::new(settings.clone(), fixed_clock(), None);
    assert_eq!(
        meeting.greeting(),
        crate::rt::assets::t("zoom.bridge_greeting", &[("name", "さくら")])
    );
    settings.greeting = Some("ようこそ {name} さん".into());
    let meeting = VoiceMeeting::new(settings.clone(), fixed_clock(), None);
    assert_eq!(meeting.greeting(), "ようこそ さくら さん");
    settings.greeting = Some(String::new());
    let meeting = VoiceMeeting::new(settings, fixed_clock(), None);
    assert_eq!(meeting.greeting(), "");
}

#[derive(Clone)]
struct MutableClock {
    now: Arc<std::sync::Mutex<DateTime<FixedOffset>>>,
}

impl MutableClock {
    fn new() -> Self {
        Self {
            now: Arc::new(std::sync::Mutex::new(base_time())),
        }
    }

    fn clock(&self) -> MeetingClock {
        let now = Arc::clone(&self.now);
        Arc::new(move || *now.lock().unwrap())
    }

    fn advance(&self, seconds: f64) {
        let mut guard = self.now.lock().unwrap();
        let millis = (seconds * 1000.0).round() as i64;
        *guard += chrono::Duration::milliseconds(millis);
    }
}

fn normalize_uuid(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let rest = &text[index..];
        if let Some(after) = rest.strip_prefix("bridge-") {
            let candidate: String = after.chars().take(12).collect();
            if candidate.len() == 12
                && candidate
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                out.push_str("{uuid}");
                index += 7 + 12;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn canonicalize_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for key in keys {
                out.insert(key.clone(), canonicalize_json(&map[key]));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize_json).collect())
        }
        other => other.clone(),
    }
}

fn assert_json_eq(expected: &serde_json::Value, actual: &serde_json::Value) {
    assert_eq!(canonicalize_json(expected), canonicalize_json(actual));
}

fn line_json_value(line: &SpeakerLine, offset: FixedOffset) -> serde_json::Value {
    serde_json::json!({
        "at": line.at.with_timezone(&offset).to_rfc3339(),
        "speaker": line.speaker,
        "text": line.text,
    })
}

fn given_json_value(lines: &[SpeakerLine], offset: FixedOffset) -> Vec<serde_json::Value> {
    let mut sorted = lines.to_vec();
    sorted.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then_with(|| a.speaker.cmp(&b.speaker))
            .then_with(|| a.text.cmp(&b.text))
    });
    sorted
        .iter()
        .map(|line| line_json_value(line, offset))
        .collect()
}

fn fake_inject(calls: Arc<std::sync::Mutex<Vec<serde_json::Value>>>, fail_first: bool) -> InjectFn {
    use futures_util::future::BoxFuture;
    use std::sync::atomic::{AtomicBool, Ordering};
    let failed = Arc::new(AtomicBool::new(false));
    Arc::new(move |delivery: MeetingDelivery| {
        let call = serde_json::json!({
            "content": normalize_uuid(&delivery.content),
            "source": delivery.source,
            "source_message_id": normalize_uuid(&delivery.source_message_id),
            "external_channel_id": delivery.external_channel_id,
            "external_thread_ts": normalize_uuid(&delivery.external_thread_ts),
            "intent": delivery.intent,
        });
        calls.lock().unwrap().push(call);
        let fail = fail_first && !failed.swap(true, Ordering::SeqCst);
        let future: BoxFuture<'static, anyhow::Result<()>> = Box::pin(async move {
            if fail {
                Err(anyhow::anyhow!("delivery failed"))
            } else {
                Ok(())
            }
        });
        future
    })
}

async fn wait_for_inject_calls(
    calls: &Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    expected: usize,
) {
    for _ in 0..1000 {
        if calls.lock().unwrap().len() >= expected {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("inject did not record {expected} calls");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn voice_meeting_b2_golden_replay() {
    use futures_util::future::BoxFuture;
    use indexmap::IndexMap;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;

    let _registry_guard = REGISTRY_TEST_LOCK.lock().await;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/voice_meeting_b2/golden.json");
    let golden: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

    // ── start / flush / close ───────────────────────────────
    {
        let case = &golden["start_flush_close"];
        let clock = MutableClock::new();
        let settings = settings_from_value(&case["settings"]);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let meeting = VoiceMeeting::new_with_inject(
            settings,
            Some(fake_inject(Arc::clone(&calls), false)),
            clock.clock(),
            None,
        );
        let mut flush_results = Vec::new();
        for step in case["timeline"].as_array().unwrap() {
            let op = step["op"].as_str().unwrap();
            if op == "advance" {
                clock.advance(step["seconds"].as_f64().unwrap());
                continue;
            }
            if let Some(advance) = step.get("advance").and_then(serde_json::Value::as_f64) {
                clock.advance(advance);
            }
            match op {
                "start" => meeting.start(),
                "utterance" => {
                    meeting.add_utterance(step["text"].as_str().unwrap(), None, None);
                }
                "own" => {
                    meeting.add_own(
                        step["text"].as_str().unwrap(),
                        step["chat"].as_bool().unwrap(),
                        step["board"].as_bool().unwrap(),
                    );
                }
                "flush" => flush_results.push(meeting.flush().await),
                "close" => meeting.close().await,
                other => panic!("unexpected start_flush_close op {other}"),
            }
        }
        let expected = &case["expected"];
        assert_json_eq(
            &expected["flush_results"],
            &serde_json::json!(flush_results),
        );
        assert_json_eq(
            &expected["calls"],
            &serde_json::Value::Array(calls.lock().unwrap().clone()),
        );
        let state = meeting.state.lock().unwrap();
        assert_json_eq(&expected["closed"], &serde_json::json!(state.closed));
        assert_json_eq(&expected["seq"], &serde_json::json!(state.seq));
        assert_json_eq(&expected["delivered"], &serde_json::json!(state.delivered));
    }

    // ── flush retry after a failed delivery ─────────────────
    {
        let case = &golden["flush_retry"];
        let clock = MutableClock::new();
        let settings = settings_from_value(&case["settings"]);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let meeting = VoiceMeeting::new_with_inject(
            settings,
            Some(fake_inject(Arc::clone(&calls), true)),
            clock.clock(),
            None,
        );
        let mut flush_results = Vec::new();
        for step in case["timeline"].as_array().unwrap() {
            let op = step["op"].as_str().unwrap();
            if let Some(advance) = step.get("advance").and_then(serde_json::Value::as_f64) {
                clock.advance(advance);
            }
            match op {
                "utterance" => {
                    meeting.add_utterance(step["text"].as_str().unwrap(), None, None);
                }
                "flush" => flush_results.push(meeting.flush().await),
                "close" => meeting.close().await,
                other => panic!("unexpected flush_retry op {other}"),
            }
        }
        let expected = &case["expected"];
        assert_json_eq(
            &expected["flush_results"],
            &serde_json::json!(flush_results),
        );
        assert_json_eq(
            &expected["calls"],
            &serde_json::Value::Array(calls.lock().unwrap().clone()),
        );
        let state = meeting.state.lock().unwrap();
        assert_json_eq(&expected["seq"], &serde_json::json!(state.seq));
        assert_json_eq(&expected["delivered"], &serde_json::json!(state.delivered));
    }

    // ── bridge-page actions ─────────────────────────────────
    {
        let case = &golden["page_actions"];
        let clock = MutableClock::new();
        let settings = settings_from_value(&case["settings"]);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let scripted = vec![
            serde_json::json!({"ok": true, "shared": true}),
            serde_json::json!({"ok": true, "shared": true}),
            serde_json::json!({"posted": true}),
            serde_json::json!({"posted": false, "error": "no room"}),
            serde_json::Value::Null,
            serde_json::json!({"leaving": true}),
            serde_json::json!({"leaving": false, "error": "busy"}),
        ];
        let answers = Arc::new(Mutex::new(VecDeque::from(scripted)));
        let page: PageAsk = {
            let requests = Arc::clone(&requests);
            let answers = Arc::clone(&answers);
            Arc::new(move |request: serde_json::Value, wait: f64| {
                requests
                    .lock()
                    .unwrap()
                    .push(serde_json::json!({"request": request, "wait": wait}));
                let answer = answers.lock().unwrap().pop_front();
                let future: BoxFuture<'static, Option<serde_json::Value>> = Box::pin(async move {
                    match answer {
                        Some(serde_json::Value::Null) | None => None,
                        Some(value) => Some(value),
                    }
                });
                future
            })
        };
        let meeting = VoiceMeeting::new_with_inject(
            settings,
            Some(fake_inject(Arc::clone(&calls), false)),
            clock.clock(),
            None,
        );
        meeting.set_page(Some(Arc::clone(&page)), true);
        let mut results = Vec::new();
        for action in case["actions"].as_array().unwrap() {
            let op = action["op"].as_str().unwrap();
            match op {
                "show_board" => {
                    results.push(meeting.show_board(action["text"].as_str().unwrap()).await);
                }
                "post_chat" => {
                    results.push(meeting.post_chat(action["text"].as_str().unwrap()).await);
                }
                "request_leave" => results.push(meeting.request_leave().await),
                "set_board" => {
                    meeting.set_page(Some(Arc::clone(&page)), action["board"].as_bool().unwrap());
                }
                other => panic!("unexpected page op {other}"),
            }
        }
        let no_page_settings = settings_from_value(&case["no_page_settings"]);
        let no_page = VoiceMeeting::new_with_inject(
            no_page_settings,
            Some(fake_inject(Arc::clone(&calls), false)),
            clock.clock(),
            None,
        );
        no_page.set_page(None, true);
        let mut no_page_results = vec![
            no_page.show_board("x").await,
            no_page.post_chat("x").await,
            no_page.request_leave().await,
        ];
        no_page.close().await;
        no_page_results.push(no_page.request_leave().await);
        let expected = &case["expected"];
        assert_json_eq(&expected["results"], &serde_json::json!(results));
        assert_json_eq(
            &expected["requests"],
            &serde_json::Value::Array(requests.lock().unwrap().clone()),
        );
        assert_json_eq(
            &expected["no_page_results"],
            &serde_json::json!(no_page_results),
        );
        let offset = *meeting.started.offset();
        let own_lines: Vec<serde_json::Value> = meeting
            .state
            .lock()
            .unwrap()
            .lines
            .iter()
            .map(|line| line_json_value(line, offset))
            .collect();
        assert_json_eq(&expected["own_lines"], &serde_json::json!(own_lines));
        assert_json_eq(
            &expected["inject_calls"],
            &serde_json::Value::Array(calls.lock().unwrap().clone()),
        );
    }

    // ── release / grace / reattach / gap / close ────────────
    {
        let case = &golden["lifecycle_release_reattach"];
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("life_state");
        let clock = MutableClock::new();
        let settings = settings_from_value(&case["settings"]);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let inject = fake_inject(Arc::clone(&calls), false);
        let (meeting, resumed_1) = VoiceMeeting::attach(
            settings.clone(),
            Some(Arc::clone(&inject)),
            clock.clock(),
            Some(state_dir.clone()),
        );
        meeting.add_utterance("配信前の発言です。", None, None);
        let flush_1 = meeting.flush().await;
        meeting.release().await;
        let closed_just_after_release = meeting.state.lock().unwrap().closed;
        let release_pending_before_reattach = meeting.state.lock().unwrap().release_task.is_some();
        let (again, resumed_2) = VoiceMeeting::attach(
            settings.clone(),
            Some(Arc::clone(&inject)),
            clock.clock(),
            Some(state_dir.clone()),
        );
        let same_object = Arc::ptr_eq(&meeting, &again);
        let release_cancelled = again.state.lock().unwrap().release_task.is_none();
        tokio::time::sleep(Duration::from_millis(200)).await;
        tokio::task::yield_now().await;
        let closed_after_reattach_grace = again.state.lock().unwrap().closed;
        clock.advance(2.0);
        again.add_utterance("再参加後の発言です。", None, None);
        let flush_2 = again.flush().await;
        again.release().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        wait_for_inject_calls(&calls, 3).await;
        let closed_after_release = again.state.lock().unwrap().closed;
        let expected = &case["expected"];
        assert_json_eq(
            &expected["resumed"],
            &serde_json::json!([resumed_1, resumed_2]),
        );
        assert_json_eq(&expected["same_object"], &serde_json::json!(same_object));
        assert_json_eq(
            &expected["closed_just_after_release"],
            &serde_json::json!(closed_just_after_release),
        );
        assert_json_eq(
            &expected["release_pending_before_reattach"],
            &serde_json::json!(release_pending_before_reattach),
        );
        assert_json_eq(
            &expected["release_cancelled"],
            &serde_json::json!(release_cancelled),
        );
        assert_json_eq(
            &expected["closed_after_reattach_grace"],
            &serde_json::json!(closed_after_reattach_grace),
        );
        assert_json_eq(
            &expected["closed_after_release"],
            &serde_json::json!(closed_after_release),
        );
        assert_json_eq(
            &expected["flush_results"],
            &serde_json::json!([flush_1, flush_2]),
        );
        assert_json_eq(
            &expected["calls"],
            &serde_json::Value::Array(calls.lock().unwrap().clone()),
        );
    }

    // ── suspend / restore / close ───────────────────────────
    {
        let case = &golden["lifecycle_suspend"];
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("suspend_state");
        let clock = MutableClock::new();
        let settings = settings_from_value(&case["settings"]);
        let calls_1 = Arc::new(Mutex::new(Vec::new()));
        let calls_2 = Arc::new(Mutex::new(Vec::new()));
        let (meeting, resumed_1) = VoiceMeeting::attach(
            settings.clone(),
            Some(fake_inject(Arc::clone(&calls_1), false)),
            clock.clock(),
            Some(state_dir.clone()),
        );
        meeting.add_utterance("残す発言です。", None, None);
        meeting.suspend().await;
        let path = meeting_state_path(&state_dir, &settings);
        let state_exists = path.is_file();
        let state_text = if state_exists {
            Some(normalize_uuid(&std::fs::read_to_string(&path).unwrap()))
        } else {
            None
        };
        let state_name = path.file_name().unwrap().to_string_lossy().to_string();
        let closed_after_suspend = meeting.state.lock().unwrap().closed;

        let (restored, resumed_2) = VoiceMeeting::attach(
            settings.clone(),
            Some(fake_inject(Arc::clone(&calls_2), false)),
            clock.clock(),
            Some(state_dir.clone()),
        );
        let restored_summary = {
            let state = restored.state.lock().unwrap();
            let offset = *restored.started.offset();
            serde_json::json!({
                "uuid": normalize_uuid(&restored.meeting_uuid),
                "started": restored.started.to_rfc3339(),
                "seq": state.seq,
                "delivered": state.delivered,
                "heard": state.heard,
                "calls": state.calls,
                "buffer": state.buffer.clone(),
                "gap_pending": state.gap_pending,
                "closed": state.closed,
                "lines": state.lines.iter().map(|line| line_json_value(line, offset)).collect::<Vec<_>>(),
            })
        };
        restored.close().await;
        let state_exists_after_close = path.is_file();
        let expected = &case["expected"];
        assert_json_eq(
            &expected["resumed"],
            &serde_json::json!([resumed_1, resumed_2]),
        );
        assert_json_eq(
            &expected["closed_after_suspend"],
            &serde_json::json!(closed_after_suspend),
        );
        assert_json_eq(&expected["state_name"], &serde_json::json!(state_name));
        assert_json_eq(&expected["state_text"], &serde_json::json!(state_text));
        assert_json_eq(
            &expected["state_exists_after_close"],
            &serde_json::json!(state_exists_after_close),
        );
        assert_json_eq(&expected["restored"], &restored_summary);
        let combined: Vec<serde_json::Value> = calls_1
            .lock()
            .unwrap()
            .iter()
            .chain(calls_2.lock().unwrap().iter())
            .cloned()
            .collect();
        assert_json_eq(&expected["calls"], &serde_json::json!(combined));
    }

    // ── save / restore exact state ──────────────────────────
    {
        let case = &golden["save_restore"];
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("save_state");
        let clock = MutableClock::new();
        let settings = settings_from_value(&case["settings"]);
        let calls_1 = Arc::new(Mutex::new(Vec::new()));
        let calls_2 = Arc::new(Mutex::new(Vec::new()));
        let meeting = VoiceMeeting::new_with_inject(
            settings.clone(),
            Some(fake_inject(Arc::clone(&calls_1), false)),
            clock.clock(),
            Some(state_dir.clone()),
        );
        let mut flush_result = None;
        let mut saved_name = None;
        let mut saved_text = None;
        let mut restored = None;
        let mut restored_resumed = false;
        for step in case["timeline"].as_array().unwrap() {
            let op = step["op"].as_str().unwrap();
            if op == "advance" {
                clock.advance(step["seconds"].as_f64().unwrap());
                continue;
            }
            if matches!(op, "utterance" | "own")
                && let Some(advance) = step.get("advance").and_then(serde_json::Value::as_f64)
            {
                clock.advance(advance);
            }
            match op {
                "attach_new" => {}
                "utterance" => {
                    meeting.add_utterance(step["text"].as_str().unwrap(), None, None);
                }
                "addressed_prompt" => {
                    meeting.addressed_prompt(step["text"].as_str().unwrap(), false, false);
                }
                "own" => {
                    meeting.add_own(
                        step["text"].as_str().unwrap(),
                        step["chat"].as_bool().unwrap(),
                        step["board"].as_bool().unwrap(),
                    );
                }
                "flush" => flush_result = Some(meeting.flush().await),
                "add_pending" => {
                    let at = DateTime::parse_from_rfc3339(step["at"].as_str().unwrap())
                        .unwrap()
                        .with_timezone(&Utc);
                    meeting.state.lock().unwrap().pending.push(HeardUtterance {
                        at,
                        pcm: Vec::new(),
                        text: step["text"].as_str().unwrap().to_string(),
                    });
                }
                "set_name_votes" => {
                    let mut votes: IndexMap<String, Vec<(String, f64)>> = IndexMap::new();
                    for (label, weights) in step["votes"].as_object().unwrap() {
                        let weights: Vec<(String, f64)> = weights
                            .as_object()
                            .unwrap()
                            .iter()
                            .map(|(name, weight)| (name.clone(), weight.as_f64().unwrap()))
                            .collect();
                        votes.insert(label.clone(), weights);
                    }
                    meeting.state.lock().unwrap().name_votes = votes;
                }
                "save" => {
                    meeting.save();
                    let path = meeting_state_path(&state_dir, &settings);
                    saved_name = Some(path.file_name().unwrap().to_string_lossy().to_string());
                    saved_text = Some(normalize_uuid(&std::fs::read_to_string(&path).unwrap()));
                    if let Some(handle) = meeting.state.lock().unwrap().save_handle.take() {
                        handle.abort();
                    }
                }
                "attach" => {
                    let (meeting_restored, resumed) = VoiceMeeting::attach(
                        settings.clone(),
                        Some(fake_inject(Arc::clone(&calls_2), false)),
                        clock.clock(),
                        Some(state_dir.clone()),
                    );
                    restored = Some(meeting_restored);
                    restored_resumed = resumed;
                }
                other => panic!("unexpected save_restore op {other}"),
            }
        }
        let expected = &case["expected"];
        assert_json_eq(&expected["flush_result"], &serde_json::json!(flush_result));
        assert_json_eq(&expected["state_name"], &serde_json::json!(saved_name));
        assert_json_eq(&expected["state_text"], &serde_json::json!(saved_text));
        let restored = restored.unwrap();
        let restored_summary = {
            let state = restored.state.lock().unwrap();
            let offset = *restored.started.offset();
            let mut votes = serde_json::Map::new();
            for (label, weights) in &state.name_votes {
                let mut inner = serde_json::Map::new();
                for (name, weight) in weights {
                    inner.insert(name.clone(), serde_json::json!(*weight));
                }
                votes.insert(label.clone(), serde_json::Value::Object(inner));
            }
            serde_json::json!({
                "resumed": restored_resumed,
                "uuid": normalize_uuid(&restored.meeting_uuid),
                "started": restored.started.to_rfc3339(),
                "seq": state.seq,
                "delivered": state.delivered,
                "heard": state.heard,
                "calls": state.calls,
                "buffer": state.buffer.clone(),
                "buffer_chars": state.buffer_chars,
                "gap_pending": state.gap_pending,
                "lines": state.lines.iter().map(|line| line_json_value(line, offset)).collect::<Vec<_>>(),
                "given": given_json_value(&state.given, offset),
                "name_votes": serde_json::Value::Object(votes),
                "pending": state.pending.len(),
            })
        };
        assert_json_eq(&expected["restored"], &restored_summary);
        restored.close().await;
    }
}

pub(crate) static REGISTRY_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn named_settings(anima: &str, meeting_id: &str, grace: f64) -> MeetingSettings {
    let mut settings = test_settings();
    settings.anima_name = anima.to_string();
    settings.meeting_id = meeting_id.to_string();
    settings.resume_grace_seconds = grace;
    settings
}

#[tokio::test]
async fn default_inject_writes_zoom_message_to_messenger_inbox() {
    let tmp = tempfile::tempdir().unwrap();
    let inject = default_inject_in("sakura", tmp.path());
    let source_message_id = format!("bridge-test-{}:1", uuid::Uuid::new_v4().simple());
    let delivery = MeetingDelivery {
        content: "会議の内容です。".to_string(),
        source: "zoom".to_string(),
        source_message_id: source_message_id.clone(),
        external_channel_id: "meeting-1".to_string(),
        external_thread_ts: "zoom-bridge-test".to_string(),
        intent: "meeting_transcript".to_string(),
    };
    inject(delivery.clone()).await.unwrap();
    let inbox = tmp.path().join("shared").join("inbox").join("sakura");
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(&inbox)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(files.len(), 1, "one inbox message written");
    let message: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
    assert_eq!(message["content"], "会議の内容です。");
    assert_eq!(message["from_person"], "zoom");
    assert_eq!(message["to_person"], "sakura");
    assert_eq!(message["type"], "message");
    assert_eq!(message["source"], "zoom");
    assert_eq!(message["source_message_id"], source_message_id);
    assert_eq!(message["external_channel_id"], "meeting-1");
    assert_eq!(message["external_thread_ts"], "zoom-bridge-test");
    assert_eq!(message["intent"], "meeting_transcript");
    assert_eq!(
        message["origin_chain"],
        serde_json::json!(["external_platform"])
    );

    // The Messenger's dedupe of a repeated (source, source_message_id) is its own process-wide
    // cache, which the Slack and golden tests reset while tests run in parallel; it is covered
    // there. Here it is enough that the delivery carries the meeting's source_message_id.
    let _ = delivery;
}

#[tokio::test]
async fn set_inject_overrides_delivery_and_suspend_without_state_dir_closes() {
    use std::sync::Mutex;

    let clock = MutableClock::new();
    let calls_first = Arc::new(Mutex::new(Vec::new()));
    let calls_second = Arc::new(Mutex::new(Vec::new()));
    let meeting = VoiceMeeting::new_with_inject(
        test_settings(),
        Some(fake_inject(Arc::clone(&calls_first), false)),
        clock.clock(),
        None,
    );
    assert_eq!(meeting.server_url(), "");
    meeting.set_server_url("https://example.test/base");
    assert_eq!(meeting.server_url(), "https://example.test/base");
    meeting.add_utterance("最初の発言です。", None, None);
    assert!(meeting.flush().await);
    assert_eq!(calls_first.lock().unwrap().len(), 1);
    assert!(calls_second.lock().unwrap().is_empty());

    meeting.set_inject(Some(fake_inject(Arc::clone(&calls_second), false)));
    meeting.add_utterance("次の発言です。", None, None);
    assert!(meeting.flush().await);
    assert_eq!(calls_first.lock().unwrap().len(), 1);
    assert_eq!(calls_second.lock().unwrap().len(), 1);

    // No state dir: suspend behaves as close and delivers the end notice.
    meeting.suspend().await;
    assert!(meeting.state.lock().unwrap().closed);
    assert_eq!(calls_second.lock().unwrap().len(), 2);
    let last = calls_second.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last["intent"], "meeting_ended");
    assert_eq!(
        last["source_message_id"],
        format!("{}:end", normalize_uuid(&meeting.meeting_uuid))
    );
    // Suspend is idempotent once closed.
    meeting.suspend().await;
    assert_eq!(calls_second.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn start_flush_loop_flushes_after_interval_and_close_stops_it() {
    use std::sync::Mutex;
    use std::time::Duration;

    let clock = MutableClock::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut settings = test_settings();
    settings.chunk_interval_seconds = 10.0;
    settings.speaker_interval_seconds = 1000.0;
    let meeting = VoiceMeeting::new_with_inject(
        settings,
        Some(fake_inject(Arc::clone(&calls), false)),
        clock.clock(),
        None,
    );
    meeting.start();
    meeting.start();
    assert!(meeting.state.lock().unwrap().flush_task.is_some());
    meeting.add_utterance("定期配信の発言です。", None, None);
    tokio::time::sleep(Duration::from_secs(11)).await;
    wait_for_inject_calls(&calls, 1).await;
    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["intent"], "meeting_transcript");
        assert!(
            recorded[0]["content"]
                .as_str()
                .unwrap()
                .contains("参加者(09:00:00): 定期配信の発言です。")
        );
    }
    meeting.close().await;
    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1]["intent"], "meeting_ended");
    assert!(meeting.state.lock().unwrap().closed);
    assert!(meeting.state.lock().unwrap().flush_task.is_none());
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn mark_dirty_saves_state_after_delay_and_close_forgets_it() {
    use std::sync::Mutex;
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("delayed");
    let clock = MutableClock::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let settings = test_settings();
    let meeting = VoiceMeeting::new_with_inject(
        settings.clone(),
        Some(fake_inject(Arc::clone(&calls), false)),
        clock.clock(),
        Some(state_dir.clone()),
    );
    meeting.add_utterance("保存待ちの発言です。", None, None);
    let path = meeting_state_path(&state_dir, &settings);
    assert!(!path.exists());
    tokio::time::sleep(Duration::from_secs(3)).await;
    for _ in 0..5000 {
        if path.is_file() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(path.is_file(), "delayed save did not write state");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("保存待ちの発言です。"));
    meeting.close().await;
    assert!(!path.exists());
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[test]
fn restore_forgets_malformed_and_stale_state_and_sanitizes_state_path() {
    let tmp = tempfile::tempdir().unwrap();
    let mut settings = test_settings();
    settings.anima_name = "sakura.ai".to_string();
    settings.meeting_id = "m 1/2".to_string();
    let state_dir = tmp.path().join("state");
    let path = meeting_state_path(&state_dir, &settings);
    assert_eq!(
        path.file_name().unwrap().to_string_lossy(),
        "sakura_ai__m_1_2.json"
    );
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(&path, "{not json").unwrap();
    assert!(VoiceMeeting::restore(settings.clone(), None, fixed_clock(), &state_dir).is_none());
    assert!(!path.exists());

    let stale_saved_at = base_time() - chrono::Duration::minutes(31);
    let stale = serde_json::json!({
        "version": 1,
        "saved_at": stale_saved_at.to_rfc3339(),
        "meeting_uuid": "bridge-0123456789ab",
        "started": stale_saved_at.to_rfc3339(),
        "seq": 2,
        "delivered": 1,
        "heard": true,
        "calls": 0,
        "buffer": [],
        "lines": [],
        "given": [],
        "pending": [],
        "name_votes": {},
    });
    std::fs::write(&path, python_json_dumps(&stale)).unwrap();
    assert!(VoiceMeeting::restore(settings.clone(), None, fixed_clock(), &state_dir).is_none());
    assert!(!path.exists());

    let fresh_saved_at = base_time() - chrono::Duration::minutes(5);
    let fresh = serde_json::json!({
        "version": 1,
        "saved_at": fresh_saved_at.to_rfc3339(),
        "meeting_uuid": "bridge-0123456789ab",
        "started": "2026-01-01T09:00:00+09:00",
        "seq": 3,
        "delivered": 2,
        "heard": true,
        "calls": 1,
        "buffer": ["参加者(09:00:10): フラッシュ後"],
        "lines": [
            ["2026-01-01T09:00:00+09:00", "参加者", "最初"],
            ["2026-01-01T09:00:10+09:00", "参加者", "フラッシュ後"]
        ],
        "given": [
            ["2026-01-01T09:00:00+09:00", "参加者", "最初"],
            ["2026-01-01T09:00:00+09:00", "参加者", "最初"]
        ],
        "pending": [
            ["2026-01-01T09:00:05+09:00", "話者待ち"],
            ["2026-01-01T09:00:06+09:00", ""]
        ],
        "name_votes": {"A": {"高橋": "3.0", "鈴木": 1.5}},
    });
    std::fs::write(&path, python_json_dumps(&fresh)).unwrap();
    let restored =
        VoiceMeeting::restore(settings.clone(), None, fixed_clock(), &state_dir).unwrap();
    {
        let state = restored.state.lock().unwrap();
        assert_eq!(state.seq, 3);
        assert_eq!(state.delivered, 2);
        assert!(state.heard);
        assert_eq!(state.calls, 1);
        assert_eq!(state.buffer, vec!["参加者(09:00:10): フラッシュ後"]);
        assert_eq!(
            state.buffer_chars,
            "参加者(09:00:10): フラッシュ後".chars().count() + 1
        );
        assert!(state.gap_pending);
        assert_eq!(
            state.lines,
            vec![
                SpeakerLine::new(base_time().with_timezone(&Utc), "参加者", "最初"),
                SpeakerLine::new(
                    base_time().with_timezone(&Utc) + chrono::Duration::seconds(5),
                    UNLABELED,
                    "話者待ち"
                ),
                SpeakerLine::new(
                    base_time().with_timezone(&Utc) + chrono::Duration::seconds(6),
                    UNLABELED,
                    ""
                ),
                SpeakerLine::new(
                    base_time().with_timezone(&Utc) + chrono::Duration::seconds(10),
                    "参加者",
                    "フラッシュ後"
                ),
            ]
        );
        assert_eq!(state.given.len(), 1);
        assert_eq!(state.pending.len(), 0);
        assert_eq!(
            state.name_votes["A"],
            vec![("高橋".to_string(), 3.0), ("鈴木".to_string(), 1.5)]
        );
    }
    restored.forget_saved();
    assert!(!path.exists());
}

#[tokio::test]
async fn save_writes_speakers_state_and_restore_loads_it() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("speakers");
    let settings = named_settings("speaker-anima", "speaker-m", 90.0);
    let clock = fixed_clock();
    let meeting = VoiceMeeting::new_with_inject(
        settings.clone(),
        None,
        clock.clone(),
        Some(state_dir.clone()),
    );
    let answer = serde_json::json!({
        "words": [
            {"type": "word", "text": "こんにちは", "start": 0.1, "end": 0.5, "speaker_id": "s0"}
        ]
    });
    meeting.use_speakers(fake_answers(vec![answer]));
    let audio = vec![1u8; 32000];
    meeting.add_utterance("こんにちは", Some(&audio), Some(base_time()));
    meeting.label_pending().await;
    meeting.save();
    if let Some(handle) = meeting.state.lock().unwrap().save_handle.take() {
        handle.abort();
    }
    let path = meeting_state_path(&state_dir, &settings);
    assert!(path.is_file());
    let speakers_path = speakers_state_path(&path);
    assert!(speakers_path.is_file());
    let speaker_text = std::fs::read_to_string(&speakers_path).unwrap();
    assert!(speaker_text.contains("\"count\": 1"));
    let restored = VoiceMeeting::restore(settings, None, clock, &state_dir).unwrap();
    {
        let state = restored.state.lock().unwrap();
        assert_eq!(state.restored_speakers.as_ref().unwrap()["count"], 1);
    }
    {
        let state = restored.state.lock().unwrap();
        assert_eq!(state.lines.len(), 1);
        assert_eq!(state.lines[0].speaker, "話者A");
    }
    restored.forget_saved();
    assert!(!speakers_path.exists());
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn bridge_page_helpers_choose_last_reachable_meeting_and_report_errors() {
    use futures_util::future::BoxFuture;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    let _registry_guard = REGISTRY_TEST_LOCK.lock().await;
    let clock = MutableClock::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let inject = fake_inject(Arc::clone(&calls), false);
    assert_json_eq(
        &post_meeting_chat("helper-absent", "x").await,
        &serde_json::json!({"posted": false, "error": "not in a meeting"}),
    );
    assert_json_eq(
        &show_meeting_board("helper-absent", "x").await,
        &serde_json::json!({"ok": false, "shared": false, "error": "not in a meeting"}),
    );
    assert_json_eq(
        &leave_meeting("helper-absent").await,
        &serde_json::json!({"leaving": false, "error": "not in a meeting"}),
    );

    let requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let answers = Arc::new(Mutex::new(VecDeque::from(vec![
        serde_json::json!({"ok": true, "shared": true}),
        serde_json::json!({"posted": true}),
        serde_json::json!({"leaving": true}),
    ])));
    let page: PageAsk = {
        let requests = Arc::clone(&requests);
        let answers = Arc::clone(&answers);
        Arc::new(move |request: serde_json::Value, wait: f64| {
            requests
                .lock()
                .unwrap()
                .push(serde_json::json!({"request": request, "wait": wait}));
            let answer = answers.lock().unwrap().pop_front();
            let future: BoxFuture<'static, Option<serde_json::Value>> = Box::pin(async move {
                match answer {
                    Some(serde_json::Value::Null) | None => None,
                    Some(value) => Some(value),
                }
            });
            future
        })
    };
    let settings_m1 = named_settings("helper-pick", "m1", 90.0);
    let settings_m2 = named_settings("helper-pick", "m2", 90.0);
    let (m1, _) = VoiceMeeting::attach(settings_m1, Some(Arc::clone(&inject)), clock.clock(), None);
    let (m2, _) = VoiceMeeting::attach(settings_m2, Some(Arc::clone(&inject)), clock.clock(), None);
    m1.set_page(Some(Arc::clone(&page)), true);
    m2.set_page(None, true);
    assert_json_eq(
        &show_meeting_board("helper-pick", "ボードです").await,
        &serde_json::json!({"ok": true, "shared": true}),
    );
    assert_json_eq(
        &post_meeting_chat("helper-pick", "チャットです").await,
        &serde_json::json!({"posted": true}),
    );
    assert_json_eq(
        &leave_meeting("helper-pick").await,
        &serde_json::json!({"leaving": true}),
    );
    assert_json_eq(
        &serde_json::json!(requests.lock().unwrap().clone()),
        &serde_json::json!([
            {"request": {"type": "meeting_board", "text": "ボードです"}, "wait": 40.0},
            {"request": {"type": "meeting_chat", "text": "チャットです"}, "wait": 15.0},
            {"request": {"type": "meeting_leave"}, "wait": 5.0},
        ]),
    );
    let m1_lines: Vec<serde_json::Value> = m1
        .state
        .lock()
        .unwrap()
        .lines
        .iter()
        .map(|line| line_json_value(line, *m1.started.offset()))
        .collect();
    assert_eq!(m1_lines.len(), 2);
    assert_eq!(m1_lines[0]["speaker"], "さくら");
    assert_eq!(m1_lines[0]["text"], "[ボードに記載] ボードです");
    assert_eq!(m1_lines[1]["text"], "[チャットに書き込み] チャットです");
    assert!(m2.state.lock().unwrap().lines.is_empty());

    // Once m1 is gone, the last attending meeting (m2, unreachable) is tried.
    m1.close().await;
    assert_json_eq(
        &show_meeting_board("helper-pick", "ボードです").await,
        &serde_json::json!({"ok": false, "shared": false, "error": "this meeting has no board"}),
    );
    assert_json_eq(
        &post_meeting_chat("helper-pick", "チャットです").await,
        &serde_json::json!({"posted": false, "error": "the meeting page cannot reach the meeting chat"}),
    );
    assert_json_eq(
        &leave_meeting("helper-pick").await,
        &serde_json::json!({"leaving": false, "error": "the meeting page cannot leave the meeting"}),
    );
    m2.close().await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn suspend_open_meetings_saves_stateful_and_closes_stateless_meetings() {
    use std::sync::Mutex;

    let _registry_guard = REGISTRY_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("suspend-open");
    let clock = MutableClock::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let inject = fake_inject(Arc::clone(&calls), false);
    let settings_saved = named_settings("helper-suspend", "s1", 90.0);
    let settings_plain = named_settings("helper-suspend", "s2", 90.0);
    let (saved, _) = VoiceMeeting::attach(
        settings_saved.clone(),
        Some(Arc::clone(&inject)),
        clock.clock(),
        Some(state_dir.clone()),
    );
    let (plain, _) = VoiceMeeting::attach(
        settings_plain,
        Some(Arc::clone(&inject)),
        clock.clock(),
        None,
    );
    saved.add_utterance("残す発言です。", None, None);
    plain.add_utterance("閉じる発言です。", None, None);
    suspend_open_meetings().await;
    assert!(saved.state.lock().unwrap().closed);
    assert!(plain.state.lock().unwrap().closed);
    let path = meeting_state_path(&state_dir, &settings_saved);
    assert!(path.is_file());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("残す発言です。"));
    // The stateless meeting closed, flushing its chunk and the end notice.
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert_eq!(
        post_meeting_chat("helper-suspend", "x").await,
        serde_json::json!({"posted": false, "error": "not in a meeting"})
    );
    let restored = VoiceMeeting::restore(settings_saved, None, clock.clock(), &state_dir).unwrap();
    assert_eq!(
        restored.state.lock().unwrap().buffer,
        vec!["参加者(09:00:00): 残す発言です。"]
    );
    restored.forget_saved();
}
