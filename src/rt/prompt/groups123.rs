//! Prompt builder groups 1-3 (v1 `core/prompt/builder.py`).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

use super::config::Config;
use super::entry::{BudgetGroup, Kind, SectionEntry, TrimFrom};
use super::readers::{self, Clock, Resolution, ResolvedInteraction};
use crate::rt::assets;

const DEFAULT_GROUP1_HEADER: &str = "# 1. Environment and Action Rules";
const DEFAULT_GROUP2_HEADER: &str = "# 2. Yourself";
const DEFAULT_GROUP3_HEADER: &str = "# 6. Current Situation";
const DEFAULT_CURRENT_TIME_LABEL: &str = "**Current time**:";
const DEFAULT_CURRENT_STATE_HEADER: &str = "## Current State";
const DEFAULT_RESOLVED_HEADER: &str = "## Resolved Approvals (last {hours}h)";
const DEFAULT_RESOLVED_INTRO: &str = "The following approval requests have already been answered by a human. If current_state.md still has pending-approval blockers for these, close them. Do not re-notify (call_human) about already-answered matters.";
const DEFAULT_RESOLVED_ITEM: &str =
    "- callback_id: {callback_id} — \"{decision}\" by {actor} ({source}, {resolved_at})";

pub type SectionStrings = BTreeMap<String, String>;

/// Parsed `[key]: value` lines from `builder/sections`.
pub fn load_section_strings() -> SectionStrings {
    let raw = assets::prompt_text("builder/sections").unwrap_or("");
    parse_kv_template(raw)
}

fn parse_kv_template(raw: &str) -> SectionStrings {
    let mut result = BTreeMap::new();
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

fn ss_get(ss: &SectionStrings, key: &str, default: &str) -> String {
    ss.get(key).cloned().unwrap_or_else(|| default.to_string())
}

/// Python `str.format` for simple named fields; returns None on KeyError/ValueError.
fn format_named(template: &str, args: &[(&str, &str)]) -> Option<String> {
    let map: HashMap<&str, &str> = args.iter().copied().collect();
    let mut out = String::with_capacity(template.len());
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '{' => {
                if i + 1 < chars.len() && chars[i + 1] == '{' {
                    out.push('{');
                    i += 2;
                    continue;
                }
                let mut j = i + 1;
                while j < chars.len() && chars[j] != '}' && chars[j] != '{' {
                    j += 1;
                }
                if j >= chars.len() || chars[j] != '}' {
                    return None;
                }
                let field: String = chars[i + 1..j].iter().collect();
                let value = map.get(field.as_str())?;
                out.push_str(value);
                i = j + 1;
            }
            '}' => {
                if i + 1 < chars.len() && chars[i + 1] == '}' {
                    out.push('}');
                    i += 2;
                    continue;
                }
                return None;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}

fn char_prefix(s: &str, limit: usize) -> &str {
    if limit == 0 {
        return "";
    }
    match s.char_indices().nth(limit) {
        Some((index, _)) => &s[..index],
        None => s,
    }
}

fn char_suffix(s: &str, limit: usize) -> &str {
    if limit == 0 {
        return s;
    }
    let count = s.chars().count();
    if limit >= count {
        return s;
    }
    let start_chars = count - limit;
    match s.char_indices().nth(start_chars) {
        Some((index, _)) => &s[index..],
        None => s,
    }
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

fn push_elastic(
    out: &mut Vec<SectionEntry>,
    id: &str,
    priority: u8,
    content: String,
    trim_from: TrimFrom,
    budget_group: BudgetGroup,
) {
    push_section(
        out,
        id,
        priority,
        Kind::Elastic,
        content,
        trim_from,
        budget_group,
    );
}

fn anima_name(anima_dir: &Path) -> String {
    anima_dir
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// v1 `_build_emotion_instruction`: canonical sorted emotion list.
pub fn emotion_instruction() -> String {
    let mut emotions = [
        "smile",
        "laugh",
        "troubled",
        "surprised",
        "thinking",
        "embarrassed",
        "neutral",
    ];
    emotions.sort_unstable();
    let emotion_list = emotions.join(", ");
    assets::prompt(
        "builder/emotion_instruction",
        &[("emotion_list", emotion_list.as_str())],
    )
    .unwrap_or_default()
    .trim()
    .to_string()
}

fn python_splitlines_keepends(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            result.push(&text[start..=i]);
            start = i + 1;
            i += 1;
        } else if bytes[i] == b'\r' {
            i += if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                2
            } else {
                1
            };
            result.push(&text[start..i]);
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        result.push(&text[start..]);
    }
    result
}

fn identity_h2_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^ {0,3}##[ \t]+(?P<heading>.+?)\s*#*\s*$")
            .expect("static identity heading regex")
    })
}

