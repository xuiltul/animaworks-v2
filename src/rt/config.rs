//! Typed config read/write compatible with v1 `DATA/config.json`.
//!
//! Mirrors `core/config/io.py`, `core/config/schemas.py`,
//! `core/config/model_config.py`, `core/config/resolver.py` and
//! `core/config/model_mode.py` for the sections needed by the runtime port.

mod io;
mod model;
mod schema_a;
mod schema_b;
mod schema_c;
mod schema_d;
mod schema_e;

pub use io::*;
#[allow(unused_imports)]
pub use model::*;
#[allow(unused_imports)]
pub use schema_a::*;
#[allow(unused_imports)]
pub use schema_b::*;
#[allow(unused_imports)]
pub use schema_c::*;
pub use schema_d::*;
pub use schema_e::*;

pub const DEFAULT_ANIMA_MODEL: &str = "claude-sonnet-5-5";
pub const DEFAULT_LOCAL_LLM_BASE_URL: &str = "http://127.0.0.1:11434";
pub const DEFAULT_LOCAL_LLM_MODEL: &str = "ollama/qwen2.5-coder:14b";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn config_default_sections_match_v1_shapes() {
        let config = Config::default();
        assert_eq!(config.locale, "ja");
        assert_eq!(config.locale, "ja");
        assert_eq!(config.system.mode, "server");
        assert_eq!(config.credentials.len(), 1);
        assert_eq!(config.credentials["anthropic"].r#type, "api_key");
        assert_eq!(config.anima_defaults.model, DEFAULT_ANIMA_MODEL);
        assert_eq!(config.anima_defaults.credential, "anthropic");
        assert_eq!(config.anima_defaults.max_tokens, 8192);
        assert_eq!(config.activity_level, 100);
        assert_eq!(config.heartbeat.interval_minutes, 30);
        assert_eq!(config.server.keepalive_interval, 30);
        assert_eq!(config.server.internal_api_auth, "enforce");
        assert_eq!(config.prompt.system_prompt_target_tokens, 6000);
        assert_eq!(
            config.background_task.eligible_tools["run_command"].threshold_s,
            60
        );
        assert_eq!(config.activity_log.rotation_time, "05:00");
    }

    #[test]
    fn unknown_keys_and_housekeeping_legacy_are_preserved() {
        let v = json!({
            "locale": "en",
            "custom_root": {"a": 1},
            "server": {"custom_server": true},
            "housekeeping": {"suppressed_messages_max_size_mb": 42}
        });
        let c = Config::from_value(v).unwrap();
        assert_eq!(c.locale, "en");
        assert_eq!(c.housekeeping.suppressed_messages_max_size_mb, 42);
        assert_eq!(c.housekeeping.sdk_bash_injection_max_size_mb, 42);
        let out = c.to_value();
        assert_eq!(out["custom_root"], json!({"a": 1}));
        assert_eq!(out["server"]["custom_server"], json!(true));
    }

    #[test]
    fn mode_resolution_priorities_and_patterns() {
        // models.json in the data dir outranks config.model_modes, so point the
        // data dir at an empty temp dir instead of the machine's real one.
        let _env_guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old_env = std::env::var("ANIMAWORKS_DATA_DIR").ok();
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: protected by TEST_ENV_LOCK, the only lock around tests that
        // mutate ANIMAWORKS_DATA_DIR.
        unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", tmp.path()) };
        let result = std::panic::catch_unwind(mode_resolution_body);
        match old_env {
            // SAFETY: as above.
            Some(v) => unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", v) },
            None => unsafe { std::env::remove_var("ANIMAWORKS_DATA_DIR") },
        }
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    fn mode_resolution_body() {
        let mut config = Config::default();
        assert_eq!(
            resolve_execution_mode(&config, "claude-sonnet-5-5", None),
            "S"
        );
        assert_eq!(resolve_execution_mode(&config, "codex/gpt-5.4", None), "C");
        assert_eq!(resolve_execution_mode(&config, "unknown-model", None), "A");
        assert_eq!(
            resolve_execution_mode(&config, "claude-sonnet-5-5", Some("a1f")),
            "A"
        );
        config.model_modes.insert("claude-*".into(), "A".into());
        assert_eq!(
            resolve_execution_mode(&config, "claude-sonnet-5-5", None),
            "A"
        );
        assert_eq!(normalise_mode("assisted"), "A");
        assert_eq!(normalise_mode("a1"), "S");
        assert_eq!(normalise_mode("weird"), "A");
    }

    #[test]
    fn schedule_validation_matches_v1() {
        assert!(
            serde_json::from_value::<ActivityScheduleEntry>(json!({
                "start": "09:00", "end": "18:00", "level": 100
            }))
            .is_ok()
        );
        assert!(
            serde_json::from_value::<ActivityScheduleEntry>(json!({
                "start": "09:00", "end": "09:00", "level": 100
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ActivityScheduleEntry>(json!({
                "start": "9:00", "end": "18:00", "level": 100
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ActivityScheduleEntry>(json!({
                "start": "09:00", "end": "18:00", "level": 5
            }))
            .is_err()
        );
    }

    #[test]
    fn config_io_load_update_save_and_unknown_preservation() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let _env_guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let path = data.join("config.json");
        assert_eq!(config_path(Some(&data)), path);
        assert_eq!(ConfigPathArg::resolve_config_path(()), config_path(None));
        invalidate_cache();

        // Missing config loads defaults; a no-op update does not create it.
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded.locale, "ja");
        assert_eq!(load_config(path.clone()).unwrap().locale, "ja");
        assert_eq!(load_config(Some(data.as_path())).unwrap().locale, "ja");
        assert_eq!(load_config(&path).unwrap().locale, "ja");
        assert_eq!(load_config(path.as_path()).unwrap().locale, "ja");
        let noop = update_config_at(&path, |_| Ok(())).unwrap();
        assert!(!path.exists());
        assert_eq!(noop.locale, "ja");

        // A real update from missing writes typed defaults and gets 0600.
        let changed = update_config_at(&path, |c| {
            c.locale = "en".into();
            Ok(())
        })
        .unwrap();
        assert_eq!(changed.locale, "en");
        assert!(path.is_file());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(disk["locale"], "en");
        assert_eq!(disk["system"]["mode"], "server");
        assert_eq!(load_config(&path).unwrap().locale, "en");

        // Raw unknown keys survive load -> update -> disk, and errors abort
        // without touching the file.
        write_config_value(
            &path,
            &json!({
                "locale": "en",
                "custom_root": {"nested": [1, 2]},
                "server": {"custom_server": true},
                "credentials": {
                    "anthropic": {"type": "api_key", "api_key": "plain"},
                    "custom": {"type": "api_key", "base_url": "keep-me"}
                }
            }),
        )
        .unwrap();
        invalidate_cache();
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded.locale, "en");
        assert_eq!(loaded.to_value()["custom_root"], json!({"nested": [1, 2]}));
        let before = fs::read_to_string(&path).unwrap();
        assert!(
            update_config_at(&path, |c| {
                c.locale = "de".into();
                Err(anyhow::anyhow!("closure failed"))
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        let updated = update_config_at(&path, |c| {
            c.locale = "fr".into();
            Ok(())
        })
        .unwrap();
        assert_eq!(updated.locale, "fr");
        let disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(disk["locale"], "fr");
        assert_eq!(disk["custom_root"], json!({"nested": [1, 2]}));
        assert_eq!(disk["server"]["custom_server"], json!(true));
        // No vault key exists, so plaintext credentials stay plaintext.
        assert_eq!(disk["credentials"]["anthropic"]["api_key"], "plain");
        assert_eq!(disk["credentials"]["custom"]["base_url"], "keep-me");

        // save_config_at and save_config both write mode 0600.
        let mut saved = Config::default();
        saved.locale = "es".into();
        let explicit = tmp.path().join("explicit.json");
        save_config_at(&saved, &explicit).unwrap();
        assert_eq!(read_json(&explicit)["locale"], "es");
        let save_dir = tmp.path().join("save-data");
        save_config(&saved, Some(&save_dir)).unwrap();
        let saved_path = save_dir.join("config.json");
        assert_eq!(read_json(&saved_path)["locale"], "es");
        assert_eq!(
            fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        invalidate_cache();
    }

    #[test]
    fn config_update_promotes_and_preserves_vault_credentials() {
        use std::fs;

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let path = data.join("config.json");
        invalidate_cache();
        let vault = crate::rt::vault::VaultManager::new(&data);
        vault.generate_key().unwrap();
        write_config_value(
            &path,
            &json!({
                "credentials": {
                    "anthropic": {"type": "api_key", "api_key": "sk-secret"},
                    "openai": {
                        "type": "api_key",
                        "keys": {"api_key": "key-secret", "project": "plain-project"}
                    }
                },
                "animas": {"alice": {"supervisor": "boss"}}
            }),
        )
        .unwrap();
        invalidate_cache();
        let config = update_config_at(&path, |_| Ok(())).unwrap();
        let disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            disk["credentials"]["anthropic"]["api_key"],
            json!({"$vault": "ANTHROPIC_API_KEY"})
        );
        assert_eq!(
            disk["credentials"]["openai"]["keys"]["api_key"],
            json!({"$vault": "OPENAI_API_KEY"})
        );
        assert_eq!(
            disk["credentials"]["openai"]["keys"]["project"],
            "plain-project"
        );
        assert_eq!(
            vault.get("shared", "ANTHROPIC_API_KEY").as_deref(),
            Some("sk-secret")
        );
        assert_eq!(
            vault.get("shared", "OPENAI_API_KEY").as_deref(),
            Some("key-secret")
        );
        assert_eq!(config.credentials["anthropic"].api_key, "sk-secret");

        // Loading resolves refs and updating the secret keeps the reference.
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded.credentials["anthropic"].api_key, "sk-secret");
        let updated = update_config_at(&path, |c| {
            c.credentials.get_mut("anthropic").unwrap().api_key = "sk-new".into();
            Ok(())
        })
        .unwrap();
        assert_eq!(updated.credentials["anthropic"].api_key, "sk-new");
        let disk: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            disk["credentials"]["anthropic"]["api_key"],
            json!({"$vault": "ANTHROPIC_API_KEY"})
        );
        assert_eq!(
            vault.get("shared", "ANTHROPIC_API_KEY").as_deref(),
            Some("sk-new")
        );
        invalidate_cache();
    }

    #[test]
    fn resolve_anima_config_merges_status_and_anima_layers() {
        use std::fs;

        let tmp = tempfile::tempdir().unwrap();
        let config = Config::from_value(json!({
            "animas": {
                "alice": {
                    "supervisor": "boss",
                    "speciality": "entry-spec",
                    "heartbeat_enabled": false,
                    "token_budget_monthly": 500
                },
                "bob": {
                    "supervisor": "alice",
                    "speciality": "support",
                    "heartbeat_enabled": false,
                    "token_budget_monthly": 250
                }
            },
            "anima_defaults": {
                "model": DEFAULT_ANIMA_MODEL,
                "credential": "anthropic"
            },
            "credentials": {
                "anthropic": {"type": "api_key", "api_key": "k"}
            }
        }))
        .unwrap();

        let alice_dir = tmp.path().join("alice");
        fs::create_dir_all(&alice_dir).unwrap();
        fs::write(
            alice_dir.join("status.json"),
            json!({
                "model": "status-model",
                "speciality": "ops",
                "heartbeat_enabled": true,
                "token_budget_monthly": 1000
            })
            .to_string(),
        )
        .unwrap();
        let (alice, credential) = resolve_anima_config(&config, "alice", Some(&alice_dir)).unwrap();
        assert_eq!(alice.model, "status-model");
        assert_eq!(alice.speciality.as_deref(), Some("ops"));
        assert_eq!(alice.supervisor.as_deref(), Some("boss"));
        assert!(alice.heartbeat_enabled);
        assert_eq!(alice.token_budget_monthly, Some(1000));
        assert_eq!(credential.r#type, "api_key");
        assert_eq!(credential.api_key, "k");

        let bob_dir = tmp.path().join("bob");
        fs::create_dir_all(&bob_dir).unwrap();
        let (bob, _) = resolve_anima_config(&config, "bob", Some(&bob_dir)).unwrap();
        assert_eq!(bob.model, DEFAULT_ANIMA_MODEL);
        assert_eq!(bob.supervisor.as_deref(), Some("alice"));
        assert_eq!(bob.speciality.as_deref(), Some("support"));
        assert!(!bob.heartbeat_enabled);
        assert_eq!(bob.token_budget_monthly, Some(250));

        let (carol, _) = resolve_anima_config(&config, "carol", None).unwrap();
        assert_eq!(carol.model, DEFAULT_ANIMA_MODEL);

        let carol_dir = tmp.path().join("carol");
        fs::create_dir_all(&carol_dir).unwrap();
        fs::write(
            carol_dir.join("status.json"),
            json!({"credential": "missing-cred"}).to_string(),
        )
        .unwrap();
        let err = resolve_anima_config(&config, "carol", Some(&carol_dir))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Credential 'missing-cred' (for anima 'carol') not found in config.credentials"
        );
    }

    #[test]
    fn update_config_uses_the_data_dir_environment() {
        use std::fs;

        let _env_guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old_env = std::env::var("ANIMAWORKS_DATA_DIR").ok();
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        // SAFETY: protected by TEST_ENV_LOCK, the only lock around tests that
        // mutate ANIMAWORKS_DATA_DIR.
        unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", data.to_str().unwrap()) };
        invalidate_cache();
        let config = update_config(|c| {
            c.locale = "pt".into();
            Ok(())
        })
        .unwrap();
        assert_eq!(config.locale, "pt");
        let disk = read_json(&data.join("config.json"));
        assert_eq!(disk["locale"], "pt");
        match old_env {
            Some(value) => unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", value) },
            None => unsafe { std::env::remove_var("ANIMAWORKS_DATA_DIR") },
        }
        invalidate_cache();
    }

    fn read_json(path: &std::path::Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }
}
