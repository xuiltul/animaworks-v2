//! Shared Board channel store ported from v1 `core/messaging/{board,board_reads,
//! board_deliveries,board_fanout,messenger}.py` and `core/messaging/outbound_auto.py`.
//!
//! This module is deliberately independent of the MCP tool layer so the web UI,
//! Slack gateway and other runtimes can reuse the same ACL, read-cursor,
//! fan-out and outbound-sync logic.

use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::assets;
use crate::rt::comms::external::{
    ExternalEndpoints, env_value, http_post_json, md_to_slack_mrkdwn, resolve_anima_icon_url,
    resolve_env_style_credential, resolve_per_anima_token,
};
use crate::rt::config::{Config, load_config};
use crate::rt::locks::locked_path;
use crate::rt::messenger::{Messenger, SendOptions};
use crate::rt::state::{
    JsonWriteOptions, append_jsonl_locked, atomic_write_json_opts, format_iso, parse_iso_aware,
};
use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_PICKED: usize = 500;
const MAX_SLACK_TEXT: usize = 40000;

// ── Identities and decisions ────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrincipalKind {
    Anima,
    Human,
    Operator,
    External,
    Hub,
}

impl PrincipalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anima => "anima",
            Self::Human => "human",
            Self::Operator => "operator",
            Self::External => "external",
            Self::Hub => "hub",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub kind: PrincipalKind,
    pub name: String,
    pub company: Option<String>,
    pub company_known: bool,
    pub external_kind: Option<String>,
}

impl Principal {
    pub fn human(name: impl Into<String>) -> Self {
        Self {
            kind: PrincipalKind::Human,
            name: name.into(),
            company: None,
            company_known: true,
            external_kind: None,
        }
    }

    pub fn operator(name: impl Into<String>) -> Self {
        Self {
            kind: PrincipalKind::Operator,
            name: name.into(),
            company: None,
            company_known: true,
            external_kind: None,
        }
    }

    pub fn hub(name: impl Into<String>, company: impl Into<String>) -> Self {
        Self {
            kind: PrincipalKind::Hub,
            name: name.into(),
            company: Some(company.into()),
            company_known: true,
            external_kind: None,
        }
    }

    pub fn external(name: impl Into<String>, external_kind: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            kind: PrincipalKind::External,
            name: if name.is_empty() {
                "external".to_string()
            } else {
                name
            },
            company: None,
            company_known: true,
            external_kind: Some(external_kind.into()),
        }
    }

    pub fn anima(name: impl Into<String>, animas_dir: &Path) -> Self {
        let name = name.into();
        let (known, company) = read_anima_company_checked(&animas_dir.join(&name));
        Self {
            kind: PrincipalKind::Anima,
            name,
            company,
            company_known: known,
            external_kind: None,
        }
    }

    pub fn kind_str(&self) -> &'static str {
        self.kind.as_str()
    }

    pub fn source_for(&self, origin: &str) -> &'static str {
        match self.kind {
            PrincipalKind::Anima => "anima",
            PrincipalKind::Hub => "hub",
            PrincipalKind::Human | PrincipalKind::Operator => "human",
            PrincipalKind::External => {
                if origin == "slack" || origin == "discord" {
                    if origin == "slack" {
                        "slack"
                    } else {
                        "discord"
                    }
                } else {
                    "human"
                }
            }
        }
    }

    pub fn channel_kind(&self) -> String {
        match self.kind {
            PrincipalKind::External => format!(
                "external_{}",
                self.external_kind.as_deref().unwrap_or("user")
            ),
            PrincipalKind::Hub => "external_agent".to_string(),
            other => other.as_str().to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardAction {
    Read,
    Write,
    MentionTarget,
    Outbound,
}

impl BoardAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::MentionTarget => "mention_target",
            Self::Outbound => "outbound",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub allowed: bool,
    pub reason: String,
}

fn decision(allowed: bool, reason: impl Into<String>) -> Decision {
    Decision {
        allowed,
        reason: reason.into(),
    }
}

// ── Channel names and metadata ──────────────────────────────────────────────

const SAFE_NAME_RE: &str = r"^[a-z][a-z0-9_-]{0,30}$";

fn name_regex() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(SAFE_NAME_RE).expect("valid name regex"))
}

/// v1 `Messenger._validate_name`: returns `Invalid {kind}: {name!r}` on failure.
pub fn validate_name(name: &str, kind: &str) -> Result<(), String> {
    if name_regex().is_match(name) {
        Ok(())
    } else {
        Err(format!("Invalid {kind}: {}", py_repr_string(name)))
    }
}

pub fn validate_channel_name(name: &str) -> Result<(), String> {
    validate_name(name, "channel name")
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChannelMeta {
    pub members: Vec<String>,
    pub created_by: String,
    pub created_at: String,
    pub description: String,
    pub closed: bool,
    pub slack_sync_disabled: bool,
    pub slack_deleted_at: String,
    pub company: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaState {
    Missing,
    Ok,
    Unreadable,
}

fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn value_as_string_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(other) => other.to_string(),
    }
}

fn pipeline_str_or_empty(value: Option<&Value>) -> String {
    if !py_truthy(value) {
        String::new()
    } else {
        value_as_string_or_empty(value)
    }
}

pub fn load_channel_meta_state(
    shared_dir: &Path,
    channel: &str,
) -> (MetaState, Option<ChannelMeta>) {
    let meta_path = shared_dir
        .join("channels")
        .join(format!("{channel}.meta.json"));
    let text = match fs::read_to_string(&meta_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (MetaState::Missing, None);
        }
        Err(_) => return (MetaState::Unreadable, None),
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => return (MetaState::Unreadable, None),
    };
    let Some(obj) = value.as_object() else {
        return (MetaState::Unreadable, None);
    };
    let members = obj
        .get("members")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let meta = ChannelMeta {
        members,
        created_by: value_as_string_or_empty(obj.get("created_by")),
        created_at: value_as_string_or_empty(obj.get("created_at")),
        description: value_as_string_or_empty(obj.get("description")),
        closed: py_truthy(obj.get("closed")),
        slack_sync_disabled: py_truthy(obj.get("slack_sync_disabled")),
        slack_deleted_at: value_as_string_or_empty(obj.get("slack_deleted_at")),
        company: value_as_string_or_empty(obj.get("company")),
    };
    (MetaState::Ok, Some(meta))
}

pub fn load_channel_meta(shared_dir: &Path, channel: &str) -> Option<ChannelMeta> {
    let (state, meta) = load_channel_meta_state(shared_dir, channel);
    if state == MetaState::Ok { meta } else { None }
}

pub fn is_channel_member(shared_dir: &Path, channel: &str, anima_name: &str, source: &str) -> bool {
    if source == "human" {
        return true;
    }
    let (state, meta) = load_channel_meta_state(shared_dir, channel);
    if state == MetaState::Unreadable {
        return false;
    }
    if state == MetaState::Missing {
        return true;
    }
    if let Some(meta) = meta {
        if meta.members.is_empty() && !meta.closed {
            return true;
        }
        if meta.closed {
            return false;
        }
        meta.members.iter().any(|m| m == anima_name)
    } else {
        true
    }
}

// ── Status/company helpers ──────────────────────────────────────────────────

