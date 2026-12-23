//! Organization context and messaging sections
//! (v1 `core/prompt/org_context.py`, `core/prompt/messaging.py`).

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::groups123::load_section_strings;
use super::readers;
use crate::rt::assets;
use crate::rt::paths;

/// Modes that use MCP-style tool access (built-in + mcp__aw__*).
const MCP_MODES: &[&str] = &["s", "c", "d", "g", "x", "y"];

pub fn is_mcp_mode(execution_mode: &str) -> bool {
    MCP_MODES.contains(&execution_mode)
}

fn parse_kv_template(raw: &str) -> HashMap<String, String> {
    let mut result = HashMap::new();
    for line in raw.trim().lines() {
        if !line.starts_with('[') {
            continue;
        }
        let Some(bracket_end) = line.find(']') else {
            continue;
        };
        let Some(sep) = line[bracket_end..].find("]: ") else {
            continue;
        };
        let sep = bracket_end + sep;
        let key = &line[1..bracket_end];
        let value = &line[sep + 3..];
        result.insert(key.to_string(), value.to_string());
    }
    result
}

fn fallback_string(key: &str, default: &str) -> String {
    let raw = assets::prompt_text("builder/fallbacks").unwrap_or("");
    parse_kv_template(raw)
        .get(key)
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

// ── Messaging (v1 core/prompt/messaging.py) ──────────────────────

fn resolve_shared_dir_for_prompt(anima_dir: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if anima_dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n == "animas")
        .unwrap_or(false)
        && let Some(grandparent) = anima_dir.parent().and_then(|p| p.parent())
    {
        candidates.push(grandparent.join("shared"));
    }
    if let Some(parent) = anima_dir.parent() {
        candidates.push(parent.join("shared"));
    }
    if let Ok(value) = std::env::var("ANIMAWORKS_DATA_DIR")
        && !value.is_empty()
    {
        candidates.push(paths::shared_dir());
    }
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for candidate in candidates {
        if !seen.insert(candidate.clone()) {
            continue;
        }
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

#[derive(Debug, Clone)]
struct ChannelMeta {
    members: Vec<String>,
    closed: bool,
    company: String,
}

fn load_channel_meta_state(
    shared_dir: &Path,
    channel: &str,
) -> (&'static str, Option<ChannelMeta>) {
    let meta_path = shared_dir
        .join("channels")
        .join(format!("{channel}.meta.json"));
    let text = match fs::read_to_string(&meta_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ("missing", None);
        }
        Err(_) => return ("unreadable", None),
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return ("unreadable", None);
    };
    let Some(obj) = data.as_object() else {
        return ("unreadable", None);
    };
    let members = obj
        .get("members")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let closed = obj
        .get("closed")
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::Null => false,
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
        })
        .unwrap_or(false);
    let company = match obj.get("company") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => String::new(),
    };
    (
        "ok",
        Some(ChannelMeta {
            members,
            closed,
            company,
        }),
    )
}

fn read_anima_company_checked(anima_dir: &Path) -> (bool, Option<String>) {
    if !anima_dir.is_dir() {
        return (false, None);
    }
    let status_path = anima_dir.join("status.json");
    if !status_path.is_file() {
        return (false, None);
    }
    let Ok(text) = fs::read_to_string(&status_path) else {
        return (false, None);
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return (false, None);
    };
    let Some(obj) = data.as_object() else {
        return (false, None);
    };
    let company = match obj.get("company") {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    };
    (true, company)
}

fn checked_company_membership(anima_name: &str, animas_dir: &Path) -> (bool, Option<String>) {
    let Ok(root) = fs::canonicalize(animas_dir) else {
        return (false, None);
    };
    let Ok(candidate) = fs::canonicalize(root.join(anima_name)) else {
        return (false, None);
    };
    if candidate.parent() != Some(root.as_path()) {
        return (false, None);
    }
    read_anima_company_checked(&candidate)
}

/// Local-only company boundary check (v1 falls back to host API, then fail-closed).
fn cross_company(from_anima: &str, to_anima: &str, animas_dir: &Path) -> bool {
    let (from_readable, from_company) = checked_company_membership(from_anima, animas_dir);
    let (to_readable, to_company) = checked_company_membership(to_anima, animas_dir);
    if from_readable && to_readable {
        from_company.is_some() && to_company.is_some() && from_company != to_company
    } else {
        true
    }
}

