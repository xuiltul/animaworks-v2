//! Prompt builder groups 4-6 (v1 `core/prompt/builder.py:481-620`).

use std::path::Path;

use super::config::Config;
use super::entry::{BudgetGroup, Kind, SectionEntry, TrimFrom};
use super::groups123::{SectionStrings, load_section_strings};
use super::org;
use crate::rt::assets;
use crate::rt::prompt::skills;

const DEFAULT_GROUP4_HEADER: &str = "# 3. Memory and Capabilities";
const DEFAULT_GROUP5_HEADER: &str = "# 4. Organization and Communication";
const DEFAULT_GROUP6_HEADER: &str = "# 5. Meta Settings";

fn ss_get(ss: &SectionStrings, key: &str, default: &str) -> String {
    ss.get(key).cloned().unwrap_or_else(|| default.to_string())
}

fn push_section(
    out: &mut Vec<SectionEntry>,
    id: &str,
    priority: u8,
    kind: Kind,
    content: String,
    trim_from: TrimFrom,
    budget_group: BudgetGroup,
) {
    if content.is_empty() || content.trim().is_empty() {
        return;
    }
    let mut section = SectionEntry::new(id, priority, kind, content);
    section.trim_from = trim_from;
    section.budget_group = budget_group;
    out.push(section);
}

fn push_rigid(out: &mut Vec<SectionEntry>, id: &str, priority: u8, content: String) {
    push_section(
        out,
        id,
        priority,
        Kind::Rigid,
        content,
        TrimFrom::Tail,
        BudgetGroup::Framework,
    );
}

/// v1 `_host_tool_line`.
pub fn host_tool_line(execution_mode: &str) -> String {
    let mut mode = execution_mode.to_lowercase();
    if mode == "d" || mode == "g" {
        mode = "s".to_string();
    }
    if !matches!(mode.as_str(), "s" | "c" | "x" | "y" | "a") {
        return String::new();
    }
    assets::t(&format!("tool_guide.host_tools.{mode}"), &[])
}

/// v1 `_build_group4`.
pub fn group4(
    anima_dir: &Path,
    execution_mode: &str,
    is_heartbeat: bool,
    is_chat: bool,
    thread_id: &str,
) -> Vec<SectionEntry> {
    let ss = load_section_strings();
    let mut out = Vec::new();

    push_rigid(
        &mut out,
        "group4_header",
        1,
        ss_get(&ss, "group4_header", DEFAULT_GROUP4_HEADER),
    );

    let resolved_anima = anima_dir
        .canonicalize()
        .unwrap_or_else(|_| anima_dir.to_path_buf());
    let shared_root = resolved_anima
        .parent()
        .and_then(Path::parent)
        .unwrap_or(&resolved_anima);
    let mg = assets::prompt(
        "memory_guide",
        &[
            ("anima_dir", resolved_anima.to_string_lossy().as_ref()),
            ("data_dir", shared_root.to_string_lossy().as_ref()),
        ],
    )
    .unwrap_or_default()
    .trim()
    .to_string();
    push_rigid(
        &mut out,
        "memory_guide",
        2,
        format!("{}\n{}", mg, assets::t("builder.skill_discovery", &[])),
    );

    if is_heartbeat {
        let hb_tool = assets::prompt("builder/heartbeat_tool_instruction", &[])
            .unwrap_or_else(|| assets::t("builder.heartbeat_tool_fallback", &[]));
        push_rigid(&mut out, "tool_guides", 2, hb_tool);
    } else if org::is_mcp_mode(execution_mode) {
        let sb = assets::prompt_text("tool_guides/s_builtin")
            .unwrap_or("")
            .trim();
        let sm = assets::prompt_text("tool_guides/s_mcp")
            .unwrap_or("")
            .trim();
        let mut g = [sb, sm]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !g.is_empty() {
            let host_line = host_tool_line(execution_mode);
            if !host_line.is_empty() {
                g = format!("{host_line}\n\n{g}");
            }
            push_rigid(&mut out, "tool_guides", 2, g);
        }
    } else {
        let mut ns = assets::prompt_text("tool_guides/non_s")
            .unwrap_or("")
            .trim()
            .to_string();
        if !ns.is_empty() {
            let host_line = host_tool_line(execution_mode);
            if !host_line.is_empty() {
                ns = format!("{host_line}\n\n{ns}");
            }
            push_rigid(&mut out, "tool_guides", 2, ns);
        }
    }

    let (tool_registry, personal_tools) = skills::tool_inputs(anima_dir);
    if !is_heartbeat && (!tool_registry.is_empty() || !personal_tools.is_empty()) {
        let own_tools_dir = anima_dir.join("tools");
        let own_dir = own_tools_dir.canonicalize().unwrap_or(own_tools_dir);
        let own_tools: std::collections::BTreeSet<String> = personal_tools
            .iter()
            .filter(|(_, path)| {
                let p = Path::new(path);
                let resolved = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
                resolved.starts_with(&own_dir)
            })
            .map(|(name, _)| name.clone())
            .collect();
        let mut cats: std::collections::BTreeSet<String> = tool_registry.into_iter().collect();
        for name in personal_tools.keys() {
            if !own_tools.contains(name) {
                cats.insert(name.clone());
            }
        }
        if !cats.is_empty() || !own_tools.is_empty() {
            let cats_joined = cats.into_iter().collect::<Vec<_>>().join(", ");
            let mut et = if cats_joined.is_empty() {
                String::new()
            } else {
                assets::t("builder.external_tools", &[("categories", &cats_joined)])
            };
            if !own_tools.is_empty() {
                let count = own_tools.len().to_string();
                let own_line = assets::t(
                    "builder.external_tools.personal_count",
                    &[("count", &count)],
                );
                et = if et.is_empty() {
                    own_line
                } else {
                    format!("{et}\n{own_line}")
                };
            }
            if org::is_mcp_mode(execution_mode) || execution_mode == "a" {
                et.push('\n');
                et.push_str(&assets::t("builder.external_tools.direct", &[]));
            }
            push_rigid(&mut out, "external_tools", 2, et);
        }
    }

    if is_chat {
        let rendered_active = skills::active_skill_context(anima_dir, thread_id);
        if !rendered_active.is_empty() {
            push_section(
                &mut out,
                "active_skills",
                1,
                Kind::Elastic,
                rendered_active,
                TrimFrom::Tail,
                BudgetGroup::Framework,
            );
        }
    }
    out
}