fn read_status_checked(anima_dir: &Path) -> (bool, Option<Value>) {
    let status_path = anima_dir.join("status.json");
    let Ok(text) = fs::read_to_string(&status_path) else {
        return (false, None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (false, None);
    };
    if value.is_object() {
        (true, Some(value))
    } else {
        (false, None)
    }
}

pub fn company_of_members(animas_dir: &Path, members: &[String]) -> (bool, String) {
    let mut companies: BTreeSet<String> = BTreeSet::new();
    for member in members {
        let (known, company) = read_anima_company_checked(&animas_dir.join(member));
        if !known {
            return (false, String::new());
        }
        if let Some(company) = company.filter(|company| !company.is_empty()) {
            companies.insert(company);
        }
    }
    if companies.len() > 1 {
        return (false, String::new());
    }
    (true, companies.into_iter().next().unwrap_or_default())
}

fn read_anima_company_checked(anima_dir: &Path) -> (bool, Option<String>) {
    if !anima_dir.is_dir() {
        return (false, None);
    }
    let (readable, status) = read_status_checked(anima_dir);
    if !readable {
        return (false, None);
    }
    let company = status
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("company"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (true, company)
}

pub fn save_channel_meta(
    shared_dir: &Path,
    channel: &str,
    meta: &ChannelMeta,
) -> anyhow::Result<()> {
    let meta_path = shared_dir
        .join("channels")
        .join(format!("{channel}.meta.json"));
    let mut data = Map::new();
    data.insert(
        "members".into(),
        Value::Array(meta.members.iter().cloned().map(Value::String).collect()),
    );
    data.insert("created_by".into(), Value::String(meta.created_by.clone()));
    data.insert("created_at".into(), Value::String(meta.created_at.clone()));
    data.insert(
        "description".into(),
        Value::String(meta.description.clone()),
    );
    data.insert("closed".into(), Value::Bool(meta.closed));
    data.insert(
        "slack_sync_disabled".into(),
        Value::Bool(meta.slack_sync_disabled),
    );
    data.insert(
        "slack_deleted_at".into(),
        Value::String(meta.slack_deleted_at.clone()),
    );
    data.insert("company".into(), Value::String(meta.company.clone()));
    crate::rt::state::update_json(
        &meta_path,
        &crate::rt::state::UpdateJsonOptions::new(None, false, true),
        |current| {
            *current = Value::Object(data);
            Ok(())
        },
    )?;
    Ok(())
}

fn checked_company_membership(name: &str, animas_dir: &Path) -> (bool, Option<String>) {
    if name.is_empty() {
        return (false, None);
    }
    let root = fs::canonicalize(animas_dir).unwrap_or_else(|_| animas_dir.to_path_buf());
    let lexical = root.join(name);
    let candidate = fs::canonicalize(&lexical).unwrap_or(lexical);
    if candidate.parent() != Some(root.as_path()) {
        return (false, None);
    }
    read_anima_company_checked(&candidate)
}

/// Local company boundary check. The host-server fallback is unavailable here,
/// so an unreadable side fails closed just like v1 when the fallback fails.
pub fn check_company_boundary(
    from_anima: &str,
    to_anima: &str,
    animas_dir: &Path,
) -> (bool, bool, Option<String>) {
    let (from_readable, from_company) = checked_company_membership(from_anima, animas_dir);
    let (to_readable, to_company) = checked_company_membership(to_anima, animas_dir);
    if from_readable && to_readable {
        let cross = match (&from_company, &to_company) {
            (Some(a), Some(b)) => a != b,
            _ => false,
        };
        (cross, false, to_company)
    } else {
        (true, true, None)
    }
}

pub fn company_display_name(company: &str, data_dir: &Path) -> String {
    let company = company.trim();
    if !company.is_empty() && !company.contains('/') && company != "." && company != ".." {
        let path = data_dir
            .join("companies")
            .join(company)
            .join("company.json");
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text)
            && let Some(name) = obj.get("display_name").and_then(Value::as_str)
            && !name.trim().is_empty()
        {
            return name.trim().to_string();
        }
    }
    company.to_string()
}

// ── Hub settings and members ────────────────────────────────────────────────

fn hub_object(config: &Config) -> Option<&Map<String, Value>> {
    config.extra.get("hub").and_then(Value::as_object)
}

pub fn hub_boards(config: &Config) -> Vec<String> {
    let Some(hub) = hub_object(config) else {
        return vec!["hub".to_string()];
    };
    let primary = hub
        .get("board")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("hub")
        .to_string();
    let mut result = vec![primary.clone()];
    let mut seen: HashSet<String> = HashSet::from([primary]);
    if let Some(Value::Array(extras)) = hub.get("extra_boards") {
        for raw in extras {
            let Some(raw) = raw.as_str() else { continue };
            let name = raw.trim();
            if name.is_empty() || seen.contains(name) {
                continue;
            }
            if validate_name(name, "board name").is_err() {
                continue;
            }
            seen.insert(name.to_string());
            result.push(name.to_string());
        }
    }
    result
}

#[derive(Clone, Debug)]
pub struct HubMember {
    pub id: String,
    pub display_name: String,
    pub kind: String,
    pub company: String,
    pub enabled: bool,
    pub message_route: Option<Map<String, Value>>,
}

fn load_hub_members(shared_dir: &Path) -> BTreeMap<String, HubMember> {
    let directory = shared_dir.join("hub").join("members");
    let Ok(entries) = fs::read_dir(&directory) else {
        return BTreeMap::new();
    };
    let animas_dir = shared_dir.parent().map(|p| p.join("animas"));
    let anima_names: HashSet<String> = animas_dir
        .as_deref()
        .and_then(|dir| fs::read_dir(dir).ok())
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();
    let mut members = BTreeMap::new();
    for path in paths {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        if id.is_empty() || id != stem || anima_names.contains(&id) {
            continue;
        }
        let display_name = obj
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("vendor_bot")
            .to_string();
        let company = obj
            .get("company")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let enabled = match obj.get("enabled") {
            None => true,
            Some(v) => py_truthy(Some(v)),
        };
        let message_route = obj.get("message_route").and_then(Value::as_object).cloned();
        members.insert(
            id.clone(),
            HubMember {
                id,
                display_name,
                kind,
                company,
                enabled,
                message_route,
            },
        );
    }
    members
}

fn hub_principal(member: &HubMember) -> Principal {
    Principal::hub(member.id.clone(), member.company.clone())
}

// ── Board ACL ───────────────────────────────────────────────────────────────

pub fn board_access(
    shared_dir: &Path,
    channel: &str,
    principal: &Principal,
    action: BoardAction,
) -> Decision {
    let data_dir = shared_dir.parent().unwrap_or(Path::new("."));
    board_access_at(shared_dir, channel, principal, action, data_dir)
}

pub fn board_access_at(
    shared_dir: &Path,
    channel: &str,
    principal: &Principal,
    action: BoardAction,
    data_dir: &Path,
) -> Decision {
    let (state, meta) = load_channel_meta_state(shared_dir, channel);
    if state == MetaState::Unreadable {
        return decision(false, "meta_unreadable");
    }
    if let Some(meta) = meta.as_ref()
        && meta.closed
    {
        if action == BoardAction::Read
            && matches!(
                principal.kind,
                PrincipalKind::Human | PrincipalKind::Operator
            )
        {
            return decision(true, "allowed");
        }
        return decision(false, "closed");
    }
    if !matches!(
        action,
        BoardAction::Read | BoardAction::Write | BoardAction::MentionTarget | BoardAction::Outbound
    ) {
        return decision(false, "action_not_allowed");
    }
    if matches!(
        principal.kind,
        PrincipalKind::Human | PrincipalKind::Operator
    ) {
        return decision(true, "allowed");
    }
    if principal.kind == PrincipalKind::Hub {
        return hub_board_access(
            shared_dir,
            channel,
            principal,
            action,
            meta.as_ref(),
            data_dir,
        );
    }
    if principal.kind == PrincipalKind::External {
        if action != BoardAction::Write {
            return decision(false, "action_not_allowed");
        }
        let Ok(config) = load_config(data_dir.join("config.json")) else {
            return decision(false, "not_mapped");
        };
        let mut mapped_boards: HashSet<String> = HashSet::new();
        for platform in ["slack", "discord"] {
            let cfg = match platform {
                "slack" => &config.external_messaging.slack,
                _ => &config.external_messaging.discord,
            };
            for value in cfg.board_mapping.values() {
                if !value.is_empty() {
                    mapped_boards.insert(value.clone());
                }
            }
        }
        let allowed = mapped_boards.contains(channel);
        return decision(allowed, if allowed { "allowed" } else { "not_mapped" });
    }
    if principal.kind != PrincipalKind::Anima {
        return decision(false, "action_not_allowed");
    }
    let members: Vec<String> = meta.as_ref().map(|m| m.members.clone()).unwrap_or_default();
    if !members.is_empty() {
        if !members.iter().any(|m| m == &principal.name) {
            return decision(false, "not_member");
        }
        let animas_dir = shared_dir.parent().unwrap_or(Path::new(".")).join("animas");
        let sorted: BTreeSet<&String> = members.iter().collect();
        for member in sorted {
            let (cross, fail_closed, _) =
                check_company_boundary(&principal.name, member, &animas_dir);
            if cross {
                return decision(
                    false,
                    if fail_closed {
                        "company_unreadable"
                    } else {
                        "cross_company"
                    },
                );
            }
        }
        return decision(true, "allowed");
    }
    let company = meta
        .as_ref()
        .map(|m| m.company.trim().to_string())
        .unwrap_or_default();
    if !company.is_empty() {
        if !principal.company_known {
            return decision(false, "company_unreadable");
        }
        if principal.company.is_none() {
            return decision(true, "allowed");
        }
        if principal.company.as_deref() == Some(company.as_str()) {
            return decision(true, "allowed");
        }
        return decision(false, "company_mismatch");
    }
    if !principal.company_known {
        return decision(false, "company_unreadable");
    }
    if principal.company.is_some() {
        return decision(false, "company_assigned_legacy");
    }
    decision(true, "allowed")
}

fn hub_board_access(
    shared_dir: &Path,
    channel: &str,
    principal: &Principal,
    action: BoardAction,
    meta: Option<&ChannelMeta>,
    data_dir: &Path,
) -> Decision {
    if !matches!(
        action,
        BoardAction::Read | BoardAction::Write | BoardAction::MentionTarget
    ) {
        return decision(false, "action_not_allowed");
    }
    let Ok(config) = load_config(data_dir.join("config.json")) else {
        return decision(false, "hub_unreadable");
    };
    let Some(hub) = hub_object(&config) else {
        return decision(false, "hub_disabled");
    };
    let enabled = hub
        .get("enabled")
        .map(|v| py_truthy(Some(v)))
        .unwrap_or(false);
    if !enabled {
        return decision(false, "hub_disabled");
    }
    let members = load_hub_members(shared_dir);
    let Some(member) = members.get(&principal.name) else {
        return decision(false, "not_enabled");
    };
    if !member.enabled {
        return decision(false, "not_enabled");
    }
    if principal.company.is_none() || principal.company.as_deref() != Some(member.company.as_str())
    {
        return decision(false, "company_mismatch");
    }
    let boards = hub_boards(&config);
    if !boards.iter().any(|b| b == channel) {
        return decision(false, "not_hub_board");
    }
    let board_company = meta.map(|m| m.company.trim()).unwrap_or("");
    if board_company.is_empty() || board_company != member.company {
        return decision(false, "company_mismatch");
    }
    decision(true, "allowed")
}

// ── Board reads / cursors ───────────────────────────────────────────────────

pub fn reads_path(shared_dir: &Path, channel: &str) -> PathBuf {
    shared_dir
        .join("reads")
        .join("board")
        .join(format!("{channel}.json"))
}

fn reads_lock_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{}.lock",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("")
    ))
}