struct Principal {
    name: String,
    company: Option<String>,
    company_known: bool,
}

fn anima_principal(name: &str, animas_dir: &Path) -> Principal {
    let (company_known, company) = read_anima_company_checked(&animas_dir.join(name));
    Principal {
        name: name.to_string(),
        company,
        company_known,
    }
}

fn board_access_read(shared_dir: &Path, channel: &str, principal: &Principal) -> bool {
    let (state, meta) = load_channel_meta_state(shared_dir, channel);
    if state == "unreadable" {
        return false;
    }
    if let Some(meta) = &meta
        && meta.closed
    {
        return false;
    }
    let members = meta
        .as_ref()
        .map(|meta| meta.members.clone())
        .unwrap_or_default();
    if !members.is_empty() {
        if !members.iter().any(|m| m == &principal.name) {
            return false;
        }
        let animas_dir = shared_dir.parent().unwrap_or(shared_dir).join("animas");
        let unique: BTreeSet<&String> = members.iter().collect();
        for member in unique {
            if cross_company(&principal.name, member, &animas_dir) {
                return false;
            }
        }
        return true;
    }
    let company = meta
        .as_ref()
        .map(|meta| meta.company.clone())
        .unwrap_or_default();
    if !company.is_empty() {
        if !principal.company_known {
            return false;
        }
        if principal.company.is_none() {
            return true;
        }
        return principal.company.as_deref() == Some(company.as_str());
    }
    if !principal.company_known {
        return false;
    }
    principal.company.is_none()
}

fn collect_accessible_board_channels(anima_dir: &Path) -> (Vec<String>, Vec<String>) {
    let Some(shared_dir) = resolve_shared_dir_for_prompt(anima_dir) else {
        return (Vec::new(), Vec::new());
    };
    let channels_dir = shared_dir.join("channels");
    if !channels_dir.is_dir() {
        return (Vec::new(), Vec::new());
    }
    let anima_name = anima_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let animas_dir = anima_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| anima_dir.to_path_buf());
    let principal = anima_principal(&anima_name, &animas_dir);

    let mut channel_files: Vec<PathBuf> = match fs::read_dir(&channels_dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().map(|ext| ext == "jsonl").unwrap_or(false))
            .collect(),
        Err(_) => Vec::new(),
    };
    channel_files.sort();
    let mut restricted = Vec::new();
    let mut open_channels = Vec::new();
    for channel_file in channel_files {
        let Some(channel_name) = channel_file
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
        else {
            continue;
        };
        if !board_access_read(&shared_dir, &channel_name, &principal) {
            continue;
        }
        let (_, meta) = load_channel_meta_state(&shared_dir, &channel_name);
        match meta {
            Some(meta) if !meta.members.is_empty() => restricted.push(channel_name),
            _ => open_channels.push(channel_name),
        }
    }
    (restricted, open_channels)
}

fn build_board_channel_guidance(anima_dir: &Path) -> String {
    let (restricted, open_channels) = collect_accessible_board_channels(anima_dir);
    let team_channels: Vec<String> = restricted
        .iter()
        .filter(|ch| ch.as_str() != "general" && ch.as_str() != "ops")
        .cloned()
        .collect();
    let mut ordered: Vec<String> = team_channels.clone();
    for ch in &restricted {
        if !team_channels.contains(ch) {
            ordered.push(ch.clone());
        }
    }
    for fallback in ["general", "ops"] {
        if open_channels.iter().any(|ch| ch == fallback) {
            ordered.push(fallback.to_string());
        }
    }
    for ch in &open_channels {
        if ch.as_str() != "general" && ch.as_str() != "ops" {
            ordered.push(ch.clone());
        }
    }
    let take = ordered.len().min(5);
    let mut visible_names = ordered[..take]
        .iter()
        .map(|name| format!("#{name}"))
        .collect::<Vec<_>>()
        .join(", ");
    if ordered.len() > 5 {
        let count = (ordered.len() - 5).to_string();
        visible_names.push_str(&assets::t(
            "builder.board_channels_more",
            &[("count", count.as_str())],
        ));
    }
    if visible_names.is_empty() {
        visible_names = assets::t("builder.board_channels_none", &[]);
    }
    let preferred_channels = team_channels
        .iter()
        .map(|name| format!("#{name}"))
        .collect::<Vec<_>>()
        .join(", ");
    let key = if !team_channels.is_empty() {
        "builder.board_guidance_with_team"
    } else {
        "builder.board_guidance_without_team"
    };
    assets::t(
        key,
        &[
            ("team_channels", preferred_channels.as_str()),
            ("visible_channels", visible_names.as_str()),
        ],
    )
}