/// v1 `_filter_identity_business_sections`.
pub fn filter_identity_business_sections(identity: &str, excluded_headings: &[String]) -> String {
    let exclusions: Vec<String> = excluded_headings
        .iter()
        .filter(|heading| !heading.trim().is_empty())
        .map(|heading| heading.to_lowercase())
        .collect();
    if identity.is_empty() || exclusions.is_empty() {
        return identity.to_string();
    }

    let mut sections: Vec<(bool, String)> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut current_excluded = false;
    let mut found_heading = false;
    let mut in_fence = false;

    for line in python_splitlines_keepends(identity) {
        let stripped = line.trim_start();
        if stripped.starts_with("```") || stripped.starts_with("~~~") {
            in_fence = !in_fence;
        }
        let line_without_ending = line.trim_end_matches(['\r', '\n']);
        let matched = if in_fence {
            None
        } else {
            identity_h2_re()
                .captures(line_without_ending)
                .and_then(|caps| caps.name("heading").map(|m| m.as_str().to_string()))
        };
        if let Some(heading) = matched {
            found_heading = true;
            if !current.is_empty() {
                sections.push((current_excluded, current.concat()));
            }
            current = vec![line];
            let heading_lower = heading.to_lowercase();
            current_excluded = exclusions.iter().any(|ex| heading_lower.contains(ex));
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        sections.push((current_excluded, current.concat()));
    }
    if !found_heading {
        return identity.to_string();
    }
    let filtered = sections
        .into_iter()
        .filter(|(excluded, _)| !excluded)
        .map(|(_, content)| content)
        .collect::<String>();
    filtered.trim().to_string()
}

/// v1 `_is_placeholder_vision`.
pub fn is_placeholder_vision(text: &str) -> bool {
    let body_lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect();
    let body = body_lines.join("\n");
    let body = body.trim();
    if body.chars().count() < 40 {
        return true;
    }
    let is_trim_char = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '[' | ']'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
                    | '（'
                    | '）'
                    | '：'
                    | ':'
                    | '.'
                    | '_'
                    | '*'
                    | '-'
            )
    };
    let normalized = body.trim_matches(is_trim_char).to_lowercase();
    matches!(
        normalized.as_str(),
        "要記入"
            | "未記入"
            | "todo"
            | "tbd"
            | "to be determined"
            | "not entered"
            | "not filled in"
            | "작성 필요"
            | "미작성"
            | "추후 작성"
    )
}