fn empty_reads(stream: &str) -> Value {
    json!({"stream": stream, "readers": {}, "picked": {}})
}

fn sanitize_reads(payload: &Value, stream: &str) -> Value {
    let mut readers = Map::new();
    let mut picked = Map::new();
    if let Some(raw_readers) = payload.get("readers").and_then(Value::as_object) {
        for (reader, value) in raw_readers {
            if !reader.is_empty() && value.is_object() {
                let obj = value.as_object().unwrap();
                readers.insert(
                    reader.clone(),
                    json!({
                        "upto_id": pipeline_str_or_empty(obj.get("upto_id")),
                        "upto_ts": pipeline_str_or_empty(obj.get("upto_ts")),
                        "updated_at": pipeline_str_or_empty(obj.get("updated_at")),
                    }),
                );
            }
        }
    }
    if let Some(raw_picked) = payload.get("picked").and_then(Value::as_object) {
        for (reader, values) in raw_picked {
            if let Some(items) = values.as_array() {
                let list: Vec<Value> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| Value::String(s.to_string()))
                    .collect();
                picked.insert(reader.clone(), Value::Array(list));
            }
        }
    }
    json!({"stream": stream, "readers": readers, "picked": picked})
}

pub fn load_reads_at(path: &Path, stream: &str) -> Value {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return empty_reads(stream),
        Err(_) => return empty_reads(stream),
    };
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return empty_reads(stream);
    };
    if !payload.is_object() {
        return empty_reads(stream);
    }
    sanitize_reads(&payload, stream)
}

pub fn load_reads(shared_dir: &Path, channel: &str) -> Value {
    load_reads_at(
        &reads_path(shared_dir, channel),
        &format!("board/{channel}"),
    )
}

pub(crate) fn parse_ts_utc(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(&value.replace('Z', "+00:00")) {
        return Some(dt.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, format) {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }
    None
}

pub fn is_after_ts(candidate: &Value, reference: &Value) -> bool {
    let candidate_ts = pipeline_str_or_empty(Some(candidate));
    let reference_ts = pipeline_str_or_empty(Some(reference));
    if reference_ts.is_empty() {
        return !candidate_ts.is_empty();
    }
    if candidate_ts.is_empty() {
        return false;
    }
    match (parse_ts_utc(&candidate_ts), parse_ts_utc(&reference_ts)) {
        (Some(a), Some(b)) => a > b,
        _ => candidate_ts > reference_ts,
    }
}

pub fn read_board_entries(shared_dir: &Path, channel: &str) -> Vec<Value> {
    let path = shared_dir.join("channels").join(format!("{channel}.jsonl"));
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut entries = Vec::new();
    for line in trimmed.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.is_object() {
            entries.push(value);
        }
    }
    entries
}

pub fn entries_after_ts(entries: &[Value], upto_ts: &str) -> Vec<Value> {
    let reference = Value::String(upto_ts.to_string());
    entries
        .iter()
        .filter(|entry| is_after_ts(entry.get("ts").unwrap_or(&Value::Null), &reference))
        .cloned()
        .collect()
}

pub fn advance_upto_at(
    path: &Path,
    stream: &str,
    reader: &str,
    post_id: Option<&str>,
    post_ts: &str,
    now: DateTime<FixedOffset>,
) -> bool {
    let new_ts = post_ts.to_string();
    let new_id = post_id.unwrap_or("").to_string();
    if let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let Ok(_guard) = locked_path(&reads_lock_path(path), true, true, true, false) else {
        return false;
    };
    let mut payload = load_reads_at(path, stream);
    let current = payload
        .get("readers")
        .and_then(Value::as_object)
        .and_then(|r| r.get(reader))
        .cloned();
    let current_ts = current
        .as_ref()
        .and_then(Value::as_object)
        .map(|obj| pipeline_str_or_empty(obj.get("upto_ts")))
        .unwrap_or_default();
    if current.is_some() && !is_after_ts(&Value::String(new_ts.clone()), &Value::String(current_ts))
    {
        return false;
    }
    let entry = json!({
        "upto_id": new_id,
        "upto_ts": new_ts,
        "updated_at": format_iso(&now),
    });
    if let Some(readers) = payload.get_mut("readers").and_then(Value::as_object_mut) {
        readers.insert(reader.to_string(), entry);
    }
    atomic_write_json_opts(
        path,
        &payload,
        &JsonWriteOptions {
            indent: Some(2),
            trailing_newline: true,
            sort_keys: false,
            mode: None,
            fsync_dir: false,
        },
    )
    .is_ok()
}