/// v1 `_build_messaging_section`.
pub fn messaging_section(
    anima_dir: &Path,
    other_animas: &[String],
    execution_mode: &str,
) -> String {
    let self_name = anima_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let animas_line = if other_animas.is_empty() {
        fallback_string("no_other_animas", "(no other employees yet)")
    } else {
        other_animas.join(", ")
    };
    let prompt_key = if is_mcp_mode(execution_mode) {
        "messaging_s"
    } else {
        "messaging"
    };
    let guidance = build_board_channel_guidance(anima_dir);
    assets::prompt(
        prompt_key,
        &[
            ("animas_line", animas_line.as_str()),
            ("board_channel_guidance", guidance.as_str()),
            ("main_py", ""),
            ("self_name", self_name.as_str()),
        ],
    )
    .unwrap_or_default()
}

// ── Organization context (v1 core/prompt/org_context.py) ─────────

fn resolve_data_dir_for_anima(anima_dir: &Path) -> PathBuf {
    if anima_dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n == "animas")
        .unwrap_or(false)
        && let Some(data) = anima_dir.parent().and_then(|p| p.parent())
    {
        return data.to_path_buf();
    }
    paths::data_dir()
}

fn resolved_visible_path(path: &Path, denied_roots: &[PathBuf]) -> Option<PathBuf> {
    if denied_roots.is_empty() {
        return Some(path.to_path_buf());
    }
    let resolved = readers::resolve_path(path);
    if denied_roots.iter().any(|root| resolved.starts_with(root)) {
        None
    } else {
        Some(resolved)
    }
}

fn shorten_speciality(speciality: &str) -> String {
    for (opening, closing) in [("（", "）"), ("(", ")")] {
        let Some(start) = speciality.find(opening) else {
            continue;
        };
        let Some(rel_end) = speciality[start + opening.len()..].find(closing) else {
            continue;
        };
        let end = start + opening.len() + rel_end;
        return format!(
            "{}{}",
            &speciality[..start],
            &speciality[end + closing.len()..]
        )
        .trim()
        .to_string();
    }
    speciality.trim().to_string()
}

fn value_is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn live_status(name: &str, animas_dir: &Path, denied_roots: &[PathBuf]) -> String {
    // v1 uses `get_data_dir()`, the parent of `animas/`. (Passing `animas_dir` to
    // `resolve_data_dir_for_anima` fell back to the process-wide data dir, so tests saw the
    // real `run/sockets`.)
    let data_dir = match animas_dir.file_name() {
        Some(name) if name == "animas" => animas_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(paths::data_dir),
        _ => paths::data_dir(),
    };
    let sock = resolved_visible_path(
        &data_dir
            .join("run")
            .join("sockets")
            .join(format!("{name}.sock")),
        denied_roots,
    );
    if let Some(sock) = sock
        && sock.exists()
    {
        return "running".to_string();
    }
    let status_path =
        resolved_visible_path(&animas_dir.join(name).join("status.json"), denied_roots);
    if let Some(status_path) = status_path
        && status_path.exists()
        && let Ok(text) = fs::read_to_string(&status_path)
        && let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&text)
    {
        let enabled = data.get("enabled").map(value_is_truthy).unwrap_or(true);
        if !enabled {
            return "disabled".to_string();
        }
        return "stopped".to_string();
    }
    "unknown".to_string()
}