/// Group 1: environment, workspace, identity, injection, behavior rules.
pub fn group1(
    anima_dir: &Path,
    data_dir: &Path,
    config: &Config,
    is_chat: bool,
    is_inbox: bool,
) -> Vec<SectionEntry> {
    let ss = load_section_strings();
    let mut out = Vec::new();
    let name = anima_name(anima_dir);

    push_rigid(
        &mut out,
        "group1_header",
        1,
        ss_get(&ss, "group1_header", DEFAULT_GROUP1_HEADER),
    );

    let data_dir_str = data_dir.to_string_lossy();
    let dw = readers::read_default_workspace(anima_dir, config);
    if !dw.is_empty() {
        push_rigid(&mut out, "default_workspace", 2, dw);
        let rules = assets::prompt(
            "builder/repo_work_rules",
            &[("data_dir", data_dir_str.as_ref())],
        )
        .unwrap_or_default();
        push_rigid(&mut out, "repo_work_rules", 2, rules);
    }

    if is_chat {
        let environment = assets::prompt(
            "environment",
            &[
                ("data_dir", data_dir_str.as_ref()),
                ("anima_name", name.as_str()),
            ],
        )
        .unwrap_or_default();
        push_rigid(&mut out, "environment", 2, environment);
    }

    let identity = if is_chat {
        let mut identity = readers::read_identity(anima_dir, data_dir);
        let soul = readers::read_soul(anima_dir, data_dir);
        if !soul.trim().is_empty() {
            let mut parts: Vec<&str> = Vec::new();
            if !identity.trim().is_empty() {
                parts.push(identity.as_str());
            }
            if !soul.trim().is_empty() {
                parts.push(soul.as_str());
            }
            identity = parts.join("\n\n");
        }
        identity
    } else {
        let filtered = filter_identity_business_sections(
            &readers::read_identity(anima_dir, data_dir),
            &config.prompt.identity_business_exclude_headings,
        );
        let mut identity = format!("Anima: {name}\n{filtered}").trim().to_string();
        if is_inbox {
            let soul = readers::read_soul(anima_dir, data_dir);
            let voice = soul
                .lines()
                .map(|line| line.trim())
                .find(|line| !line.is_empty() && !line.trim_start().starts_with('#'))
                .unwrap_or("");
            if !voice.is_empty() {
                identity.push('\n');
                identity.push_str(char_prefix(voice, 120));
            }
        }
        identity
    };
    push_rigid(&mut out, "identity", 1, identity);

    let injection = readers::read_injection(anima_dir, data_dir);
    if !injection.is_empty() {
        push_rigid(&mut out, "injection", 1, injection);
    }

    if let Some(behavior_rules) = assets::prompt_text("behavior_rules")
        && !behavior_rules.is_empty()
    {
        push_rigid(&mut out, "behavior_rules", 2, behavior_rules.to_string());
    }
    out
}

/// Group 2: bootstrap, vision, specialty prompt, permissions.
pub fn group2(
    anima_dir: &Path,
    data_dir: &Path,
    permissions: &str,
    is_background_auto: bool,
) -> Vec<SectionEntry> {
    let ss = load_section_strings();
    let mut out = Vec::new();

    push_rigid(
        &mut out,
        "group2_header",
        1,
        ss_get(&ss, "group2_header", DEFAULT_GROUP2_HEADER),
    );

    let bootstrap = readers::read_bootstrap(anima_dir, data_dir);
    if !bootstrap.is_empty() {
        push_rigid(&mut out, "bootstrap", 3, bootstrap);
    }

    if !is_background_auto {
        if let Some((summary, reference_path)) =
            readers::read_company_vision_summary(anima_dir, data_dir)
            && !summary.trim().is_empty()
        {
            let summary = summary.trim();
            let reference = assets::t(
                "memory.company_vision_summary_reference",
                &[("path", reference_path.as_str())],
            );
            push_rigid(&mut out, "vision", 3, format!("{summary}\n{reference}"));
        } else {
            let vision = readers::read_company_vision(anima_dir, data_dir);
            if !vision.is_empty() && !is_placeholder_vision(&vision) {
                push_rigid(&mut out, "vision", 3, vision);
            }
        }
        let specialty = readers::read_specialty_prompt(anima_dir, data_dir);
        if !specialty.is_empty() {
            push_rigid(&mut out, "specialty", 3, specialty);
        }
    }

    if !permissions.is_empty() {
        push_rigid(&mut out, "permissions", 1, permissions.to_string());
    }
    out
}

/// v1 `_format_resolved_at_local` for a parsed interaction timestamp.
pub fn format_resolved_at_local(resolved_at: &readers::ResolvedAt, clock: &Clock) -> String {
    resolved_at.format_local(clock)
}