pub fn advance_upto(
    shared_dir: &Path,
    channel: &str,
    reader: &str,
    post_id: Option<&str>,
    post_ts: &str,
    now: DateTime<FixedOffset>,
) -> bool {
    advance_upto_hooked(shared_dir, channel, reader, post_id, post_ts, now, None)
}

pub fn advance_upto_hooked(
    shared_dir: &Path,
    channel: &str,
    reader: &str,
    post_id: Option<&str>,
    post_ts: &str,
    now: DateTime<FixedOffset>,
    hook: Option<&WsReadHook>,
) -> bool {
    let changed = advance_upto_at(
        &reads_path(shared_dir, channel),
        &format!("board/{channel}"),
        reader,
        post_id,
        post_ts,
        now,
    );
    if changed && let Some(hook) = hook {
        let mut payload = Map::new();
        payload.insert("channel".into(), Value::String(channel.to_string()));
        payload.insert("reader".into(), Value::String(reader.to_string()));
        payload.insert(
            "upto_id".into(),
            Value::String(post_id.unwrap_or("").to_string()),
        );
        payload.insert("upto_ts".into(), Value::String(post_ts.to_string()));
        payload.insert("picked_id".into(), Value::String(String::new()));
        hook(Value::Object(payload));
    }
    changed
}

pub fn add_picked(shared_dir: &Path, channel: &str, reader: &str, post_id: &str) -> bool {
    add_picked_hooked(shared_dir, channel, reader, post_id, None)
}