fn format_anima_entry(
    name: &str,
    speciality: Option<&str>,
    aliases: Option<&[String]>,
    status: Option<&str>,
) -> String {
    let short_role = speciality.map(shorten_speciality).unwrap_or_default();
    let mut base = if !short_role.is_empty() {
        format!("{name} ({short_role})")
    } else {
        name.to_string()
    };
    if let Some(aliases) = aliases
        && !aliases.is_empty()
    {
        base = format!("{base} [別名: {}]", aliases.join("/"));
    }
    match status {
        Some("running") => base = format!("{base} 【稼働中】"),
        Some("stopped") => base = format!("{base} 【停止中】"),
        Some("disabled") => base = format!("{base} 【無効】"),
        _ => {}
    }
    base
}

struct TreeView<'a> {
    anima_name: &'a str,
    all_animas: &'a std::collections::BTreeMap<String, readers::AnimaInfo>,
    animas_dir: &'a Path,
    denied_roots: &'a [PathBuf],
    you_marker: &'a str,
    children: &'a HashMap<Option<String>, Vec<String>>,
}

fn render_tree_node(
    view: &TreeView<'_>,
    name: &str,
    prefix: &str,
    is_last: bool,
    is_root: bool,
    lines: &mut Vec<String>,
) {
    let acfg = view.all_animas.get(name);
    let spec = acfg.and_then(|c| c.speciality.as_deref());
    let aliases = acfg.map(|c| c.aliases.as_slice());
    let st = live_status(name, view.animas_dir, view.denied_roots);
    let label = format_anima_entry(name, spec, aliases, Some(&st));
    let suffix = if name == view.anima_name {
        view.you_marker.to_string()
    } else {
        String::new()
    };
    let marker = if is_root {
        ""
    } else if is_last {
        "└── "
    } else {
        "├── "
    };
    lines.push(format!("{prefix}{marker}{label}{suffix}"));
    let kids = view
        .children
        .get(&Some(name.to_string()))
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for (i, child) in kids.iter().enumerate() {
        let child_is_last = i + 1 == kids.len();
        let child_prefix = if is_root {
            prefix.to_string()
        } else {
            format!("{prefix}{}", if is_last { "    " } else { "│   " })
        };
        render_tree_node(view, child, &child_prefix, child_is_last, false, lines);
    }
}

fn build_full_org_tree(
    anima_name: &str,
    all_animas: &std::collections::BTreeMap<String, readers::AnimaInfo>,
    animas_dir: &Path,
    denied_roots: &[PathBuf],
) -> String {
    let ss = load_section_strings();
    let you_marker = ss
        .get("you_marker")
        .cloned()
        .unwrap_or_else(|| "  ← you".to_string());

    let mut children: HashMap<Option<String>, Vec<String>> = HashMap::new();
    for (name, info) in all_animas {
        children
            .entry(info.supervisor.clone())
            .or_default()
            .push(name.clone());
    }
    for kids in children.values_mut() {
        kids.sort();
    }

    let mut lines: Vec<String> = Vec::new();
    let view = TreeView {
        anima_name,
        all_animas,
        animas_dir,
        denied_roots,
        you_marker: &you_marker,
        children: &children,
    };
    let roots = children.get(&None).cloned().unwrap_or_default();
    for (i, root) in roots.iter().enumerate() {
        render_tree_node(&view, root, "", i + 1 == roots.len(), true, &mut lines);
    }
    lines.join("\n")
}

