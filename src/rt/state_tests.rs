use super::*;
use serde_json::json;

#[test]
fn python_json_formatting_matches_v1_shapes() {
    let v = json!({"ts": "2026-01-01", "type": "x", "meta": {"b": 1, "a": [1, 2]}});
    assert_eq!(
        serialize_json_compact(&v),
        r#"{"ts": "2026-01-01", "type": "x", "meta": {"b": 1, "a": [1, 2]}}"#
    );
    assert_eq!(
        serialize_json(&v, Some(2), false),
        "{\n  \"ts\": \"2026-01-01\",\n  \"type\": \"x\",\n  \"meta\": {\n    \"b\": 1,\n    \"a\": [\n      1,\n      2\n    ]\n  }\n}"
    );
    assert_eq!(serialize_json(&json!({}), Some(2), false), "{}");
    assert_eq!(serialize_json(&json!([]), Some(2), false), "[]");
    assert_eq!(
        serialize_json(&json!({"b": 1, "a": 2}), Some(2), true),
        "{\n  \"a\": 2,\n  \"b\": 1\n}"
    );
    assert_eq!(serialize_json_compact(&json!("日本語")), "\"日本語\"");
}

#[test]
fn python_float_json_formatting_matches_python_repr() {
    for (value, expected) in [
        (0.0_f64, "0.0"),
        (-0.0_f64, "-0.0"),
        (1.0_f64, "1.0"),
        (100.0_f64, "100.0"),
        (0.0001_f64, "0.0001"),
        (0.004_f64, "0.004"),
        (0.010935_f64, "0.010935"),
        (0.000013_f64, "1.3e-05"),
        (-0.000013_f64, "-1.3e-05"),
        (1e15_f64, "1000000000000000.0"),
        (1e16_f64, "1e+16"),
        (1e20_f64, "1e+20"),
        (1.2345675_f64, "1.2345675"),
        // Exact ties at 17 digits: Python rounds half to even.
        (1_499_264_646_733_771.2_f64, "1499264646733771.2"),
        (-901_518_524_066_810.2_f64, "-901518524066810.2"),
        (5e-324_f64, "5e-324"),
        (1.797_693_134_862_315_7e308_f64, "1.7976931348623157e+308"),
    ] {
        let v = json!({"x": value});
        assert_eq!(
            serialize_json_compact(&v),
            format!("{{\"x\": {expected}}}"),
            "float {value:?}"
        );
    }
}

#[test]
fn iso_formatting_omits_zero_micros_and_roundtrips() {
    let offset = app_offset();
    let dt = offset
        .with_ymd_and_hms(2026, 4, 5, 12, 34, 56)
        .single()
        .unwrap()
        .checked_add_signed(Duration::microseconds(123456))
        .unwrap();
    assert_eq!(format_iso(&dt), "2026-04-05T12:34:56.123456+09:00");
    let parsed = parse_iso_aware(&format_iso(&dt)).unwrap();
    assert_eq!(parsed, dt);
    let no_micros = offset
        .with_ymd_and_hms(2026, 4, 5, 12, 34, 56)
        .single()
        .unwrap();
    assert_eq!(format_iso(&no_micros), "2026-04-05T12:34:56+09:00");
    assert_eq!(parse_iso_aware("2026-04-05T12:34:56").unwrap(), no_micros);
}

#[test]
fn atomic_writes_create_parents_mode_and_fsync() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/state.txt");
    atomic_write_text(&path, "hello", Some(0o600), true).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let json_path = dir.path().join("data.json");
    atomic_write_json(&json_path, &json!({"a": 1})).unwrap();
    assert_eq!(
        std::fs::read_to_string(&json_path).unwrap(),
        "{\n  \"a\": 1\n}\n"
    );
    let compact = dir.path().join("compact.json");
    atomic_write_json_opts(&compact, &json!({"a": 1}), &JsonWriteOptions::compact()).unwrap();
    assert_eq!(std::fs::read_to_string(&compact).unwrap(), r#"{"a": 1}"#);
    assert_eq!(cleanup_tmp_files(&dir.path().join("missing"), "."), 0);
    std::fs::write(dir.path().join(".stale.tmp"), "x").unwrap();
    std::fs::write(dir.path().join("keep.tmp"), "x").unwrap();
    assert_eq!(cleanup_tmp_files(dir.path(), "."), 1);
    assert!(dir.path().join("keep.tmp").exists());
}

