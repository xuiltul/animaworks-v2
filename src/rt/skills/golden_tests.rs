use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::index::{
    ExternalSkillRoot, SkillIndex, SkillMetadata, parse_external_roots_array, pointer_for_meta,
};
use crate::rt::prompt::config::Config;
use crate::rt::prompt::skills::active_skill_context;

const FIXTURE_DIR: &str = "tests/fixtures/rt/skill_index";

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_DIR)
}

fn normalize(value: &str, root: &Path) -> String {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut out = value.to_string();
    for candidate in [canonical, root.to_path_buf()] {
        let prefix = candidate.to_string_lossy().to_string();
        out = out.replace(&prefix, "<ROOT>");
    }
    out
}

fn kind_of(meta: &SkillMetadata) -> &'static str {
    if meta.is_external {
        "external"
    } else if meta.is_procedure {
        "procedure"
    } else if meta.is_common {
        "common"
    } else {
        "personal"
    }
}

fn engine_of(meta: &SkillMetadata) -> String {
    meta.source_engine.clone()
}

fn entry_info(meta: &SkillMetadata, anima_dir: &Path, common_dir: &Path, root: &Path) -> Value {
    json!({
        "name": meta.name,
        "kind": kind_of(meta),
        "engine": engine_of(meta),
        "pointer": normalize(
            &pointer_for_meta(anima_dir, common_dir, meta),
            root,
        ),
        "path": normalize(&meta.path.to_string_lossy(), root),
    })
}

fn build_spec_roots(spec: &Value, root: &Path) -> (Vec<Value>, Vec<ExternalSkillRoot>) {
    let mut root_values = Vec::new();
    for entry in spec["external_roots"]
        .as_array()
        .expect("external_roots array")
    {
        let rel = entry["path"].as_str().expect("root path");
        let mut obj = entry.as_object().expect("root object").clone();
        obj.insert(
            "path".to_string(),
            Value::String(root.join(rel).to_string_lossy().to_string()),
        );
        root_values.push(Value::Object(obj));
    }
    let roots = parse_external_roots_array(&root_values);
    (root_values, roots)
}

fn build_tree(spec: &Value, root: &Path) -> Vec<ExternalSkillRoot> {
    fs::create_dir_all(root).expect("create work root");
    for item in spec["files"].as_array().expect("files array") {
        let rel = item["path"].as_str().expect("file path");
        let target = root.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&target, item["content"].as_str().expect("file content")).expect("write file");
    }
    for link in spec["symlinks"].as_array().expect("symlinks array") {
        let rel = link["path"].as_str().expect("symlink path");
        let target = link["target"].as_str().expect("symlink target");
        let link_path = root.join(rel);
        if let Some(parent) = link_path.parent() {
            fs::create_dir_all(parent).expect("create link parent");
        }
        if link_path.exists() || link_path.is_symlink() {
            fs::remove_file(&link_path).expect("remove old symlink");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &link_path).expect("create symlink");
    }

    let (root_values, roots) = build_spec_roots(spec, root);
    let config = json!({
        "version": 1,
        "locale": "ja",
        "system": {"mode": "server", "log_level": "INFO", "timezone": "Asia/Tokyo"},
        "credentials": {"anthropic": {"api_key": "", "base_url": null}},
        "anima_defaults": {"model": "claude-sonnet-4-6", "max_tokens": 1024, "credential": "anthropic"},
        "animas": {"hana": {}},
        "skills": {"external_roots": root_values},
    });
    fs::write(
        root.join("config.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&config).expect("serialize config")
        ),
    )
    .expect("write config");

    let denied: Vec<String> = spec["permissions"]["file_roots_denied"]
        .as_array()
        .expect("denied array")
        .iter()
        .filter_map(Value::as_str)
        .map(|rel| root.join(rel).to_string_lossy().to_string())
        .collect();
    let permissions = json!({"file_roots_denied": denied});
    let anima_dir = root.join("animas").join("hana");
    fs::create_dir_all(&anima_dir).expect("create anima dir");
    fs::write(
        anima_dir.join("permissions.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&permissions).expect("serialize permissions")
        ),
    )
    .expect("write permissions");

    let state_dir = anima_dir.join("state");
    fs::create_dir_all(&state_dir).expect("create state dir");
    let active_state = json!({
        "version": 1,
        "threads": {
            "default": {
                "refs": spec["active_refs"].as_array().expect("active refs"),
                "updated_at": "2026-01-01T00:00:00+09:00",
            }
        },
    });
    fs::write(
        state_dir.join("active_skills.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&active_state).expect("serialize active state")
        ),
    )
    .expect("write active state");
    roots
}

