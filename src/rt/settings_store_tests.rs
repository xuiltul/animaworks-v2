use super::*;
use serde_json::json;
use std::fs;

fn temp_data() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn assert_settings_write_allowed_uses_explicit_role() {
    let temp = temp_data();
    let data = temp.path();
    let anima = data.join("animas").join("alice");
    fs::create_dir_all(&anima).unwrap();
    let status_path = anima.join("status.json");
    fs::write(&status_path, "{}\n").unwrap();

    assert!(assert_settings_write_allowed(Some(&status_path), data, "root").is_ok());
    let error = assert_settings_write_allowed(Some(&status_path), data, "anima").unwrap_err();
    assert_eq!(
        error,
        SettingsError::Os("Process role 'anima' cannot write root-owned settings".to_string())
    );
    assert!(update_status(&anima, data, "anima", |_| {}).is_err());
}

#[test]
fn status_and_text_writers_persist_with_explicit_data_dir() {
    let temp = temp_data();
    let data = temp.path();
    let anima = data.join("animas").join("alice");
    fs::create_dir_all(&anima).unwrap();
    fs::write(anima.join("status.json"), "{}\n").unwrap();

    update_status(&anima, data, "root", |status| {
        status.insert("enabled".into(), Value::Bool(false));
        status.insert("restart_requested".into(), Value::Bool(true));
    })
    .unwrap();
    let status = crate::rt::state::read_status(&anima);
    assert_eq!(status["enabled"], json!(false));
    assert_eq!(status["restart_requested"], json!(true));

    write_identity(&anima, "identity", data, "root").unwrap();
    write_soul(&anima, "soul", data, "root").unwrap();
    write_agents(&anima, "agents", data, "root").unwrap();
    write_injection(&anima, "injection", data, "root").unwrap();
    assert_eq!(
        fs::read_to_string(anima.join("IDENTITY.md")).unwrap(),
        "identity"
    );
    assert_eq!(fs::read_to_string(anima.join("SOUL.md")).unwrap(), "soul");
    assert_eq!(
        fs::read_to_string(anima.join("AGENTS.md")).unwrap(),
        "injection"
    );

    let mut permissions = Map::new();
    permissions.insert("version".into(), json!(1));
    permissions.insert("file_roots".into(), json!(["/"]));
    write_permissions(&anima, &permissions, data, "root").unwrap();
    let saved: Value =
        serde_json::from_str(&fs::read_to_string(anima.join("permissions.json")).unwrap()).unwrap();
    assert_eq!(saved, Value::Object(permissions));
}

#[test]
fn smart_update_model_changes_family_credential_and_clears_fields() {
    let temp = temp_data();
    let data = temp.path();
    fs::write(
        data.join("config.json"),
        r#"{
  "credentials": {
    "anthropic": {"type": "api_key", "api_key": "a"},
    "openai": {"type": "api_key", "api_key": "o"}
  },
  "anima_defaults": {"credential": "anthropic"},
  "animas": {"alice": {}}
}
"#,
    )
    .unwrap();
    let anima = data.join("animas").join("alice");
    fs::create_dir_all(&anima).unwrap();
    fs::write(
        anima.join("status.json"),
        r#"{"model":"claude-sonnet","credential":"anthropic","execution_mode":"A","thinking":true,"max_tokens":100}"#,
    )
    .unwrap();

    let result = smart_update_model(&anima, data, "openai/gpt-4o", None, "root").unwrap();
    assert_eq!(result["model"], json!("openai/gpt-4o"));
    assert_eq!(result["credential"], json!("openai"));
    assert_eq!(result["family_changed"], json!(true));
    assert_eq!(result["cleared_fields"], json!(["thinking", "max_tokens"]));
    let status = crate::rt::state::read_status(&anima);
    assert_eq!(status["model"], json!("openai/gpt-4o"));
    assert_eq!(status["credential"], json!("openai"));
    assert!(!status.contains_key("thinking"));
    assert!(!status.contains_key("max_tokens"));
}