/// v1 `_build_resolved_approvals_section`.
pub fn resolved_approvals_section(
    anima_name: &str,
    data_dir: &Path,
    config: &Config,
    clock: &Clock,
    ss: &SectionStrings,
) -> String {
    let hours = config.heartbeat.resolved_interaction_reminder_hours;
    if hours <= 0 {
        return String::new();
    }
    let pairs = readers::list_resolved_for_anima(data_dir, anima_name, hours, clock);
    let approval_pairs: Vec<ResolvedInteraction> = pairs
        .into_iter()
        .filter(|pair| pair.category.to_lowercase().contains("approval"))
        .collect();
    if approval_pairs.is_empty() {
        return String::new();
    }

    let header_tmpl = ss_get(ss, "resolved_approvals_header", DEFAULT_RESOLVED_HEADER);
    let intro = ss_get(ss, "resolved_approvals_intro", DEFAULT_RESOLVED_INTRO);
    let item_tmpl = ss_get(ss, "resolved_approvals_item", DEFAULT_RESOLVED_ITEM);
    let hours_str = hours.to_string();
    let header = format_named(&header_tmpl, &[("hours", hours_str.as_str())])
        .unwrap_or_else(|| header_tmpl.clone());

    let mut lines = vec![header, String::new(), intro, String::new()];
    for pair in &approval_pairs {
        let resolved_at = format_resolved_at_local(&pair.resolved_at, clock);
        let item = format_named(
            &item_tmpl,
            &[
                ("callback_id", pair.callback_id.as_str()),
                ("decision", pair.decision.as_str()),
                ("actor", pair.actor.as_str()),
                ("source", pair.source.as_str()),
                ("resolved_at", resolved_at.as_str()),
            ],
        )
        .unwrap_or_else(|| {
            format!(
                "- callback_id: {} — \"{}\" by {} ({}, {})",
                pair.callback_id, pair.decision, pair.actor, pair.source, resolved_at
            )
        });
        lines.push(item);
    }
    lines.join("\n")
}

fn resolution_display_resolver(resolution: &Resolution) -> String {
    if resolution.resolver_missing {
        "unknown".to_string()
    } else {
        match resolution.resolver.as_deref() {
            Some(value) => value.to_string(),
            None => "None".to_string(),
        }
    }
}

/// v1 `_build_resolution_registry_section`.
fn build_resolution_registry_section(
    anima_dir: &Path,
    data_dir: &Path,
    clock: &Clock,
    ss: &SectionStrings,
) -> String {
    let _ = ss;
    let resolutions = readers::read_resolutions(anima_dir, data_dir, clock, 7);
    if resolutions.is_empty() {
        return String::new();
    }
    let resolutions = readers::filter_resolutions_by_company(anima_dir, resolutions);
    let resolutions = readers::filter_relevant_resolutions(anima_dir, data_dir, resolutions);
    if resolutions.is_empty() {
        return String::new();
    }

    let mut order: Vec<Option<String>> = Vec::new();
    let mut seen: HashMap<Option<String>, Resolution> = HashMap::new();
    for resolution in resolutions {
        let key = resolution.issue.clone();
        if !seen.contains_key(&key) {
            order.push(key.clone());
        }
        seen.insert(key, resolution);
    }
    let mut deduped: Vec<Resolution> = Vec::new();
    for key in order {
        if let Some(resolution) = seen.remove(&key) {
            deduped.push(resolution);
        }
    }
    deduped.sort_by(|a, b| a.ts.cmp(&b.ts));
    let start = deduped.len().saturating_sub(10);
    let lines: Vec<String> = deduped[start..]
        .iter()
        .map(|resolution| {
            let ts = char_prefix(&resolution.ts, 16);
            let resolver = resolution_display_resolver(resolution);
            let issue = match resolution.issue.as_deref() {
                Some(value) => value.to_string(),
                None => "None".to_string(),
            };
            format!("- [{ts}] {resolver}: {issue}")
        })
        .collect();
    let res_lines = lines.join("\n");
    assets::prompt(
        "builder/resolution_registry",
        &[("res_lines", res_lines.as_str())],
    )
    .unwrap_or_default()
}

fn current_entry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^## +(?:[0-9]{1,4}[-/][0-9]{1,2}|[^\n]*（[^）]*[0-9]{1,4}[-/][0-9]{1,2})")
            .expect("static current entry regex")
    })
}

