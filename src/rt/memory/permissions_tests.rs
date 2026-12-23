use super::*;
use tempfile::tempdir;

fn layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempdir().unwrap();
    let data = dir.path().join("data");
    let anima = data.join("animas").join("alice");
    fs::create_dir_all(&anima).unwrap();
    (dir, data, anima)
}

#[test]
fn loads_permissions_defaults_explicit_and_malformed() {
    let (_dir, _data, anima) = layout();
    let default = load_permissions(&anima).unwrap();
    assert_eq!(default.file_roots, vec!["/".to_string()]);
    assert!(default.tool_creation.personal);
    assert!(!default.tool_creation.shared);

    fs::write(
            anima.join("permissions.json"),
            r#"{"file_roots":["/a"],"file_roots_readonly":["/b"],"file_roots_denied":["/c"],"tool_creation":{"personal":false,"shared":true}}"#,
        )
        .unwrap();
    let loaded = load_permissions(&anima).unwrap();
    assert_eq!(loaded.file_roots, vec!["/a".to_string()]);
    assert_eq!(loaded.file_roots_readonly, vec!["/b".to_string()]);
    assert_eq!(loaded.file_roots_denied, vec!["/c".to_string()]);
    assert!(!loaded.tool_creation.personal);
    assert!(loaded.tool_creation.shared);

    // An existing but malformed file fails closed (v1 raises) instead of opening everything.
    fs::write(anima.join("permissions.json"), "{invalid").unwrap();
    assert!(load_permissions(&anima).is_err());
    fs::write(anima.join("permissions.json"), "[]").unwrap();
    assert!(load_permissions(&anima).is_err());

    // v1 validates the schema (pydantic): a wrong field type fails closed too, instead of
    // dropping the bad value, and the system prompt sees the same verdict.
    fs::write(
        anima.join("permissions.json"),
        r#"{"commands":{"allow_all":false,"deny":["rm",1]}}"#,
    )
    .unwrap();
    assert!(load_permissions(&anima).is_err());
    assert!(crate::rt::prompt::build::read_permissions(&anima).is_err());
    fs::write(
        anima.join("permissions.json"),
        r#"{"version":2,"commands":{"allow_all":false,"deny":["rm"]}}"#,
    )
    .unwrap();
    let strict = load_permissions(&anima).unwrap();
    assert_eq!(strict.version, 2);
    assert!(!strict.commands.allow_all);
    assert_eq!(strict.commands.deny, vec!["rm".to_string()]);
}

#[test]
fn protected_write_checks_and_helpers() {
    let (_dir, data, anima) = layout();
    let soul = anima.join("SOUL.md");
    let decision = evaluate_protected_write(&anima, &soul).unwrap();
    assert_eq!(decision.reason, "protected_file");
    assert_eq!(decision.protected_path, "SOUL.md");
    let error = protected_write_error(&anima, &soul).unwrap();
    assert!(error.contains("PermissionDenied"));
    assert!(error.contains("SOUL.md"));

    let knowledge = anima.join("knowledge").join("ok.md");
    fs::create_dir_all(knowledge.parent().unwrap()).unwrap();
    assert!(evaluate_protected_write(&anima, &knowledge).is_none());

    let activity = anima.join("activity_log").join("day.jsonl");
    let decision = evaluate_protected_write(&anima, &activity).unwrap();
    assert_eq!(decision.reason, "protected_directory");
    assert_eq!(decision.protected_path, "activity_log");

    let outside = data.join("common_knowledge").join("x.md");
    let error = protected_write_error(&anima, &outside).unwrap();
    assert!(error.contains("Path resolves outside anima directory"));

    assert!(is_under_anima(&soul, &anima));
    assert!(!is_under_anima(&outside, &anima));
    assert_eq!(path_components_string(Path::new("/a/b/c.md")), "a/b/c.md");
    assert!(path_is_relative_to(&soul, &anima));
}

#[test]
fn check_file_permission_allows_own_and_denies_policy_roots() {
    let (_dir, data, anima) = layout();
    let config = Config::default();
    let own = anima.join("knowledge").join("ok.md");
    assert!(check_file_permission(&own, &anima, &data, &config, false, false).is_none());
    assert!(check_file_permission(&own, &anima, &data, &config, true, false).is_none());

    let soul = anima.join("SOUL.md");
    let err = check_file_permission(&soul, &anima, &data, &config, true, false).unwrap();
    assert!(err.contains("protected file"));

    let bob = data.join("animas").join("bob").join("state").join("x.json");
    let err = check_file_permission(&bob, &anima, &data, &config, false, false).unwrap();
    assert!(err.contains("other anima"));

    let root_config = data.join("config.json");
    let err = check_file_permission(&root_config, &anima, &data, &config, true, false).unwrap();
    assert!(err.contains("protected file"));
    assert!(check_file_permission(&root_config, &anima, &data, &config, false, false).is_none());

    let global = data.join("permissions.global.json");
    let err = check_file_permission(&global, &anima, &data, &config, true, false).unwrap();
    assert!(err.contains("permissions.global.json"));

    let denied_root = anima.join("denied");
    fs::write(
        anima.join("permissions.json"),
        serde_json::json!({
            "file_roots": ["/"],
            "file_roots_denied": [denied_root.to_string_lossy()]
        })
        .to_string(),
    )
    .unwrap();
    let denied = denied_root.join("file.md");
    let err = check_file_permission(&denied, &anima, &data, &config, false, false).unwrap();
    assert!(err.contains("explicitly denied directory"));
}

#[test]
fn malformed_permissions_json_denies_instead_of_opening_everything() {
    let (dir, data, anima) = layout();
    let config = Config::default();
    let outside = dir.path().join("outside").join("notes.md");
    fs::create_dir_all(outside.parent().unwrap()).unwrap();
    fs::write(&outside, "x").unwrap();
    // No permissions.json: v1's open default allows the read.
    assert!(check_file_permission(&outside, &anima, &data, &config, false, false).is_none());
    // An existing but malformed permissions.json refuses it.
    fs::write(anima.join("permissions.json"), "{invalid").unwrap();
    let err = check_file_permission(&outside, &anima, &data, &config, false, false).unwrap();
    assert!(err.contains("permissions could not be loaded"), "{err}");
}

#[test]
fn company_shared_write_root_refuses_symlinks_like_v1() {
    let (_dir, data, anima) = layout();
    let company_root = data.join("companies").join("acme");
    fs::create_dir_all(company_root.join("credentials")).unwrap();
    let info = |root: &Path| crate::rt::memory::paths::CompanyInfo {
        name: "acme".to_string(),
        root: root.to_path_buf(),
        knowledge_dir: root.join("knowledge"),
        skills_dir: root.join("skills"),
    };
    // `shared` pointing at a sibling would resolve inside the company dir; v1 still refuses it.
    std::os::unix::fs::symlink(
        company_root.join("credentials"),
        company_root.join("shared"),
    )
    .unwrap();
    assert!(company_shared_write_root(&anima, &data, &info(&company_root)).is_none());
    fs::remove_file(company_root.join("shared")).unwrap();
    fs::create_dir_all(company_root.join("shared")).unwrap();
    let granted = company_shared_write_root(&anima, &data, &info(&company_root)).unwrap();
    assert!(granted.ends_with("companies/acme/shared"));
    // A symlinked company dir is refused too.
    let other = data.join("companies").join("other");
    std::os::unix::fs::symlink(&company_root, &other).unwrap();
    let mut linked = info(&other);
    linked.name = "other".to_string();
    assert!(company_shared_write_root(&anima, &data, &linked).is_none());
}