#[test]
fn update_status_model_clears_empty_background_fields() {
    let temp = temp_data();
    let data = temp.path();
    let anima = data.join("animas").join("alice");
    fs::create_dir_all(&anima).unwrap();
    fs::write(
        anima.join("status.json"),
        r#"{"model":"m","background_model":"b","background_credential":"c"}"#,
    )
    .unwrap();
    update_status_model(
        &anima,
        data,
        Some("m2"),
        None,
        Some(""),
        Some("newcred"),
        "root",
    )
    .unwrap();
    let status = crate::rt::state::read_status(&anima);
    assert_eq!(status["model"], json!("m2"));
    assert!(!status.contains_key("background_model"));
    assert_eq!(status["background_credential"], json!("newcred"));
}

#[test]
fn bootstrap_status_derives_flags() {
    let temp = temp_data();
    let data = temp.path();
    let anima = data.join("animas").join("alice");
    fs::create_dir_all(&anima).unwrap();
    fs::write(anima.join("IDENTITY.md"), "Alice").unwrap();
    fs::write(anima.join("AGENTS.md"), "Agents").unwrap();
    let done = get_bootstrap_status(&anima);
    assert_eq!(done["state"], json!("completed"));
    assert_eq!(done["needs_bootstrap"], json!(false));
    assert_eq!(done["needs_user_input"], json!(false));
    assert_eq!(done["needs_repair"], json!(false));

    fs::write(anima.join("BOOTSTRAP.md"), "setup").unwrap();
    let pending = get_bootstrap_status(&anima);
    assert_eq!(pending["state"], json!("needs_repair"));
    assert_eq!(
        pending["reason"],
        json!("bootstrap_file_left_after_definition")
    );
    assert_eq!(pending["needs_repair"], json!(true));

    fs::write(anima.join("BOOTSTRAP.md.auto_resolved"), "x").unwrap();
    let artifact = get_bootstrap_status(&anima);
    assert_eq!(
        artifact["reason"],
        json!("bootstrap_artifact_requires_repair")
    );
    assert_eq!(
        artifact["validation_errors"],
        json!(["unexpected_bootstrap_artifact:BOOTSTRAP.md.auto_resolved"])
    );
}

#[test]
fn icon_persistence_updates_enabled_slack_channels_only() {
    let temp = temp_data();
    let data = temp.path();
    fs::write(
        data.join("config.json"),
        r#"{
  "image_gen": {"image_style": "anime"},
  "human_notification": {
    "enabled": true,
    "channels": [
      {"type": "slack", "enabled": true, "config": {}},
      {"type": "slack", "enabled": true, "config": {"icon_path_template": "https://cdn/x.png"}},
      {"type": "chatwork", "enabled": true, "config": {}}
    ]
  }
}
"#,
    )
    .unwrap();
    persist_anima_icon_path_template(data, data, "root").unwrap();
    let config = load_config(config_path(Some(data))).unwrap();
    assert_eq!(
        config.human_notification.channels[0]
            .config
            .get("icon_path_template"),
        Some(&json!("/api/animas/{name}/assets/icon.png"))
    );
    assert_eq!(
        config.human_notification.channels[1]
            .config
            .get("icon_path_template"),
        Some(&json!("https://cdn/x.png"))
    );
    assert!(
        !config.human_notification.channels[2]
            .config
            .contains_key("icon_path_template")
    );
}

#[test]
fn icon_style_defaults_to_realistic_and_falls_back_to_anime() {
    let config = |value: serde_json::Value| {
        crate::rt::config::Config::from_value(value).expect("config parses")
    };
    assert_eq!(
        crate::rt::settings_store::icon_style_for_config(&config(serde_json::json!({}))),
        "realistic"
    );
    assert_eq!(
        crate::rt::settings_store::icon_style_for_config(&config(serde_json::json!({
            "image_gen": {"backend": "api"}
        }))),
        "realistic"
    );
    assert_eq!(
        crate::rt::settings_store::icon_style_for_config(&config(serde_json::json!({
            "image_gen": {"image_style": ""}
        }))),
        "anime"
    );
    assert_eq!(
        crate::rt::settings_store::icon_style_for_config(&config(serde_json::json!({
            "image_gen": {"image_style": "anime"}
        }))),
        "anime"
    );
}