/// v1 `_current_entry`: keep preamble + latest dated update, truncating if needed.
pub fn current_entry(state: &str, limit: usize) -> String {
    let bytes = state.as_bytes();
    let mut line_starts: Vec<usize> = Vec::new();
    if !state.is_empty() {
        line_starts.push(0);
    }
    for i in 0..bytes.len() {
        if bytes[i] == b'\n' && i + 1 < bytes.len() {
            line_starts.push(i + 1);
        }
    }
    let mut positions: Vec<usize> = Vec::new();
    for start in line_starts {
        let end = state[start..]
            .find('\n')
            .map(|offset| start + offset)
            .unwrap_or(state.len());
        let line = state[start..end].trim_end_matches('\r');
        if current_entry_re().is_match(line) {
            positions.push(start);
        }
    }

    let owned: String;
    let mut state_view = state;
    if positions.len() > 1 {
        let mut entries: Vec<&str> = Vec::new();
        let mut start = 0usize;
        for position in &positions {
            entries.push(&state[start..*position]);
            start = *position;
        }
        entries.push(&state[start..]);
        let first = entries[0].trim();
        let last = entries[entries.len() - 1].trim();
        let prefix = char_prefix(first, limit / 2);
        owned = format!("{prefix}\n{last}");
        state_view = &owned;
    }
    let trimmed = state_view.trim();
    let trimmed_owned = trimmed.to_string();
    let char_count = trimmed_owned.chars().count();
    if char_count <= limit {
        return trimmed.to_string();
    }
    let suffix_count = limit.div_ceil(2);
    let prefix = char_prefix(&trimmed_owned, limit / 2);
    let suffix = char_suffix(&trimmed_owned, suffix_count);
    format!("{prefix}\n… [state/current_state.md] …\n{suffix}")
}

/// v1 `wrap_priming` (trust boundary tags with source/trust attributes).
pub fn escape_boundary_tags(content: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)</?(?:external_message|tool_result|priming)\b")
            .expect("static boundary tag regex")
    });
    let mut out = String::with_capacity(content.len());
    let mut last = 0usize;
    for matched in re.find_iter(content) {
        out.push_str(&content[last..matched.start()]);
        out.push('＜');
        out.push_str(&matched.as_str()[1..]);
        last = matched.end();
    }
    out.push_str(&content[last..]);
    out
}

pub fn wrap_priming(source: &str, content: &str, trust: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let escaped = escape_boundary_tags(content);
    format!("<priming source=\"{source}\" trust=\"{trust}\">\n{escaped}\n</priming>")
}

#[derive(Debug, Clone, Default)]
pub struct EventContext {
    pub sender_profile: String,
    pub pending_tasks: String,
    pub recent_outbound: String,
    pub pending_human_notifications: String,
}

/// v1 `core.memory.priming.format.event_blocks`.
pub fn event_blocks(result: &EventContext) -> Vec<(&'static str, String)> {
    let mut blocks = Vec::new();
    if !result.pending_tasks.trim().is_empty() {
        let tasks = wrap_priming("pending_tasks", &result.pending_tasks, "medium");
        let header = assets::t("priming.pending_tasks_header", &[]);
        blocks.push(("pending_tasks", format!("{header}\n{tasks}")));
    }
    if !result.recent_outbound.trim().is_empty() {
        blocks.push((
            "recent_outbound",
            wrap_priming("recent_outbound", &result.recent_outbound, "trusted"),
        ));
    }
    if !result.sender_profile.trim().is_empty() {
        blocks.push((
            "sender_profile",
            wrap_priming("sender_profile", &result.sender_profile, "medium"),
        ));
    }
    blocks
}