#[test]
fn shared_index_and_prompt_catalog_match_v1_golden() {
    let fixture = fixture_dir();
    let spec_text = fs::read_to_string(fixture.join("spec.json")).expect("read spec");
    let spec: Value = serde_json::from_str(&spec_text).expect("parse spec");

    let temp = tempfile::tempdir().expect("tempdir");
    let base = fs::canonicalize(temp.path()).expect("canonical tempdir");
    let root = base.join("work");
    let roots = build_tree(&spec, &root);
    assert_eq!(roots.len(), 4);
    assert_eq!(roots[2].engine, "grok");
    assert_eq!(roots[2].trust_level, "community");
    assert!(!roots[3].enabled);

    let typed = Config::load(&root);
    assert_eq!(typed.skills_external_roots.len(), 4);
    assert_eq!(typed.skills_external_roots[0].engine, "claude");

    let anima_dir = root.join("animas").join("hana");
    let common_dir = root.join("common_skills");
    let mut index = SkillIndex::for_anima(&anima_dir, Some(&root), None);

    let all_skills: Vec<Value> = index
        .all_skills()
        .iter()
        .map(|meta| entry_info(meta, &anima_dir, &common_dir, &root))
        .collect();
    let shadowed: Vec<Value> = index
        .shadowed()
        .iter()
        .map(|item| {
            json!({
                "dropped_name": item.dropped.name,
                "dropped_path": normalize(&item.dropped.path.to_string_lossy(), &root),
                "dropped_engine": engine_of(&item.dropped),
                "kept_name": item.kept.name,
                "kept_path": normalize(&item.kept.path.to_string_lossy(), &root),
                "kept_engine": engine_of(&item.kept),
                "reason": item.reason,
            })
        })
        .collect();
    let mut excluded: Vec<(String, String)> = index
        .excluded()
        .iter()
        .map(|(origin, reason)| (normalize(origin, &root), reason.clone()))
        .collect();
    excluded.sort_by(|a, b| a.0.cmp(&b.0));
    let excluded_json: Vec<Value> = excluded
        .into_iter()
        .map(|(origin, reason)| json!([origin, reason]))
        .collect();
    let mut resolve_json: Vec<Value> = Vec::new();
    for ref_value in spec["resolve_refs"].as_array().expect("resolve refs") {
        let ref_text = ref_value.as_str().expect("ref string");
        let result = index
            .resolve_skill_reference(ref_text)
            .map(|meta| entry_info(&meta, &anima_dir, &common_dir, &root));
        resolve_json.push(json!({"ref": ref_text, "result": result}));
    }

    let actual = json!({
        "all_skills": all_skills,
        "shadowed": shadowed,
        "excluded": excluded_json,
        "resolve": resolve_json,
    });
    let expected: Value = serde_json::from_str(
        &fs::read_to_string(fixture.join("index.json")).expect("read index golden"),
    )
    .expect("parse index golden");
    assert_eq!(
        serde_json::to_string_pretty(&actual).expect("serialize actual"),
        serde_json::to_string_pretty(&expected).expect("serialize expected")
    );

    let catalog = active_skill_context(&anima_dir, "default");
    let actual_catalog = format!("{}\n", normalize(&catalog, &root));
    let expected_catalog =
        fs::read_to_string(fixture.join("catalog.txt")).expect("read catalog golden");
    assert_eq!(actual_catalog, expected_catalog);
}