pub fn add_picked_hooked(
    shared_dir: &Path,
    channel: &str,
    reader: &str,
    post_id: &str,
    hook: Option<&WsReadHook>,
) -> bool {
    if post_id.is_empty() {
        return false;
    }
    let path = reads_path(shared_dir, channel);
    if let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let Ok(_guard) = locked_path(&reads_lock_path(&path), true, true, true, false) else {
        return false;
    };
    let mut payload = load_reads_at(&path, &format!("board/{channel}"));
    let picked_map = payload
        .get_mut("picked")
        .and_then(Value::as_object_mut)
        .expect("picked object");
    let entry = picked_map
        .entry(reader.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !entry.is_array() {
        *entry = Value::Array(Vec::new());
    }
    let list = entry.as_array_mut().unwrap();
    if list.iter().any(|v| v.as_str() == Some(post_id)) {
        return false;
    }
    list.push(Value::String(post_id.to_string()));
    if list.len() > MAX_PICKED {
        let start = list.len() - MAX_PICKED;
        let tail = list[start..].to_vec();
        *list = tail;
    }
    if atomic_write_json_opts(
        &path,
        &payload,
        &JsonWriteOptions {
            indent: Some(2),
            trailing_newline: true,
            sort_keys: false,
            mode: None,
            fsync_dir: false,
        },
    )
    .is_err()
    {
        return false;
    }
    if let Some(hook) = hook {
        let record = payload
            .get("readers")
            .and_then(Value::as_object)
            .and_then(|readers| readers.get(reader))
            .and_then(Value::as_object);
        let mut event = Map::new();
        event.insert("channel".into(), Value::String(channel.to_string()));
        event.insert("reader".into(), Value::String(reader.to_string()));
        event.insert(
            "upto_id".into(),
            Value::String(
                record
                    .and_then(|r| r.get("upto_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
        );
        event.insert(
            "upto_ts".into(),
            Value::String(
                record
                    .and_then(|r| r.get("upto_ts"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
        );
        event.insert("picked_id".into(), Value::String(post_id.to_string()));
        hook(Value::Object(event));
    }
    true
}

pub fn unread_summary(
    shared_dir: &Path,
    channel: &str,
    reader: &str,
    self_name: Option<&str>,
) -> (i64, i64) {
    let payload = load_reads(shared_dir, channel);
    let record = payload
        .get("readers")
        .and_then(Value::as_object)
        .and_then(|r| r.get(reader))
        .cloned();
    let has_record = record.as_ref().is_some_and(Value::is_object);
    let upto_ts = record
        .as_ref()
        .and_then(Value::as_object)
        .map(|obj| pipeline_str_or_empty(obj.get("upto_ts")))
        .unwrap_or_default();
    let picked: HashSet<String> = payload
        .get("picked")
        .and_then(Value::as_object)
        .and_then(|p| p.get(reader))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut unread = 0i64;
    let mut to_me = 0i64;
    for entry in read_board_entries(shared_dir, channel) {
        if has_record
            && !is_after_ts(
                entry.get("ts").unwrap_or(&Value::Null),
                &Value::String(upto_ts.clone()),
            )
        {
            continue;
        }
        if let Some(self_name) = self_name
            && entry.get("from").and_then(Value::as_str) == Some(self_name)
        {
            continue;
        }
        if let Some(id) = entry.get("id").and_then(Value::as_str)
            && picked.contains(id)
        {
            continue;
        }
        unread += 1;
        if let Some(self_name) = self_name
            && let Some(text) = entry.get("text").and_then(Value::as_str)
        {
            let known: HashSet<String> = HashSet::from([self_name.to_string()]);
            if !extract_mentions(text, &known).is_empty() {
                to_me += 1;
            }
        }
    }
    (unread, to_me)
}

/// v1 `Messenger.read_channel` (reverse scan, newest slice, chronological output).
pub fn read_channel(
    shared_dir: &Path,
    channel: &str,
    limit: usize,
    human_only: bool,
    source: &str,
    anima_name: &str,
    animas_dir: &Path,
) -> Result<Vec<Value>, String> {
    validate_name(channel, "channel name")?;
    let principal = if source == "human" {
        Principal::human("human")
    } else if source == "operator" {
        Principal::operator("operator")
    } else if animas_dir.join(anima_name).is_dir() {
        Principal::anima(anima_name, animas_dir)
    } else {
        Principal::operator("operator")
    };
    let access = board_access(shared_dir, channel, &principal, BoardAction::Read);
    if !access.allowed {
        return Ok(Vec::new());
    }
    let path = shared_dir.join("channels").join(format!("{channel}.jsonl"));
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(Vec::new());
    };
    let mut collected: Vec<Value> = Vec::new();
    for line in text.lines().rev() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !value.is_object() {
            continue;
        }
        if human_only && !is_human_board_entry(&value) {
            continue;
        }
        collected.push(value);
        if collected.len() >= limit {
            break;
        }
    }
    collected.reverse();
    Ok(collected)
}

fn is_human_board_entry(entry: &Value) -> bool {
    if let Some(kind) = entry.get("kind")
        && !kind.is_null()
    {
        return matches!(kind.as_str(), Some("human") | Some("external_user"));
    }
    if entry.get("kind").is_some() {
        // Python `"kind" in entry` is true even for null; membership check fails.
        return false;
    }
    entry.get("source").and_then(Value::as_str) == Some("human")
}

pub fn read_channel_mentions(
    shared_dir: &Path,
    channel: &str,
    limit: usize,
    to_me: &str,
    animas_dir: &Path,
) -> Result<Vec<Value>, String> {
    let entries = read_channel(shared_dir, channel, 1000, false, "anima", to_me, animas_dir)?;
    let known: HashSet<String> = HashSet::from([to_me.to_string()]);
    let mentions: Vec<Value> = entries
        .into_iter()
        .filter(|entry| {
            entry
                .get("text")
                .and_then(Value::as_str)
                .map(|text| extract_mentions(text, &known).iter().any(|m| m == to_me))
                .unwrap_or(false)
        })
        .collect();
    if limit == 0 {
        return Ok(mentions);
    }
    let start = mentions.len().saturating_sub(limit);
    Ok(mentions[start..].to_vec())
}

// ── Mention extraction / fan-out ────────────────────────────────────────────

pub fn extract_mentions(text: &str, known_names: &HashSet<String>) -> HashSet<String> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)@([a-z0-9_-]+)").expect("mention regex"));
    let canonical: HashMap<String, String> = known_names
        .iter()
        .map(|name| (name.to_lowercase(), name.clone()))
        .collect();
    let mut mentions = HashSet::new();
    for caps in re.captures_iter(text) {
        let token = caps
            .get(1)
            .map(|m| m.as_str().to_lowercase())
            .unwrap_or_default();
        if token == "all" {
            mentions.insert("all".to_string());
            continue;
        }
        let trimmed = token.trim_end_matches(['-', '_']);
        if let Some(name) = canonical.get(&token).or_else(|| canonical.get(trimmed)) {
            mentions.insert(name.clone());
        }
    }
    mentions
}

fn anima_names(animas_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(animas_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

fn read_enabled(anima_dir: &Path) -> (bool, &'static str) {
    let (readable, status) = read_status_checked(anima_dir);
    if !readable {
        return (false, "status_unreadable");
    }
    let enabled = status
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("enabled"))
        .is_some_and(|v| matches!(v, Value::Bool(true)));
    if !enabled {
        return (false, "disabled");
    }
    (true, "")
}

fn hub_settings(config: Option<&Config>) -> (String, i64) {
    let Some(config) = config else {
        return ("hub".to_string(), 4);
    };
    let Some(hub) = hub_object(config) else {
        return ("hub".to_string(), 4);
    };
    let board = hub
        .get("board")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("hub")
        .to_string();
    let max_round_trips = hub
        .get("max_round_trips")
        .and_then(Value::as_i64)
        .unwrap_or(4);
    (board, max_round_trips)
}

pub fn fanout_board_mentions(
    shared_dir: &Path,
    post: &BoardPost,
    runtime: &BoardRuntime,
    externals_only: bool,
) -> (Vec<String>, BTreeMap<String, String>) {
    let animas_dir = shared_dir.parent().unwrap_or(Path::new(".")).join("animas");
    let anima_names = anima_names(&animas_dir);
    let anima_set: HashSet<String> = anima_names.iter().cloned().collect();

    let config = load_config(runtime.data_dir.join("config.json")).ok();
    let (_hub_board, _max_round_trips) = hub_settings(config.as_ref());
    let hub_board_names: HashSet<String> = config
        .as_ref()
        .map(hub_boards)
        .unwrap_or_else(|| vec!["hub".to_string()])
        .into_iter()
        .collect();
    let on_hub_board = hub_board_names.contains(&post.channel);
    let hub_members: BTreeMap<String, HubMember> = if on_hub_board {
        load_hub_members(shared_dir)
            .into_iter()
            .filter(|(_, m)| m.enabled)
            .collect()
    } else {
        BTreeMap::new()
    };
    let mut known_names: HashSet<String> = anima_set.clone();
    known_names.extend(hub_members.keys().cloned());
    let mentions = extract_mentions(&post.text, &known_names);
    if mentions.is_empty() {
        return (Vec::new(), BTreeMap::new());
    }
    if on_hub_board && mentions.contains("all") && post.principal.kind == PrincipalKind::Hub {
        return (Vec::new(), BTreeMap::new());
    }
    let mut targets: BTreeSet<String> = BTreeSet::new();
    if externals_only {
        if !on_hub_board {
            return (Vec::new(), BTreeMap::new());
        }
        for target in hub_members.keys() {
            if mentions.contains(target) && target != "all" {
                targets.insert(target.clone());
            }
        }
    } else if mentions.contains("all") {
        targets.extend(anima_names.iter().cloned());
        if on_hub_board && post.principal.kind == PrincipalKind::Anima {
            for target in hub_members.keys() {
                if mentions.contains(target) && target != "all" {
                    targets.insert(target.clone());
                }
            }
        }
    } else {
        for mention in &mentions {
            if mention != "all" {
                targets.insert(mention.clone());
            }
        }
    }
    if on_hub_board || post.principal.kind == PrincipalKind::Anima {
        targets.remove(&post.from_person);
    }
    if targets.is_empty() {
        return (Vec::new(), BTreeMap::new());
    }

    let notified = Vec::new();
    let mut not_notified: BTreeMap<String, String> = BTreeMap::new();
    let fanout_content = format!(
        "[board_reply:channel={},from={}]\n{}",
        post.channel,
        post.from_person,
        assets::t(
            "handler.board_mention_content",
            &[
                ("from_name", post.from_person.as_str()),
                ("channel", post.channel.as_str()),
                ("text", post.text.as_str()),
            ],
        )
    );
    let msg_now = runtime.now;
    let messenger =
        match Messenger::with_clock(shared_dir, post.from_person.clone(), move || msg_now) {
            Ok(m) => m,
            Err(_) => {
                for target in targets {
                    not_notified.insert(target, "delivery_failed".to_string());
                }
                return (notified, not_notified);
            }
        };
    let mut notified = notified;
    for target in targets {
        if anima_set.contains(&target) {
            let target_dir = animas_dir.join(&target);
            let (enabled, reason) = read_enabled(&target_dir);
            if !enabled {
                not_notified.insert(target, reason.to_string());
                continue;
            }
            let target_principal = Principal::anima(&target, &animas_dir);
            let access = board_access_at(
                shared_dir,
                &post.channel,
                &target_principal,
                BoardAction::MentionTarget,
                &runtime.data_dir,
            );
            if !access.allowed {
                let mut reason = access.reason.clone();
                if post.principal.kind == PrincipalKind::Hub
                    && (reason == "company_mismatch" || reason == "company_assigned_legacy")
                {
                    reason = "cross_company".to_string();
                }
                not_notified.insert(target, reason);
                continue;
            }
            if post.principal.kind == PrincipalKind::Hub {
                let (readable, target_company) = read_anima_company_checked(&target_dir);
                if !readable {
                    not_notified.insert(target, "company_unreadable".to_string());
                    continue;
                }
                if target_company != post.principal.company {
                    not_notified.insert(target, "cross_company".to_string());
                    continue;
                }
            } else if post.principal.kind == PrincipalKind::Anima {
                let (cross, fail_closed, _) =
                    check_company_boundary(&post.from_person, &target, &animas_dir);
                if cross {
                    not_notified.insert(
                        target,
                        if fail_closed {
                            "company_unreadable"
                        } else {
                            "cross_company"
                        }
                        .to_string(),
                    );
                    continue;
                }
            }
            let mut meta = Map::new();
            meta.insert("board_channel".into(), Value::String(post.channel.clone()));
            meta.insert("board_post_id".into(), Value::String(post.id.clone()));
            let opts = SendOptions {
                msg_type: "board_mention".to_string(),
                skip_logging: true,
                meta,
                source: post.source.clone(),
                from_person: Some(post.from_person.clone()),
                ..Default::default()
            };
            match messenger.send_with(&target, &fanout_content, opts) {
                Ok(_) => notified.push(target),
                Err(_) => {
                    not_notified.insert(target, "delivery_failed".to_string());
                }
            }
            continue;
        }
        let Some(member) = hub_members.get(&target) else {
            continue;
        };
        let principal = hub_principal(member);
        let access = board_access_at(
            shared_dir,
            &post.channel,
            &principal,
            BoardAction::MentionTarget,
            &runtime.data_dir,
        );
        if !access.allowed {
            not_notified.insert(target, access.reason);
            continue;
        }
        let route_type = member
            .message_route
            .as_ref()
            .and_then(|r| r.get("type"))
            .and_then(Value::as_str);
        match route_type {
            Some("poll") => {
                not_notified.insert(target, "polls".to_string());
            }
            Some("webhook") => {
                // Hub webhook wakes are asynchronous in v1; the golden cases cover
                // deterministic local fan-out. Leave delivery to the wake worker.
            }
            _ => {
                not_notified.insert(target, "bad_route".to_string());
            }
        }
    }
    (notified, not_notified)
}

// ── Deliveries ──────────────────────────────────────────────────────────────

pub fn deliveries_path(shared_dir: &Path, channel: &str) -> PathBuf {
    shared_dir
        .join("board_deliveries")
        .join(format!("{channel}.jsonl"))
}

pub fn append_delivery(
    shared_dir: &Path,
    channel: &str,
    post_id: &str,
    ts: &str,
    notified: &[String],
    not_notified: &BTreeMap<String, String>,
) {
    let record = json!({
        "post_id": post_id,
        "ts": ts,
        "notified": notified,
        "not_notified": not_notified,
    });
    let _ = append_jsonl_locked(
        &deliveries_path(shared_dir, channel),
        Some(&record),
        None,
        false,
        false,
    );
}

pub fn load_deliveries(shared_dir: &Path, channel: &str) -> HashMap<String, Value> {
    let path = deliveries_path(shared_dir, channel);
    let Ok(text) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut deliveries: HashMap<String, Value> = HashMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = record.as_object() else {
            continue;
        };
        let Some(post_id) = obj
            .get("post_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !deliveries.contains_key(post_id) {
            deliveries.insert(post_id.to_string(), record);
            continue;
        }
        let existing = deliveries.get_mut(post_id).unwrap();
        let existing_obj = existing.as_object_mut().unwrap();
        let mut merged_notified: Vec<Value> = existing_obj
            .get("notified")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(items) = obj.get("notified").and_then(Value::as_array) {
            for name in items {
                if !merged_notified.iter().any(|n| n == name) {
                    merged_notified.push(name.clone());
                }
            }
        }
        let mut merged_failed: Map<String, Value> = existing_obj
            .get("not_notified")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(failed) = obj.get("not_notified").and_then(Value::as_object) {
            for (k, v) in failed {
                merged_failed.insert(k.clone(), v.clone());
            }
        }
        for name in &merged_notified {
            if let Some(name) = name.as_str() {
                merged_failed.remove(name);
            }
        }
        existing_obj.insert("notified".into(), Value::Array(merged_notified));
        existing_obj.insert("not_notified".into(), Value::Object(merged_failed));
    }
    deliveries
}

pub fn attach_deliveries(shared_dir: &Path, channel: &str, messages: &mut [Value]) {
    if messages.is_empty() {
        return;
    }
    let deliveries = load_deliveries(shared_dir, channel);
    for message in messages {
        let Some(id) = message.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(delivery) = deliveries.get(id)
            && let Some(obj) = message.as_object_mut()
        {
            let notified = delivery
                .get("notified")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let not_notified = delivery
                .get("not_notified")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            let mut delivery_obj = Map::new();
            delivery_obj.insert("notified".into(), notified);
            delivery_obj.insert("not_notified".into(), not_notified);
            obj.insert("delivery".into(), Value::Object(delivery_obj));
        }
    }
}

// ── Posting ─────────────────────────────────────────────────────────────────

pub type WsPostHook = Arc<dyn Fn(&BoardPost, &PostResult) -> String + Send + Sync>;
pub type WsReadHook = Arc<dyn Fn(Value) + Send + Sync>;

#[derive(Clone)]
pub struct BoardRuntime {
    pub data_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub now: DateTime<FixedOffset>,
    pub ws_post_hook: Option<WsPostHook>,
    pub ws_read_hook: Option<WsReadHook>,
}

impl std::fmt::Debug for BoardRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoardRuntime")
            .field("data_dir", &self.data_dir)
            .field("env", &self.env)
            .field("now", &self.now)
            .field("ws_post_hook", &self.ws_post_hook.is_some())
            .field("ws_read_hook", &self.ws_read_hook.is_some())
            .finish()
    }
}

impl BoardRuntime {
    pub fn new(
        data_dir: impl Into<PathBuf>,
        env: BTreeMap<String, String>,
        now: DateTime<FixedOffset>,
    ) -> Self {
        Self {
            data_dir: data_dir.into(),
            env,
            now,
            ws_post_hook: None,
            ws_read_hook: None,
        }
    }

    pub fn with_events(mut self, events: crate::web_events::EventHub) -> Self {
        let post_events = events.clone();
        self.ws_post_hook = Some(Arc::new(
            move |post: &BoardPost, result: &PostResult| -> String {
                let mut event = Map::new();
                event.insert("channel".into(), Value::String(post.channel.clone()));
                event.insert("from".into(), Value::String(post.from_person.clone()));
                event.insert("text".into(), Value::String(post.text.clone()));
                event.insert("source".into(), Value::String(post.source.clone()));
                event.insert("ts".into(), Value::String(post.ts.clone()));
                event.insert("id".into(), Value::String(post.id.clone()));
                event.insert("kind".into(), Value::String(post.kind.clone()));
                if let Some(reply_to) = &post.reply_to {
                    event.insert("reply_to".into(), Value::String(reply_to.clone()));
                }
                if !result.notified.is_empty() || !result.not_notified.is_empty() {
                    event.insert("notified".into(), json!(result.notified));
                    event.insert("not_notified".into(), json!(result.not_notified));
                }
                post_events.emit("board.post", Value::Object(event));
                "sent".to_string()
            },
        ));
        let read_events = events;
        self.ws_read_hook = Some(Arc::new(move |payload: Value| {
            read_events.emit("board.read", payload);
        }));
        self
    }

    pub fn shared_dir(&self) -> PathBuf {
        self.data_dir.join("shared")
    }
}

#[derive(Clone, Debug, Default)]
pub struct PostOptions {
    pub request_id: Option<String>,
    pub origin: String,
    pub notify: bool,
    pub reply_to: Option<String>,
    pub trigger: Option<Value>,
    pub post_id: Option<String>,
}

impl PostOptions {
    pub fn new(origin: impl Into<String>, notify: bool) -> Self {
        Self {
            origin: origin.into(),
            notify,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug)]
pub struct BoardPost {
    pub channel: String,
    pub ts: String,
    pub from_person: String,
    pub text: String,
    pub source: String,
    pub id: String,
    pub kind: String,
    pub origin: String,
    pub principal: Principal,
    pub reply_to: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PostResult {
    pub committed: bool,
    pub duplicate: bool,
    pub id: Option<String>,
    pub error: Option<String>,
    pub notified: Vec<String>,
    pub not_notified: BTreeMap<String, String>,
    pub hooks: BTreeMap<String, String>,
}

impl PostResult {
    /// v1 `PostResult.to_dict()` with exact field ordering.
    pub fn to_value(&self) -> Value {
        json!({
            "committed": self.committed,
            "duplicate": self.duplicate,
            "id": self.id,
            "error": self.error,
            "notified": self.notified,
            "not_notified": self.not_notified,
            "hooks": self.hooks,
        })
    }
}

pub fn reply_metadata_for_post(
    channel: &str,
    triggers: &[Value],
) -> (Option<String>, Option<Value>) {
    let items: Vec<&Value> = triggers
        .iter()
        .filter(|trigger| {
            trigger
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
        })
        .collect();
    if items.is_empty() {
        return (None, None);
    }
    let mut reply_to = None;
    for trigger in items.iter().rev() {
        if trigger.get("type").and_then(Value::as_str) == Some("board_mention")
            && trigger.get("board_channel").and_then(Value::as_str) == Some(channel)
            && let Some(board_post_id) = trigger
                .get("board_post_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            reply_to = Some(board_post_id.to_string());
            break;
        }
    }
    let last = items[items.len() - 1];
    let trigger_meta = if last.get("type").and_then(Value::as_str) == Some("board_mention") {
        last.get("board_post_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| json!({"type": "board_mention", "id": id}))
    } else {
        last.get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| json!({"type": "message", "id": id}))
    };
    (reply_to, trigger_meta)
}

fn tail_jsonl_records(path: &Path, limit: usize) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(limit);
    let mut records = Vec::new();
    for line in &lines[start..] {
        if let Ok(record) = serde_json::from_str::<Value>(line)
            && record.is_object()
        {
            records.push(record);
        }
    }
    records
}

/// v1 `uuid.uuid4().hex[:16]`: 16 lowercase hex characters.
pub fn generate_post_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

pub fn post_to_board_in_shared_dir(
    shared_dir: &Path,
    channel: &str,
    text: &str,
    principal: &Principal,
    runtime: &BoardRuntime,
    options: &PostOptions,
) -> PostResult {
    if validate_channel_name(channel).is_err() {
        return PostResult {
            error: Some("invalid_name".to_string()),
            ..Default::default()
        };
    }
    let channels_dir = shared_dir.join("channels");
    let filepath = channels_dir.join(format!("{channel}.jsonl"));
    let meta_path = channels_dir.join(format!("{channel}.meta.json"));
    if !filepath.exists() && !meta_path.exists() {
        return PostResult {
            error: Some("not_found".to_string()),
            ..Default::default()
        };
    }
    let ts = format_iso(&runtime.now);
    let post_id = options
        .post_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(generate_post_id);
    let source = principal.source_for(&options.origin).to_string();
    let kind = principal.channel_kind();
    let mut record = Map::new();
    record.insert("ts".into(), Value::String(ts.clone()));
    record.insert("from".into(), Value::String(principal.name.clone()));
    record.insert("text".into(), Value::String(text.to_string()));
    record.insert("source".into(), Value::String(source.clone()));
    record.insert("id".into(), Value::String(post_id.clone()));
    record.insert("kind".into(), Value::String(kind.clone()));
    if let Some(request_id) = options.request_id.as_deref() {
        record.insert("request_id".into(), Value::String(request_id.to_string()));
    }
    if let Some(reply_to) = options.reply_to.as_deref() {
        record.insert("reply_to".into(), Value::String(reply_to.to_string()));
    }
    if let Some(trigger) = options.trigger.as_ref() {
        record.insert("trigger".into(), trigger.clone());
    }
    let record_value = Value::Object(record);

    if fs::create_dir_all(&channels_dir).is_err() {
        return PostResult {
            error: Some("write_failed".to_string()),
            ..Default::default()
        };
    }
    let lock_path = filepath.with_file_name(format!(
        "{}.lock",
        filepath.file_name().and_then(|n| n.to_str()).unwrap_or("")
    ));
    let lock_result = (|| -> Result<Option<PostResult>, std::io::Error> {
        let _guard = locked_path(&lock_path, true, true, true, false)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        if !filepath.exists() && !meta_path.exists() {
            return Ok(Some(PostResult {
                error: Some("not_found".to_string()),
                ..Default::default()
            }));
        }
        let decision = board_access_at(
            shared_dir,
            channel,
            principal,
            BoardAction::Write,
            &runtime.data_dir,
        );
        if !decision.allowed {
            return Ok(Some(PostResult {
                error: Some(format!("denied:{}", decision.reason)),
                ..Default::default()
            }));
        }
        if let Some(request_id) = options.request_id.as_deref() {
            for previous in tail_jsonl_records(&filepath, 200).iter().rev() {
                if previous.get("request_id").and_then(Value::as_str) == Some(request_id) {
                    let id = previous
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    return Ok(Some(PostResult {
                        duplicate: true,
                        id,
                        ..Default::default()
                    }));
                }
            }
        }
        append_jsonl_locked(&filepath, Some(&record_value), None, false, true)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(None)
    })();
    match lock_result {
        Ok(Some(result)) => return result,
        Err(_) => {
            return PostResult {
                error: Some("write_failed".to_string()),
                ..Default::default()
            };
        }
        Ok(None) => {}
    }

    let mut result = PostResult {
        committed: true,
        id: Some(post_id.clone()),
        ..Default::default()
    };
    let post = BoardPost {
        channel: channel.to_string(),
        ts: ts.clone(),
        from_person: principal.name.clone(),
        text: text.to_string(),
        source: source.clone(),
        id: post_id.clone(),
        kind,
        origin: options.origin.clone(),
        principal: principal.clone(),
        reply_to: options.reply_to.clone(),
    };

    if options.notify {
        let (notified, not_notified) = fanout_board_mentions(shared_dir, &post, runtime, false);
        result.notified = notified;
        result.not_notified = not_notified;
    } else if principal.kind == PrincipalKind::Anima && options.origin != "mirror" {
        let config = load_config(runtime.data_dir.join("config.json")).ok();
        let is_hub = config
            .as_ref()
            .map(|c| hub_boards(c).iter().any(|b| b == channel))
            .unwrap_or_else(|| channel == "hub");
        if is_hub {
            let (notified, not_notified) = fanout_board_mentions(shared_dir, &post, runtime, true);
            result.notified = notified;
            result.not_notified = not_notified;
        }
    }

    if !result.notified.is_empty() || !result.not_notified.is_empty() {
        append_delivery(
            shared_dir,
            channel,
            &post_id,
            &ts,
            &result.notified,
            &result.not_notified,
        );
    }

    if principal.kind == PrincipalKind::Anima {
        let anima_dir = shared_dir
            .parent()
            .unwrap_or(Path::new("."))
            .join("animas")
            .join(&principal.name);
        if anima_dir.is_dir() {
            let logger_now = runtime.now;
            let logger = ActivityLogger::with_clock(&anima_dir, move || logger_now);
            let content: String = text.chars().take(200).collect();
            let summary_text: String = text.chars().take(80).collect();
            let _ = logger.log(
                "channel_post",
                ActivityFields {
                    content,
                    channel: channel.to_string(),
                    summary: format!("#{channel}: {summary_text}"),
                    ..Default::default()
                },
            );
        }
    }

    result.hooks = run_post_hooks(shared_dir, &post, &result, runtime);
    result
}

pub fn post_to_board(
    runtime: &BoardRuntime,
    channel: &str,
    text: &str,
    principal: &Principal,
    options: &PostOptions,
) -> PostResult {
    post_to_board_in_shared_dir(
        &runtime.shared_dir(),
        channel,
        text,
        principal,
        runtime,
        options,
    )
}

// ── Outbound Slack sync ─────────────────────────────────────────────────────

pub fn board_slack_outbound_enabled(config: &Config, board_name: &str) -> bool {
    let slack = &config.external_messaging.slack;
    if !slack.enabled {
        return false;
    }
    if !slack.board_outbound_sync.is_empty() {
        if !slack.board_outbound_sync.iter().any(|b| b == board_name) {
            return false;
        }
    } else if !slack.board_outbound_sync_all {
        return false;
    }
    slack.board_mapping.values().any(|b| b == board_name)
}

fn sync_board_post(
    runtime: &BoardRuntime,
    config: &Config,
    board_name: &str,
    text: &str,
    from_person: &str,
    source: &str,
) -> &'static str {
    if source == "slack" || source == "discord" {
        return "skipped";
    }
    let slack_cfg = &config.external_messaging.slack;
    if !board_slack_outbound_enabled(config, board_name) {
        return "skipped";
    }
    let mut channel_id = None;
    for (ch_id, bname) in &slack_cfg.board_mapping {
        if bname == board_name {
            channel_id = Some(ch_id.clone());
            break;
        }
    }
    let Some(channel_id) = channel_id else {
        return "skipped";
    };
    if channel_id.is_empty() {
        return "skipped";
    }
    let token = resolve_per_anima_token("slack", from_person, &runtime.data_dir, &runtime.env)
        .or_else(|| {
            resolve_env_style_credential(&runtime.data_dir, "SLACK_BOT_TOKEN", &runtime.env)
        });
    let Some(token) = token else {
        return "failed";
    };
    let slack_text: String = md_to_slack_mrkdwn(text)
        .chars()
        .take(MAX_SLACK_TEXT)
        .collect();
    let icon_url = resolve_anima_icon_url(&runtime.data_dir, config, &runtime.env, from_person)
        .unwrap_or_default();
    let mut payload = Map::new();
    payload.insert("channel".into(), Value::String(channel_id));
    payload.insert("text".into(), Value::String(slack_text));
    payload.insert("username".into(), Value::String(from_person.to_string()));
    if !icon_url.is_empty() {
        payload.insert("icon_url".into(), Value::String(icon_url));
    }
    let endpoints = ExternalEndpoints::from_env(&runtime.env);
    let authorization = format!("Bearer {token}");
    let response = match http_post_json(
        &endpoints.slack_post_url(),
        &[("Authorization", authorization.as_str())],
        &Value::Object(payload),
    ) {
        Ok(response) => response,
        Err(_) => return "failed",
    };
    if !(200..300).contains(&response.status) {
        return "failed";
    }
    let Ok(data) = serde_json::from_str::<Value>(&response.body) else {
        return "failed";
    };
    if data.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        "sent"
    } else {
        "failed"
    }
}