/// v1 `_build_org_context`.
pub fn org_context(
    anima_dir: &Path,
    other_animas: &[String],
    _execution_mode: &str,
    compact: bool,
) -> String {
    let anima_name = anima_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let data_dir = resolve_data_dir_for_anima(anima_dir);
    let animas_dir = data_dir.join("animas");
    let denied_roots = readers::load_denied_roots(anima_dir, &data_dir);
    let all_animas = readers::scan_all_animas(&animas_dir, &data_dir, &denied_roots);
    let all_animas = readers::filter_company_visible_animas(anima_dir, all_animas);
    if all_animas.is_empty() {
        return String::new();
    }
    let my_config = all_animas.get(&anima_name);
    let my_supervisor = my_config.and_then(|c| c.supervisor.clone());
    let my_speciality = my_config.and_then(|c| c.speciality.clone());
    let is_top_level = my_supervisor.is_none();

    if compact {
        let reports: Vec<String> = all_animas
            .iter()
            .filter(|(_, item)| item.supervisor.as_deref() == Some(anima_name.as_str()))
            .map(|(name, _)| name.clone())
            .collect();
        let role_raw = shorten_speciality(my_speciality.as_deref().unwrap_or(""));
        let role = if role_raw.is_empty() {
            anima_name.clone()
        } else {
            role_raw
        };
        let reports_line = if reports.is_empty() {
            "—".to_string()
        } else {
            reports.join(", ")
        };
        return assets::t(
            "builder.work_role",
            &[
                ("role", role.as_str()),
                ("supervisor", my_supervisor.as_deref().unwrap_or("—")),
                ("reports", reports_line.as_str()),
            ],
        );
    }

    if is_top_level && all_animas.len() > 1 {
        let anima_speciality = my_speciality
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback_string("unset", "(not set)"));
        let tree_text = build_full_org_tree(&anima_name, &all_animas, &animas_dir, &denied_roots);
        let mut parts = vec![
            assets::prompt(
                "builder/org_context_toplevel",
                &[
                    ("anima_speciality", anima_speciality.as_str()),
                    ("tree_text", tree_text.as_str()),
                ],
            )
            .unwrap_or_default(),
        ];
        if other_animas
            .iter()
            .any(|name| name != &anima_name && all_animas.contains_key(name))
            && let Some(cr) = assets::prompt_text("communication_rules")
        {
            parts.push(cr.to_string());
        }
        return parts.join("\n\n");
    }

    let supervisor_line = if let Some(supervisor) = my_supervisor.as_deref() {
        let sup_cfg = all_animas.get(supervisor);
        format_anima_entry(
            supervisor,
            sup_cfg.and_then(|c| c.speciality.as_deref()),
            None,
            None,
        )
    } else {
        fallback_string("none_top_level", "(none — you are top-level)")
    };

    let mut subordinates: Vec<String> = Vec::new();
    for (name, pcfg) in &all_animas {
        if name == &anima_name || pcfg.supervisor.as_deref() != Some(anima_name.as_str()) {
            continue;
        }
        let st = live_status(name, &animas_dir, &denied_roots);
        subordinates.push(format_anima_entry(
            name,
            pcfg.speciality.as_deref(),
            if pcfg.aliases.is_empty() {
                None
            } else {
                Some(pcfg.aliases.as_slice())
            },
            Some(&st),
        ));
    }

    let mut peers: Vec<String> = Vec::new();
    if let Some(my_supervisor) = my_supervisor.as_deref() {
        for (name, pcfg) in &all_animas {
            if name == &anima_name || pcfg.supervisor.as_deref() != Some(my_supervisor) {
                continue;
            }
            let st = live_status(name, &animas_dir, &denied_roots);
            peers.push(format_anima_entry(
                name,
                pcfg.speciality.as_deref(),
                if pcfg.aliases.is_empty() {
                    None
                } else {
                    Some(pcfg.aliases.as_slice())
                },
                Some(&st),
            ));
        }
    }

    let subordinates_line = if subordinates.is_empty() {
        fallback_string("none", "(none)")
    } else {
        subordinates.join(", ")
    };
    let peers_line = if peers.is_empty() {
        fallback_string("none", "(none)")
    } else {
        peers.join(", ")
    };
    let anima_speciality = my_speciality
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_string("unset", "(not set)"));

    let mut parts = vec![
        assets::prompt(
            "org_context",
            &[
                ("supervisor_line", supervisor_line.as_str()),
                ("subordinates_line", subordinates_line.as_str()),
                ("peers_line", peers_line.as_str()),
                ("anima_speciality", anima_speciality.as_str()),
            ],
        )
        .unwrap_or_default(),
    ];
    if other_animas
        .iter()
        .any(|name| name != &anima_name && all_animas.contains_key(name))
        && let Some(cr) = assets::prompt_text("communication_rules")
    {
        parts.push(cr.to_string());
    }
    parts.join("\n\n")
}