#[test]
fn append_jsonl_supports_compact_and_raw_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log/x.jsonl");
    append_jsonl_locked(
        &path,
        Some(&json!({"a": 1, "b": "日本語"})),
        None,
        true,
        false,
    )
    .unwrap();
    append_jsonl_locked(&path, None, Some("{\"raw\": true}\r\n"), false, false).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"a\": 1, \"b\": \"日本語\"}\n{\"raw\": true}\n"
    );
    assert!(path.with_file_name("x.jsonl.lock").exists());
    assert!(append_jsonl_locked(&path, None, Some("a\nb"), false, true).is_err());
}

#[test]
fn update_json_locks_callback_and_handles_missing_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let opts = UpdateJsonOptions::default();
    let result = update_json(&path, &opts, |v| {
        v.as_object_mut().unwrap().insert("x".into(), json!(1));
        Ok(())
    })
    .unwrap();
    assert_eq!(result, json!({"x": 1}));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\n  \"x\": 1\n}\n"
    );
    assert!(path.with_file_name("state.json.lock").exists());

    // Unchanged object is not rewritten when write_if_missing is false.
    let no_write = UpdateJsonOptions::new(None, false, false);
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    update_json(&path, &no_write, |_| Ok(())).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        before
    );

    // Missing + write_if_missing=false leaves the file missing.
    let missing = dir.path().join("missing.json");
    update_json(&missing, &no_write, |_| Ok(())).unwrap();
    assert!(!missing.exists());

    // Non-object file rejected.
    std::fs::write(&path, "[]").unwrap();
    let err = update_json(&path, &opts, |_| Ok(())).unwrap_err();
    assert!(err.to_string().contains("Expected a JSON object in"));
}

#[test]
fn heartbeat_files_and_pacing_follow_v1() {
    let dir = tempfile::tempdir().unwrap();
    let anima = dir.path().join("alice");
    assert_eq!(read_current_state(&anima), "status: idle");
    update_current_state(&anima, "status: working\n").unwrap();
    assert_eq!(read_current_state(&anima), "status: working\n");

    let offset = app_offset();
    let done_at = offset
        .with_ymd_and_hms(2026, 4, 5, 10, 0, 0)
        .single()
        .unwrap();
    let report = json!({
        "ts": format_iso(&done_at),
        "next_wake_minutes": 12,
        "wake_reason": "check mail"
    });
    write_heartbeat_done(&anima, &report).unwrap();
    assert_eq!(
        std::fs::read_to_string(heartbeat_done_path(&anima)).unwrap(),
        "{\n  \"ts\": \"2026-04-05T10:00:00+09:00\",\n  \"next_wake_minutes\": 12,\n  \"wake_reason\": \"check mail\"\n}\n"
    );
    let done = read_heartbeat_done(&anima, None).unwrap();
    assert!(read_heartbeat_done(&anima, Some(&(done_at + Duration::seconds(1)))).is_none());

    let cycle_start = done_at - Duration::minutes(5);
    let next = build_next_wake(&done, &cycle_start, 30, 20).unwrap();
    assert_eq!(next["minutes"], 20);
    assert_eq!(next["set_at"], "2026-04-05T10:00:00+09:00");
    assert_eq!(next["due_at"], "2026-04-05T10:20:00+09:00");
    assert_eq!(next["reason"], "check mail");
    write_heartbeat_next(&anima, &Value::Object(next)).unwrap();
    let record = read_next_wake(&anima).unwrap();
    assert_eq!(record.due_at, done_at + Duration::minutes(20));
    let due = self_scheduled_due(&anima, Some(&cycle_start), 30, 20).unwrap();
    assert_eq!(due.0, done_at + Duration::minutes(20));
    assert_eq!(due.1, "check mail");
    let same_start = self_scheduled_due(&anima, Some(&done_at), 30, 20).unwrap();
    assert_eq!(same_start.0, done_at + Duration::minutes(20));
    assert!(self_scheduled_due(&anima, Some(&(done_at + Duration::seconds(1))), 30, 20).is_none());

    assert_eq!(effective_interval_minutes(30.0, 100), 30);
    assert_eq!(effective_interval_minutes(30.0, 200), 15);
    assert_eq!(effective_interval_minutes(30.0, 0), 300);
    assert_eq!(effective_interval_minutes(30.0, 1000), 8);
    assert_eq!(clamp_next_wake_minutes(2, 30, 20), 20);
    assert_eq!(clamp_next_wake_minutes(99, 30, 20), 30);
    assert_eq!(clamp_next_wake_minutes(99, 10, 20), 10);
    let mut status = Map::new();
    status.insert("heartbeat_interval_minutes".into(), json!(45));
    assert_eq!(read_base_interval_from_status(&status, 30), 45);
    status.insert("heartbeat_interval_minutes".into(), json!(true));
    assert_eq!(read_base_interval_from_status(&status, 30), 30);
    status.insert("heartbeat_interval_minutes".into(), json!(1441));
    assert_eq!(read_base_interval_from_status(&status, 30), 30);
}