fn run_post_hooks(
    shared_dir: &Path,
    post: &BoardPost,
    result: &PostResult,
    runtime: &BoardRuntime,
) -> BTreeMap<String, String> {
    let mut hooks = BTreeMap::new();
    if let Some(hook) = &runtime.ws_post_hook {
        hooks.insert("ws_event".to_string(), hook(post, result));
    }
    // v1 registers the Slack hook only when Slack is enabled at server startup.
    let enabled = load_config(runtime.data_dir.join("config.json"))
        .map(|config| config.external_messaging.slack.enabled)
        .unwrap_or(false);
    if !enabled {
        return hooks;
    }
    let status = slack_outbound_hook(shared_dir, post, runtime);
    hooks.insert("slack_outbound".to_string(), status.to_string());
    hooks
}

fn slack_outbound_hook(
    shared_dir: &Path,
    post: &BoardPost,
    runtime: &BoardRuntime,
) -> &'static str {
    if post.source == "slack" || post.source == "discord" || post.origin == "mirror" {
        return "skipped";
    }
    if env_value(&runtime.env, "ANIMAWORKS_DISABLE_EXTERNAL_SYNC").as_deref() == Some("1") {
        return "skipped";
    }
    let decision = board_access_at(
        shared_dir,
        &post.channel,
        &post.principal,
        BoardAction::Outbound,
        &runtime.data_dir,
    );
    if !decision.allowed {
        return "skipped";
    }
    let (state, meta) = load_channel_meta_state(shared_dir, &post.channel);
    if state == MetaState::Unreadable {
        return "skipped";
    }
    let Ok(config) = load_config(runtime.data_dir.join("config.json")) else {
        return "failed";
    };
    let slack_cfg = &config.external_messaging.slack;
    if let Some(meta) = meta.as_ref()
        && !meta.members.is_empty()
        && !slack_cfg
            .board_outbound_sync
            .iter()
            .any(|b| b == &post.channel)
    {
        return "skipped";
    }
    sync_board_post(
        runtime,
        &config,
        &post.channel,
        &post.text,
        &post.from_person,
        &post.source,
    )
}