/// v1 `_build_group5`.
pub fn group5(
    anima_dir: &Path,
    other_animas: &[String],
    execution_mode: &str,
    is_background_auto: bool,
    config: &Config,
) -> Vec<SectionEntry> {
    let ss = load_section_strings();
    let mut out = Vec::new();

    push_rigid(
        &mut out,
        "group5_header",
        1,
        ss_get(&ss, "group5_header", DEFAULT_GROUP5_HEADER),
    );
    let oc = org::org_context(anima_dir, other_animas, execution_mode, is_background_auto);
    if !oc.is_empty() {
        push_rigid(&mut out, "org_context", 2, oc);
    }
    let msg = if is_background_auto {
        assets::t("builder.direct_message", &[])
    } else {
        org::messaging_section(anima_dir, other_animas, execution_mode)
    };
    push_rigid(&mut out, "messaging", 2, msg);

    let name = anima_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let pcfg = config.animas.get(&name);
    let has_supervisor = pcfg.and_then(|cfg| cfg.supervisor.as_deref()).is_some();
    if !has_supervisor && config.human_notification_enabled {
        let guidance = assets::prompt("builder/human_notification", &[])
            .unwrap_or_default()
            .trim()
            .to_string();
        push_rigid(&mut out, "human_notification", 4, guidance);
    }
    out
}

/// v1 `_build_group6`.
pub fn group6(execution_mode: &str, is_chat: bool, is_background_auto: bool) -> Vec<SectionEntry> {
    let ss = load_section_strings();
    let mut out = Vec::new();

    push_rigid(
        &mut out,
        "group6_header",
        1,
        ss_get(&ss, "group6_header", DEFAULT_GROUP6_HEADER),
    );
    if is_chat {
        let ei = super::groups123::emotion_instruction();
        if !ei.is_empty() {
            push_rigid(&mut out, "emotion_instruction", 4, ei);
        }
    }
    if execution_mode == "c" && !is_background_auto {
        push_rigid(
            &mut out,
            "c_response_requirement",
            2,
            assets::t("builder.c_response_requirement", &[]),
        );
    }
    out
}