#[test]
fn time_status_and_atomic_bytes_helpers() {
    use std::os::unix::fs::PermissionsExt;

    let now = now_local();
    assert_eq!(now.offset(), &app_offset());
    let iso = now_iso();
    let parsed = parse_iso_aware(&iso).expect("now_iso is parseable");
    assert_eq!(parsed.offset(), &app_offset());
    assert!((parsed - now).num_seconds().abs() < 2);
    let today = today_local();
    assert!(parse_iso_aware(&today.to_string()).is_some());

    let dir = tempfile::tempdir().unwrap();
    let anima = dir.path().join("alice");
    std::fs::create_dir_all(&anima).unwrap();
    let status_path = anima.join("status.json");
    std::fs::write(
        &status_path,
        r#"{"model":"m","heartbeat_interval_minutes":45}"#,
    )
    .unwrap();
    assert_eq!(
        read_json_object_opt(&status_path).unwrap()["model"],
        json!("m")
    );
    assert!(read_json_object_opt(&anima.join("missing.json")).is_none());
    let status = read_status(&anima);
    assert_eq!(status["model"], json!("m"));
    assert!(read_status(&dir.path().join("nobody")).is_empty());

    assert_eq!(heartbeat_done_path(&anima), anima.join(HEARTBEAT_DONE_FILE));
    assert_eq!(heartbeat_next_path(&anima), anima.join(HEARTBEAT_NEXT_FILE));
    assert_eq!(current_state_path(&anima), anima.join(CURRENT_STATE_FILE));
    let with_mode = UpdateJsonOptions::with_mode(0o600);
    assert_eq!(with_mode.mode, Some(0o600));
    assert!(!with_mode.always_write);
    assert!(with_mode.write_if_missing);

    let path = dir.path().join("state/bytes.bin");
    atomic_write_bytes(&path, b"bytes", Some(0o640), true).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"bytes");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    atomic_write_bytes(&path, b"replaced", None, false).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"replaced");

    let text_path = dir.path().join("state/plain.txt");
    atomic_write_text(&text_path, "hello", Some(0o600), true).unwrap();
    assert_eq!(std::fs::read_to_string(&text_path).unwrap(), "hello");
    assert_eq!(
        std::fs::metadata(&text_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}
