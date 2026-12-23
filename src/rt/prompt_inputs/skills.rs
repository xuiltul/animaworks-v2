//! Minimal skill index / cron skill context port (`core/skills/*`).

use super::config::{Config, CronSkillConfig};
use super::fsutil::now_iso;
use crate::rt::skills::index::{SkillIndex, pointer_for_path};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path};

pub use crate::rt::skills::index::{SkillMetadata, load_skill_body};

#[derive(Clone, Debug, Default)]
pub struct CronSkillContext {
    pub rendered: String,
}

#[derive(Clone)]
struct Attachment {
    name: String,
    path: String,
    body: String,
    truncated: bool,
    truncation_reason: Option<String>,
}

impl Attachment {
    fn render_lines(&self, out: &mut Vec<String>) {
        out.push(format!("### {}", self.name));
        out.push(format!("path: {}", self.path));
        if self.truncated {
            out.push("body: omitted".to_string());
            out.push(format!(
                "reason: {}",
                self.truncation_reason.as_deref().unwrap_or("truncated")
            ));
            out.push(String::new());
        } else {
            out.push(String::new());
            out.push(self.body.trim().to_string());
            out.push(String::new());
        }
    }
}

fn render_attachments(items: &[Attachment]) -> String {
    let mut sections: Vec<String> = Vec::new();
    if !items.is_empty() {
        sections.push("## Cron Skills".to_string());
        for item in items {
            item.render_lines(&mut sections);
        }
    }
    sections.join("\n").trim().to_string()
}

/// Resolve cron `skills:` references, applying access/truncation gates and
/// recording usage events in `state/skill_usage.jsonl`.
pub fn build_cron_skill_context(
    anima_dir: &Path,
    data_dir: &Path,
    now: &chrono::DateTime<chrono::FixedOffset>,
    config: &Config,
    skill_refs: &[String],
) -> String {
    let mut refs: Vec<String> = Vec::new();
    for raw in skill_refs {
        let value = raw.trim();
        if !value.is_empty() && !refs.iter().any(|r| r == value) {
            refs.push(value.to_string());
        }
    }
    if refs.is_empty() {
        return String::new();
    }
    let common_skills_dir = data_dir.join("common_skills");
    let mut index = SkillIndex::for_anima(
        anima_dir,
        Some(data_dir),
        Some(config.external_skill_roots()),
    );
    let cron_config = config.cron_skill_config();
    let mut attachments: Vec<Attachment> = Vec::new();
    let mut rejections: Vec<(String, String)> = Vec::new();
    for reference in &refs {
        let Some(meta) = index.resolve_skill_reference(reference) else {
            rejections.push((reference.clone(), "not_found".into()));
            continue;
        };
        if let Err(reason) = cron_access_decision(&meta, anima_dir, &cron_config) {
            rejections.push((reference.clone(), reason));
            continue;
        }
        let body = match load_skill_body(&meta.path) {
            Ok(b) => b,
            Err(_) => {
                rejections.push((reference.clone(), "read_failed".into()));
                continue;
            }
        };
        let pointer = pointer_for_path(anima_dir, &common_skills_dir, &meta.path);
        let body_chars = body.trim().chars().count();
        let full = Attachment {
            name: meta.name.clone(),
            path: pointer.clone(),
            body: body.clone(),
            truncated: false,
            truncation_reason: None,
        };
        let reason = truncation_reason(body_chars, &attachments, &full, &cron_config);
        match reason {
            Some(r) => attachments.push(Attachment {
                name: meta.name.clone(),
                path: pointer,
                body: String::new(),
                truncated: true,
                truncation_reason: Some(r),
            }),
            None => attachments.push(full),
        }
        record_cron_usage(anima_dir, &meta, now);
    }
    let mut rendered_parts: Vec<String> = Vec::new();
    let rendered_attach = render_attachments(&attachments);
    if !rendered_attach.is_empty() {
        rendered_parts.push(rendered_attach);
    }
    if !rejections.is_empty() {
        let mut lines = vec!["## Rejected Cron Skills".to_string()];
        for (r, reason) in rejections {
            lines.push(format!("- {r}: {reason}"));
        }
        rendered_parts.push(lines.join("\n"));
    }
    rendered_parts.join("\n").trim().to_string()
}

fn truncation_reason(
    body_chars: usize,
    attachments: &[Attachment],
    full: &Attachment,
    cfg: &CronSkillConfig,
) -> Option<String> {
    if body_chars > cfg.max_skill_chars {
        return Some("max_skill_chars_exceeded".into());
    }
    let mut combined = attachments.to_vec_for_render();
    combined.push(full.clone());
    if render_attachments(&combined).chars().count() > cfg.max_total_chars {
        return Some("max_total_chars_exceeded".into());
    }
    None
}

trait VecExt {
    fn to_vec_for_render(&self) -> Vec<Attachment>;
}