// ── DM history ──────────────────────────────────────────────────────────────

fn py_repr_string(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Query filters for [`read_dm_history`].
pub struct DmHistoryQuery<'a> {
    pub limit: i64,
    pub direction: &'a str,
    pub hours: Option<i64>,
    pub keyword: Option<&'a str>,
}

pub fn read_dm_history(
    shared_dir: &Path,
    anima_name: &str,
    peer: &str,
    query: &DmHistoryQuery<'_>,
    now: DateTime<FixedOffset>,
) -> Result<Vec<Value>, String> {
    let DmHistoryQuery {
        limit,
        direction,
        hours,
        keyword,
    } = *query;
    validate_name(peer, "peer name")?;
    let direction = match direction {
        "sent" | "received" | "both" => direction,
        _ => "both",
    };
    let types_filter: Vec<String> = match direction {
        "sent" => vec!["message_sent".to_string()],
        "received" => vec!["message_received".to_string()],
        _ => vec!["message_sent".to_string(), "message_received".to_string()],
    };
    let scan_days;
    let multiplier;
    if let Some(hours) = hours.filter(|h| *h > 0) {
        scan_days = std::cmp::max(1, (hours / 24) + 1);
        multiplier = 10;
    } else {
        scan_days = 30;
        multiplier = 4;
    }
    let mut entries: Vec<Value> = Vec::new();
    let anima_dir = shared_dir
        .parent()
        .unwrap_or(Path::new("."))
        .join("animas")
        .join(anima_name);
    if anima_dir.exists() {
        let logger_now = now;
        let activity = ActivityLogger::with_clock(&anima_dir, move || logger_now);
        let recent = activity.recent(
            scan_days,
            limit.saturating_mul(multiplier),
            Some(&types_filter),
            Some(peer),
        );
        for e in recent {
            if e.r#type == "message_received"
                && e.meta.get("from_type").and_then(Value::as_str) != Some("anima")
            {
                continue;
            }
            let from = if e.from_person.is_empty() {
                anima_name.to_string()
            } else {
                e.from_person.clone()
            };
            let to = if e.to_person.is_empty() {
                peer.to_string()
            } else {
                e.to_person.clone()
            };
            entries.push(json!({
                "ts": e.ts,
                "from": from,
                "to": to,
                "text": e.content,
                "source": "activity_log",
            }));
        }
    }
    if let Some(hours) = hours.filter(|h| *h > 0) {
        let cutoff = now - chrono::Duration::hours(hours);
        entries.retain(|e| {
            let Some(ts) = e.get("ts").and_then(Value::as_str) else {
                return false;
            };
            let Some(parsed) = parse_iso_aware(ts) else {
                return false;
            };
            parsed >= cutoff
        });
    }
    if let Some(keyword) = keyword.filter(|k| !k.is_empty()) {
        entries.retain(|e| {
            e.get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(keyword))
        });
    }
    entries.sort_by(|a, b| {
        let at = a.get("ts").and_then(Value::as_str).unwrap_or("");
        let bt = b.get("ts").and_then(Value::as_str).unwrap_or("");
        at.cmp(bt)
    });
    if limit > 0 && entries.len() as i64 > limit {
        let keep = limit as usize;
        let start = entries.len() - keep;
        entries = entries[start..].to_vec();
    }
    Ok(entries)
}
