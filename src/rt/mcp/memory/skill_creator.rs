//! Port of v1 `core/tooling/skill_creator.py` (ordered frontmatter, optional
//! references/templates files).
use crate::rt::assets;
use crate::rt::mcp::ctx::ToolCtx;
use crate::rt::mcp::memory::skill_guard::{SCANNER_VERSION, scan_skill};
use crate::rt::memory::ctx_now;
use crate::rt::memory::frontmatter::{parse_frontmatter, yaml_dump_preserve_order};
use crate::rt::prompt_inputs::fsutil::py_truthy;
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

fn arg<'a>(args: &'a Value, key: &str) -> Option<&'a Value> {
    args.get(key).filter(|v| py_truthy(v))
}

pub(crate) fn utc_now_iso(ctx: &ToolCtx) -> String {
    let dt = ctx_now(ctx).with_timezone(&chrono::Utc);
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = dt.timestamp_subsec_micros();
    if micros == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{micros:06}+00:00")
    }
}

fn insert_str(map: &mut Map<String, Value>, key: &str, value: &str) {
    map.insert(key.to_string(), Value::String(value.to_string()));
}

fn write_file_with_parent(path: &Path, content: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

fn validate_filename(fname: &str, parent_dir: &Path) -> bool {
    if fname.is_empty() || fname.contains('/') || fname.contains('\\') || fname.contains("..") {
        return false;
    }
    let resolved_parent = crate::rt::memory::paths::resolve_path(parent_dir);
    let resolved = crate::rt::memory::paths::resolve_path(&parent_dir.join(fname));
    resolved.starts_with(&resolved_parent)
}

pub(crate) struct CreateResult {
    pub output: String,
    pub skill_dir: PathBuf,
    pub security_summary: String,
}

pub(crate) fn create_skill_directory(
    _ctx: &ToolCtx,
    skill_name: &str,
    description: &str,
    body: &str,
    base_dir: &Path,
    args: &Value,
    source_owner_anima: Option<&str>,
) -> anyhow::Result<CreateResult> {
    if skill_name.contains('/') || skill_name.contains('\\') || skill_name.contains("..") {
        return Ok(CreateResult {
            output: assets::t("skill_creator.invalid_name", &[("skill_name", skill_name)]),
            skill_dir: base_dir.join(skill_name),
            security_summary: String::new(),
        });
    }
    let skill_dir = base_dir.join(skill_name);
    fs::create_dir_all(&skill_dir)?;

    let mut fm = Map::new();
    insert_str(&mut fm, "name", skill_name);
    insert_str(&mut fm, "description", description);
    if let Some(v) = arg(args, "category") {
        fm.insert("category".to_string(), v.clone());
    }
    let trust_level = args
        .get("trust_level")
        .filter(|v| py_truthy(v))
        .and_then(Value::as_str)
        .unwrap_or("trusted");
    insert_str(&mut fm, "trust_level", trust_level);
    let mut source = Map::new();
    let source_type = args
        .get("source_type")
        .filter(|v| py_truthy(v))
        .and_then(Value::as_str)
        .unwrap_or("anima");
    insert_str(&mut source, "type", source_type);
    if let Some(owner) = source_owner_anima.filter(|s| !s.is_empty()) {
        insert_str(&mut source, "owner_anima", owner);
    }
    let source_origin = args
        .get("source_origin")
        .filter(|v| py_truthy(v))
        .and_then(Value::as_str)
        .unwrap_or("manual");
    insert_str(&mut source, "origin", source_origin);
    fm.insert("source".to_string(), Value::Object(source));
    fm.insert("version".to_string(), Value::from(1));
    for key in [
        "promotion_status",
        "skill_policy",
        "allowed_tools",
        "use_when",
        "trigger_phrases",
        "negative_phrases",
        "domains",
        "routing_examples",
    ] {
        if let Some(v) = arg(args, key) {
            fm.insert(key.to_string(), v.clone());
        }
    }

    let frontmatter = yaml_dump_preserve_order(&fm).trim().to_string();
    let skill_md = format!("---\n{frontmatter}\n---\n\n{body}\n");
    let path = skill_dir.join("SKILL.md");
    write_file_with_parent(&path, &skill_md)?;

    let mut created_files = vec!["SKILL.md".to_string()];
    for (key, subdir) in [("references", "references"), ("templates", "templates")] {
        let Some(Value::Array(items)) = arg(args, key) else {
            continue;
        };
        if items.is_empty() {
            continue;
        }
        let sub = skill_dir.join(subdir);
        fs::create_dir_all(&sub)?;
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let fname = obj.get("filename").and_then(Value::as_str).unwrap_or("");
            let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
            if !fname.is_empty() && validate_filename(fname, &sub) {
                write_file_with_parent(&sub.join(fname), content)?;
                created_files.push(format!("{subdir}/{fname}"));
            }
        }
    }
    let files_str = created_files.join(", ");
    let skill_dir_display = skill_dir.to_string_lossy().to_string();
    let output = assets::t(
        "skill_creator.created",
        &[
            ("skill_name", skill_name),
            ("skill_dir", &skill_dir_display),
            ("files_str", &files_str),
        ],
    );
    Ok(CreateResult {
        output,
        skill_dir,
        security_summary: String::new(),
    })
}

/// Port of `_scan_created_skill`: scan, append security metadata in insertion
/// order, rewrite SKILL.md and return the localized summary.
pub(crate) fn scan_created_skill(ctx: &ToolCtx, skill_dir: &Path) -> anyhow::Result<String> {
    let scan = scan_skill(skill_dir);
    let skill_md = skill_dir.join("SKILL.md");
    if skill_md.exists() {
        let text = fs::read_to_string(&skill_md)?;
        let (mut meta, body) = parse_frontmatter(&text);
        let mut security = Map::new();
        security.insert("verdict".into(), Value::String(scan.verdict.clone()));
        security.insert("scan_status".into(), Value::String("scanned".into()));
        security.insert("findings".into(), Value::Array(scan.findings_values()));
        security.insert("scanned_at".into(), Value::String(utc_now_iso(ctx)));
        security.insert(
            "scanner_version".into(),
            Value::String(SCANNER_VERSION.to_string()),
        );
        meta.insert("security".to_string(), Value::Object(security));
        let frontmatter = yaml_dump_preserve_order(&meta).trim().to_string();
        fs::write(&skill_md, format!("---\n{frontmatter}\n---\n\n{body}\n"))?;
    }
    let verdict = scan.verdict.as_str();
    Ok(match verdict {
        "safe" => assets::t("handler.skill_scan_safe", &[]),
        "dangerous" => {
            let mut categories: Vec<String> =
                scan.findings.iter().map(|f| f.category.clone()).collect();
            categories.sort();
            categories.dedup();
            let count = scan.findings.len().to_string();
            let cats = categories.join(", ");
            assets::t(
                "handler.skill_scan_dangerous",
                &[("count", &count), ("categories", &cats)],
            )
        }
        other => {
            let count = scan.findings.len().to_string();
            assets::t(
                "handler.skill_scan_warning",
                &[("verdict", other), ("count", &count)],
            )
        }
    })
}