impl VecExt for [Attachment] {
    fn to_vec_for_render(&self) -> Vec<Attachment> {
        // Attachments are only rendered, not cloned; this helper exists because
        // Attachment is intentionally not Clone.
        self.iter()
            .map(|a| Attachment {
                name: a.name.clone(),
                path: a.path.clone(),
                body: a.body.clone(),
                truncated: a.truncated,
                truncation_reason: a.truncation_reason.clone(),
            })
            .collect()
    }
}

#[derive(Clone, Default)]
struct CuratorReplay {
    states: HashMap<String, String>,
    absorbed: HashMap<String, Option<String>>,
}

impl CuratorReplay {
    fn load(anima_dir: &Path) -> Self {
        let mut replay = Self::default();
        let path = anima_dir.join("state").join("skill_curator.jsonl");
        let Ok(raw) = fs::read_to_string(path) else {
            return replay;
        };
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(obj) = value.as_object() else {
                continue;
            };
            let valid = obj.get("ts").and_then(|v| v.as_str()).is_some()
                && obj.get("event_type").and_then(|v| v.as_str()).is_some()
                && obj.get("skill_name").and_then(|v| v.as_str()).is_some();
            if !valid {
                continue;
            }
            if obj.get("event_type").and_then(|v| v.as_str()) == Some("state_changed")
                && let Some(to_state) = obj.get("to_state").and_then(|v| v.as_str())
            {
                let name = obj
                    .get("skill_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                replay.states.insert(name.clone(), to_state.to_string());
                let absorbed = obj
                    .get("absorbed_into")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                replay.absorbed.insert(name, absorbed);
            }
        }
        replay
    }

    fn state_for(&self, name: &str) -> String {
        self.states
            .get(name)
            .cloned()
            .unwrap_or_else(|| "active".to_string())
    }
}

fn is_unloadable(state: &str) -> bool {
    matches!(state, "archived" | "blocked" | "deleted")
}

fn cron_access_decision(
    meta: &SkillMetadata,
    anima_dir: &Path,
    cfg: &CronSkillConfig,
) -> Result<(), String> {
    if meta.trust_level == "blocked" {
        return Err("trust_level_blocked".into());
    }
    if meta.trust_level == "quarantine" {
        return Err("trust_level_quarantine".into());
    }
    if meta.security_verdict == "dangerous" {
        return Err("security_dangerous".into());
    }
    let replay = CuratorReplay::load(anima_dir);
    let state = replay.state_for(&meta.name);
    // use shallow copy of lifecycle state if no curator override
    let effective = if replay.states.contains_key(&meta.name) {
        state.as_str()
    } else {
        meta.lifecycle_state.as_str()
    };
    if is_unloadable(effective) {
        return Err(format!("curator_{effective}"));
    }
    if matches!(meta.security_verdict.as_str(), "warn" | "caution") && !cfg.allow_warn_caution {
        return Err(format!("security_{}", meta.security_verdict));
    }
    if meta.risk_destructive && !cfg.allow_destructive {
        return Err("risk_destructive".into());
    }
    if meta.risk_external_send && !cfg.allow_external_send {
        return Err("risk_external_send".into());
    }
    Ok(())
}

fn usage_ref_from_path(path: &Path, name: &str, is_common: bool, is_procedure: bool) -> String {
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    for marker in ["common_skills", "skills", "procedures"] {
        if let Some(idx) = parts.iter().position(|p| p == marker) {
            return parts[idx..].join("/");
        }
    }
    if is_procedure {
        return format!(
            "procedures/{}",
            path.file_name().and_then(|s| s.to_str()).unwrap_or(name)
        );
    }
    if path.file_name().and_then(|s| s.to_str()) == Some("SKILL.md") {
        let parent = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(name);
        if is_common {
            return format!("common_skills/{parent}/SKILL.md");
        }
        return format!("skills/{parent}/SKILL.md");
    }
    if is_procedure {
        format!("procedures/{name}.md")
    } else if is_common {
        format!("common_skills/{name}/SKILL.md")
    } else {
        format!("skills/{name}/SKILL.md")
    }
}

fn record_cron_usage(
    anima_dir: &Path,
    meta: &SkillMetadata,
    now: &chrono::DateTime<chrono::FixedOffset>,
) {
    let usage_ref = usage_ref_from_path(&meta.path, &meta.name, meta.is_common, meta.is_procedure);
    let event = super::fsutil::PyJson::Object(vec![
        ("ts".into(), super::fsutil::PyJson::Str(now_iso(*now))),
        (
            "skill_name".into(),
            super::fsutil::PyJson::Str(meta.name.clone()),
        ),
        (
            "event_type".into(),
            super::fsutil::PyJson::Str("use".into()),
        ),
        (
            "is_common".into(),
            super::fsutil::PyJson::Bool(meta.is_common),
        ),
        ("is_procedure".into(), super::fsutil::PyJson::Bool(false)),
        ("ref".into(), super::fsutil::PyJson::Str(usage_ref)),
        ("notes".into(), super::fsutil::PyJson::Str("cron".into())),
        ("source_origin".into(), super::fsutil::PyJson::Null),
    ]);
    let path = anima_dir.join("state").join("skill_usage.jsonl");
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut line = event.dump();
    line.push('\n');
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
}