/// Group 3: current state, resolved approvals, resolutions, priming, shortterm.
#[allow(clippy::too_many_arguments)]
pub fn group3(
    anima_dir: &Path,
    data_dir: &Path,
    config: &Config,
    clock: &Clock,
    scale: f64,
    event_context: Option<&EventContext>,
    is_heartbeat: bool,
    is_chat: bool,
    shortterm_text: &str,
) -> Vec<SectionEntry> {
    let ss = load_section_strings();
    let mut out = Vec::new();
    let name = anima_name(anima_dir);

    push_rigid(
        &mut out,
        "group3_header",
        1,
        ss_get(&ss, "group3_header", DEFAULT_GROUP3_HEADER),
    );

    let current_time = format!(
        "{} ({})",
        clock.now.format("%Y-%m-%d %H:%M"),
        clock.zone_label
    );
    let time_label = ss_get(&ss, "current_time_label", DEFAULT_CURRENT_TIME_LABEL);
    push_rigid(
        &mut out,
        "current_time",
        1,
        format!("{time_label} {current_time}"),
    );

    let state_max = if is_chat { (600.0 * scale) as i64 } else { 400 };
    let state = readers::read_current_state(anima_dir, data_dir);
    let mut state_content = String::new();
    if !state.is_empty() && state.trim() != "status: idle" {
        let limit = state_max.max(300) as usize;
        let entry = current_entry(&state, limit);
        state_content = assets::prompt("builder/task_in_progress", &[("state", entry.as_str())])
            .unwrap_or_default();
    } else if !state.is_empty() {
        let header = ss_get(&ss, "current_state_header", DEFAULT_CURRENT_STATE_HEADER);
        state_content = format!("{header}\n\n{state}");
    }
    if !state_content.is_empty() {
        push_elastic(
            &mut out,
            "current_state",
            2,
            state_content,
            TrimFrom::Head,
            BudgetGroup::Framework,
        );
    }

    let resolved_block = resolved_approvals_section(&name, data_dir, config, clock, &ss);
    if !resolved_block.is_empty() {
        push_rigid(&mut out, "resolved_approvals", 1, resolved_block);
    }

    let resolution_block = build_resolution_registry_section(anima_dir, data_dir, clock, &ss);
    if !resolution_block.is_empty() {
        push_rigid(&mut out, "resolution_registry", 2, resolution_block);
    }

    if let Some(context) = event_context {
        for (source, block) in event_blocks(context) {
            if source == "sender_profile" {
                push_elastic(
                    &mut out,
                    source,
                    2,
                    block,
                    TrimFrom::Tail,
                    BudgetGroup::Recall,
                );
            } else {
                push_rigid(&mut out, source, 1, block);
            }
        }
        if (is_chat || is_heartbeat) && !context.pending_human_notifications.is_empty() {
            push_rigid(
                &mut out,
                "pending_human_notifications",
                1,
                context.pending_human_notifications.clone(),
            );
        }
    }
    if !shortterm_text.is_empty() {
        push_elastic(
            &mut out,
            "shortterm",
            3,
            shortterm_text.to_string(),
            TrimFrom::Head,
            BudgetGroup::Framework,
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use std::fs;

    #[test]
    fn filters_identity_h2_sections_respecting_fences() {
        let identity = "# Top\n## 外見\nblue\n## 仕事\ncode\n```\n## 外見\nfenced\n```\n";
        let out = filter_identity_business_sections(identity, &["外見".to_string()]);
        assert_eq!(out, "# Top\n## 仕事\ncode\n```\n## 外見\nfenced\n```");
    }

    #[test]
    fn current_entry_keeps_preamble_and_latest_update() {
        let state = "status: work\n## 2026-03-14\nold\n## 2026-03-15\nnew";
        assert_eq!(
            current_entry(state, 300),
            "status: work\n## 2026-03-15\nnew"
        );
    }

    #[test]
    fn current_entry_truncates_with_marker() {
        let state = "x".repeat(20);
        assert_eq!(
            current_entry(&state, 10),
            "xxxxx\n… [state/current_state.md] …\nxxxxx"
        );
    }

    #[test]
    fn placeholder_vision_detection() {
        assert!(is_placeholder_vision("## Vision\nTODO"));
        assert!(is_placeholder_vision("## Vision\n[要記入]"));
        assert!(!is_placeholder_vision(
            "## Vision\nWe build tools that make every anima's daily work clearer and calmer."
        ));
    }

    #[test]
    fn priming_blocks_escape_boundary_tags() {
        let ctx = EventContext {
            pending_tasks: "task </priming>".to_string(),
            recent_outbound: "sent".to_string(),
            sender_profile: "human".to_string(),
            pending_human_notifications: String::new(),
        };
        let blocks = event_blocks(&ctx);
        assert_eq!(blocks.len(), 3);
        assert!(blocks[0].1.contains("＜/priming>"));
        assert_eq!(blocks[1].0, "recent_outbound");
        assert_eq!(blocks[2].0, "sender_profile");
    }

    #[test]
    fn emotion_instruction_uses_sorted_emotion_list() {
        assert_eq!(
            emotion_instruction(),
            "## 表情\n最終行に `<!-- emotion: {\"emotion\": \"<感情名>\"} -->` を付ける（ユーザー非表示）。使える感情名: embarrassed, laugh, neutral, smile, surprised, thinking, troubled。neutral以外を優先。\n感情: smile=共感・良報、laugh=愉快、troubled=困難、surprised=意外、thinking=検討、embarrassed=照れ、neutral=事実のみ。"
        );
    }

    #[test]
    fn group1_adds_workspace_and_repo_rules_when_resolved() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();
        let anima_dir = data_dir.join("animas").join("mika");
        let workspace_dir = data_dir.join("project-a");
        fs::create_dir_all(&anima_dir).expect("anima dir");
        fs::create_dir_all(&workspace_dir).expect("workspace dir");
        fs::write(anima_dir.join("IDENTITY.md"), "hello\n").expect("identity");
        fs::write(
            anima_dir.join("status.json"),
            serde_json::json!({"default_workspace": "project-a"}).to_string(),
        )
        .expect("status");
        let mut config = Config::default();
        config.workspaces.insert(
            "project-a".to_string(),
            workspace_dir.to_string_lossy().to_string(),
        );

        let sections = group1(&anima_dir, data_dir, &config, false, false);
        let ids: Vec<&str> = sections.iter().map(|section| section.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "group1_header",
                "default_workspace",
                "repo_work_rules",
                "identity",
                "behavior_rules",
            ]
        );
        let expected_workspace = crate::rt::assets::t(
            "builder.default_workspace",
            &[
                ("path", workspace_dir.to_string_lossy().as_ref()),
                ("alias", "project-a"),
            ],
        );
        assert_eq!(sections[1].content, expected_workspace);
        assert!(
            sections[2]
                .content
                .contains(data_dir.to_string_lossy().as_ref())
        );
        assert_eq!(sections[3].content, "Anima: mika\nhello");
    }

    #[test]
    fn group2_uses_vision_summary_branch_and_group3_handles_idle_state() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();
        let anima_dir = data_dir.join("animas").join("mika");
        let company_dir = data_dir.join("companies").join("sora");
        fs::create_dir_all(&anima_dir).expect("anima dir");
        fs::create_dir_all(&company_dir).expect("company dir");
        fs::write(
            anima_dir.join("status.json"),
            serde_json::json!({"company": "sora"}).to_string(),
        )
        .expect("status");
        fs::write(company_dir.join("vision.md"), "# Vision\nfull vision body").expect("vision");
        fs::write(company_dir.join("vision_summary.md"), "summary text").expect("summary");

        let group2_sections = group2(&anima_dir, data_dir, "", false);
        let vision = group2_sections
            .iter()
            .find(|section| section.id == "vision")
            .expect("vision section");
        let reference = crate::rt::assets::t(
            "memory.company_vision_summary_reference",
            &[(
                "path",
                readers::read_company_vision_summary(&anima_dir, data_dir)
                    .expect("summary tuple")
                    .1
                    .as_str(),
            )],
        );
        assert_eq!(vision.content, format!("summary text\n{reference}"));

        let clock = Clock::new(
            DateTime::parse_from_rfc3339("2026-03-15T10:30:00+09:00").expect("clock"),
            "JST",
        );
        let config = Config::default();
        let group3_sections = group3(
            &anima_dir, data_dir, &config, &clock, 1.0, None, false, false, "",
        );
        let state = group3_sections
            .iter()
            .find(|section| section.id == "current_state")
            .expect("current state section");
        assert_eq!(state.content, "## 現在の状態\n\nstatus: idle");
        assert_eq!(state.kind, Kind::Elastic);
        assert_eq!(state.trim_from, TrimFrom::Head);
        assert!(
            group3_sections
                .iter()
                .all(|section| section.id != "resolved_approvals")
        );
    }
}
