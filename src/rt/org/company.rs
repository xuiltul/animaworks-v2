use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Utc};
use serde_json::{Map, Value};
use yaml_rust2::parser::{Event, EventReceiver, Parser};
use yaml_rust2::scanner::{ScanError, TScalarStyle};

use crate::rt::assets;
use crate::rt::board::view as board_view;
use crate::rt::prompt::readers::read_anima_company;
use crate::rt::settings_store;
use crate::rt::state::python_json_error;

const COMPANY_DIRECTORIES: [&str; 4] = ["knowledge", "skills", "shared", "credentials"];
const ADOPT_DESTINATIONS: [&str; 5] = [".", "credentials", "knowledge", "shared", "skills"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanyError {
    message: String,
    unexpected: bool,
}

impl CompanyError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unexpected: false,
        }
    }

    fn unexpected(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unexpected: true,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_unexpected(&self) -> bool {
        self.unexpected
    }
}

impl fmt::Display for CompanyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CompanyError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitExecutionError {
    pub completed_lines: Vec<String>,
    message: String,
}

impl SplitExecutionError {
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SplitExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SplitExecutionError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitError {
    Company(CompanyError),
    Split(SplitExecutionError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptPlan {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub relative_source: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptResult {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub backup_path: PathBuf,
    pub symlink_created: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SplitAdopt {
    path: String,
    dest: Option<String>,
    symlink: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SplitCompany {
    name: String,
    display_name: Option<String>,
    members: Vec<String>,
    adopt: Vec<SplitAdopt>,
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(current) => current.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_path(path: &Path) -> PathBuf {
    let absolute = lexical_absolute(path);
    let mut existing = absolute.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(&existing) {
            let mut out = canonical;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        let parent = existing.parent().map(Path::to_path_buf);
        let name = existing.file_name().map(|value| value.to_os_string());
        match (parent, name) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return absolute,
        }
    }
}

fn expanduser(value: &str) -> PathBuf {
    if value == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(value));
    }
    if let Some(rest) = value.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(value)
}

fn validate_company_name_value(value: Option<&Value>) -> Result<String, CompanyError> {
    let text = match value {
        Some(Value::String(text)) => Some(text.as_str()),
        _ => None,
    };
    let valid = text.is_some_and(|name| {
        let mut chars = name.chars();
        match chars.next() {
            Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => chars
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-'),
            _ => false,
        }
    });
    if let Some(name) = text
        && valid
    {
        return Ok(name.to_string());
    }
    let rendered = match value {
        Some(Value::String(name)) => crate::web_channels::py_repr(name),
        Some(other) => board_view::py_repr(other),
        None => "None".to_string(),
    };
    Err(CompanyError::new(format!(
        "Invalid company name: {rendered}"
    )))
}

fn validate_company_name(name: &str) -> Result<(), CompanyError> {
    validate_company_name_value(Some(&Value::String(name.to_string()))).map(|_| ())
}

fn company_dir(company_name: &str, data_dir: &Path) -> Option<PathBuf> {
    if validate_company_name(company_name).is_err() {
        return None;
    }
    let companies_dir = resolve_path(&data_dir.join("companies"));
    let candidate = resolve_path(&companies_dir.join(company_name));
    if candidate.parent() == Some(companies_dir.as_path()) {
        Some(candidate)
    } else {
        None
    }
}

fn managed_company_dir(name: &str, data_dir: &Path) -> Result<PathBuf, CompanyError> {
    validate_company_name(name)?;
    let companies_root = data_dir.join("companies");
    let lexical_directory = companies_root.join(name);
    if is_symlink(&companies_root) || is_symlink(&lexical_directory) {
        return Err(CompanyError::new(format!(
            "Company management path cannot be a symlink: {}",
            lexical_directory.display()
        )));
    }
    company_dir(name, data_dir)
        .ok_or_else(|| CompanyError::new(format!("Unsafe company path: {name}")))
}

fn read_json_object(path: &Path, missing_ok: bool) -> Result<Map<String, Value>, CompanyError> {
    if missing_ok && !path.exists() {
        return Ok(Map::new());
    }
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            if error.raw_os_error() == Some(2) {
                return Err(CompanyError::new(format!(
                    "File not found: {}",
                    path.display()
                )));
            }
            let detail = settings_store::python_os_error(&error, path);
            return Err(CompanyError::new(format!(
                "Failed to read JSON object {}: {detail}",
                path.display()
            )));
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            let detail = python_json_error(&error, &text);
            return Err(CompanyError::new(format!(
                "Failed to read JSON object {}: {detail}",
                path.display()
            )));
        }
    };
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(CompanyError::new(format!(
            "Expected a JSON object: {}",
            path.display()
        ))),
    }
}

fn company_is_complete(directory: &Path) -> bool {
    let config_path = directory.join("company.json");
    if !config_path.is_file() || !directory.join("vision.md").is_file() {
        return false;
    }
    for child in COMPANY_DIRECTORIES {
        if !directory.join(child).is_dir() {
            return false;
        }
    }
    let Ok(text) = fs::read_to_string(&config_path) else {
        return false;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    ["name", "display_name", "created_at"]
        .iter()
        .all(|key| map.contains_key(*key))
}

fn isoformat_utc(now: &DateTime<FixedOffset>) -> String {
    let utc = now.with_timezone(&Utc);
    let base = utc.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = utc.timestamp_subsec_micros();
    if micros == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{micros:06}+00:00")
    }
}

fn backup_timestamp(now: &DateTime<FixedOffset>) -> String {
    let utc = now.with_timezone(&Utc);
    let micros = utc.timestamp_subsec_micros();
    format!("{}{micros:06}Z", utc.format("%Y%m%dT%H%M%S"))
}

fn write_error(path: &Path, error: &io::Error) -> String {
    format!(
        "Failed to write {}: {}",
        path.display(),
        settings_store::python_os_error(error, path)
    )
}

pub fn create_company(
    name: &str,
    display_name: Option<&str>,
    data_dir: &Path,
    now: &DateTime<FixedOffset>,
) -> Result<bool, CompanyError> {
    let root = resolve_path(data_dir);
    let directory = managed_company_dir(name, &root)?;
    if directory.exists() && !directory.is_dir() {
        return Err(CompanyError::new(format!(
            "Company path is not a directory: {}",
            directory.display()
        )));
    }

    let mut changed = false;
    if !directory.exists() {
        fs::create_dir_all(&directory).map_err(|error| {
            CompanyError::unexpected(settings_store::python_os_error(&error, &directory))
        })?;
        changed = true;
    }

    let config_path = directory.join("company.json");
    let mut config = if config_path.exists() {
        read_json_object(&config_path, false)?
    } else {
        Map::new()
    };
    let effective_display_name = match display_name {
        Some(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => name.to_string(),
    };
    let additions = [
        ("name", Value::String(name.to_string())),
        ("display_name", Value::String(effective_display_name)),
        ("created_at", Value::String(isoformat_utc(now))),
    ];
    let has_missing = additions.iter().any(|(key, _)| !config.contains_key(*key));
    if has_missing {
        for (key, value) in additions {
            if !config.contains_key(key) {
                config.insert(key.to_string(), value);
            }
        }
        let config_value = Value::Object(config.clone());
        if let Err(error) = crate::rt::state::atomic_write_json(&config_path, &config_value) {
            return Err(CompanyError::new(match error.downcast_ref::<io::Error>() {
                Some(io_error) => write_error(&config_path, io_error),
                None => format!("Failed to write {}: {error}", config_path.display()),
            }));
        }
        changed = true;
    }

    let vision_path = directory.join("vision.md");
    if !vision_path.exists() {
        let configured_display = config.get("display_name");
        let vision_display = match configured_display {
            Some(Value::String(text)) if !text.is_empty() => text.as_str(),
            _ => name,
        };
        let placeholder = assets::t(
            "company.vision_placeholder",
            &[("display_name", vision_display)],
        );
        let text = format!("{placeholder}\n");
        if let Err(error) = fs::write(&vision_path, text) {
            return Err(CompanyError::new(write_error(&vision_path, &error)));
        }
        changed = true;
    }

    for child in COMPANY_DIRECTORIES {
        let child_path = directory.join(child);
        if child_path.exists() && !child_path.is_dir() {
            return Err(CompanyError::new(format!(
                "Company skeleton path is not a directory: {}",
                child_path.display()
            )));
        }
        if !child_path.exists() {
            fs::create_dir(&child_path).map_err(|error| {
                CompanyError::unexpected(settings_store::python_os_error(&error, &child_path))
            })?;
            changed = true;
        }
    }

    Ok(changed)
}

fn anima_dir(anima_name: &str, data_dir: &Path) -> Result<PathBuf, CompanyError> {
    let invalid = anima_name.is_empty()
        || anima_name == "."
        || anima_name == ".."
        || anima_name.contains('/')
        || anima_name.contains('\\');
    if invalid {
        return Err(CompanyError::new(format!(
            "Invalid Anima name: {}",
            crate::web_channels::py_repr(anima_name)
        )));
    }
    let animas_root = resolve_path(&data_dir.join("animas"));
    let candidate = animas_root.join(anima_name);
    if !candidate.is_dir() || resolve_path(&candidate).parent() != Some(animas_root.as_path()) {
        return Err(CompanyError::new(format!("Anima not found: {anima_name}")));
    }
    Ok(candidate)
}

fn read_company_config(company_name: &str, data_dir: &Path) -> Option<Value> {
    let trimmed = company_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let directory = company_dir(trimmed, data_dir)?;
    let config_path = directory.join("company.json");
    if !config_path.is_file() {
        return None;
    }
    let text = fs::read_to_string(&config_path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    if value.is_object() { Some(value) } else { None }
}

fn company_must_exist(company_name: &str, data_dir: &Path) -> Result<PathBuf, CompanyError> {
    let directory = managed_company_dir(company_name, data_dir)?;
    if !directory.is_dir() || read_company_config(company_name, data_dir).is_none() {
        return Err(CompanyError::new(format!(
            "Company not found: {company_name}"
        )));
    }
    Ok(directory)
}

fn membership_link(company_name: &str, anima_name: &str, data_dir: &Path) -> Option<PathBuf> {
    validate_company_name(company_name).ok()?;
    let directory = company_dir(company_name, data_dir)?;
    Some(directory.join("animas").join(anima_name))
}

fn expected_membership_target(anima_name: &str) -> PathBuf {
    Path::new("../../../animas").join(anima_name)
}

fn membership_link_is_correct(link: &Path, anima_name: &str) -> bool {
    if !is_symlink(link) {
        return false;
    }
    match fs::read_link(link) {
        Ok(target) => target == expected_membership_target(anima_name),
        Err(_) => false,
    }
}

fn remove_membership_link(link: Option<&Path>) -> Result<(), CompanyError> {
    let Some(link) = link else {
        return Ok(());
    };
    if !link.exists() && !is_symlink(link) {
        return Ok(());
    }
    if !is_symlink(link) {
        return Err(CompanyError::new(format!(
            "Refusing to remove non-symlink membership view: {}",
            link.display()
        )));
    }
    fs::remove_file(link).map_err(|error| {
        CompanyError::new(format!(
            "Failed to remove membership link {}: {}",
            link.display(),
            settings_store::python_os_error(&error, link)
        ))
    })
}

fn write_anima_company(
    anima_directory: &Path,
    data_dir: &Path,
    role: &str,
    company_name: Option<&str>,
) -> Result<(), CompanyError> {
    let status_path = anima_directory.join("status.json");
    let company_value = company_name.map(|name| name.to_string());
    settings_store::update_status(anima_directory, data_dir, role, move |status| {
        match &company_value {
            Some(name) => {
                status.insert("company".to_string(), Value::String(name.clone()));
            }
            None => {
                status.remove("company");
            }
        }
    })
    .map(|_| ())
    .map_err(|error| {
        CompanyError::new(format!(
            "Failed to update {}: {}",
            status_path.display(),
            error.detail()
        ))
    })
}

pub fn assign_animas(
    anima_names: &[String],
    company_name: Option<&str>,
    unassign: bool,
    data_dir: &Path,
    role: &str,
) -> Result<Vec<String>, CompanyError> {
    if unassign == company_name.is_some() {
        return Err(CompanyError::new(
            "Specify exactly one of company_name or unassign",
        ));
    }
    let root = resolve_path(data_dir);
    let target_directory = if unassign {
        None
    } else {
        Some(company_must_exist(company_name.unwrap_or(""), &root)?)
    };

    let mut unique_names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for name in anima_names {
        if seen.insert(name.clone()) {
            unique_names.push(name.clone());
        }
    }
    if unique_names.is_empty() {
        return Err(CompanyError::new("At least one Anima name is required"));
    }

    let mut anima_directories = Vec::with_capacity(unique_names.len());
    for name in &unique_names {
        anima_directories.push(anima_dir(name, &root)?);
    }

    let mut lines = Vec::new();
    for (name, anima_directory) in unique_names.iter().zip(anima_directories.iter()) {
        let previous = read_anima_company(anima_directory);
        if unassign {
            if previous.is_none() {
                lines.push(format!("SKIP unassign {name}: already unassigned"));
                continue;
            }
            let previous_name = previous.unwrap();
            let link = membership_link(&previous_name, name, &root);
            remove_membership_link(link.as_deref())?;
            write_anima_company(anima_directory, &root, role, None)?;
            lines.push(format!("UNASSIGN {name} (from {previous_name})"));
        } else {
            let company = company_name.unwrap_or("");
            let target_directory = target_directory.as_ref().unwrap();
            let target_link = target_directory.join("animas").join(name);
            if previous.as_deref() == Some(company)
                && membership_link_is_correct(&target_link, name)
            {
                lines.push(format!("SKIP assign {name}: already assigned to {company}"));
                continue;
            }
            remove_membership_link(Some(&target_link))?;
            if previous.as_deref() != Some(company) {
                let old_link = previous
                    .as_deref()
                    .and_then(|old| membership_link(old, name, &root));
                remove_membership_link(old_link.as_deref())?;
            }
            write_anima_company(anima_directory, &root, role, Some(company))?;
            let parent = target_link
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            if let Err(error) = fs::create_dir_all(&parent) {
                return Err(CompanyError::new(format!(
                    "Failed to create membership link {}: {}",
                    target_link.display(),
                    settings_store::python_os_error(&error, &target_link)
                )));
            }
            let expected_target = expected_membership_target(name);
            if let Err(error) = symlink(&expected_target, &target_link) {
                return Err(CompanyError::new(format!(
                    "Failed to create membership link {}: {}",
                    target_link.display(),
                    settings_store::python_os_error(&error, &target_link)
                )));
            }
            lines.push(format!("ASSIGN {name} -> {company}"));
        }
    }
    Ok(lines)
}

fn normalize_adopt_destination(dest: Option<&str>) -> Result<Option<String>, CompanyError> {
    let Some(dest) = dest else {
        return Ok(None);
    };
    let stripped = dest.trim().trim_end_matches('/');
    let normalized = if stripped.is_empty() { "." } else { stripped };
    if !ADOPT_DESTINATIONS.contains(&normalized) {
        return Err(CompanyError::new(format!(
            "Invalid adoption destination {}; choose one of: {}",
            crate::web_channels::py_repr(dest),
            ADOPT_DESTINATIONS.join(", ")
        )));
    }
    Ok(Some(normalized.to_string()))
}

fn lexical_adopt_source(value: &str, data_dir: &Path) -> PathBuf {
    let given = expanduser(value);
    if given.is_absolute() {
        given
    } else {
        data_dir.join(given)
    }
}

fn infer_adopt_destination(source: &Path, relative_source: &Path) -> &'static str {
    let first = relative_source.components().next().map(|c| c.as_os_str());
    if first == Some(OsStr::new("shared")) {
        return "shared";
    }
    if first == Some(OsStr::new("credentials")) {
        return "credentials";
    }
    let is_markdown = source
        .extension()
        .map(|extension| extension.to_string_lossy().eq_ignore_ascii_case("md"))
        .unwrap_or(false)
        && !source.is_dir();
    if is_markdown { "knowledge" } else { "shared" }
}

fn expected_adopt_destination(
    source: &Path,
    company_name: &str,
    dest: Option<&str>,
    data_dir: &Path,
) -> Result<(PathBuf, PathBuf), CompanyError> {
    let relative_source = source.strip_prefix(data_dir).map_err(|_| {
        CompanyError::new(format!(
            "Adoption source is outside the data directory: {}",
            source.display()
        ))
    })?;
    let normalized_dest = normalize_adopt_destination(dest)?;
    let selected = normalized_dest
        .as_deref()
        .unwrap_or_else(|| infer_adopt_destination(source, relative_source));
    let company_directory = managed_company_dir(company_name, data_dir)?;
    let destination_root = if selected == "." {
        company_directory
    } else {
        company_directory.join(selected)
    };
    let file_name = source.file_name().unwrap_or_else(|| OsStr::new(""));
    let destination = destination_root.join(file_name);
    Ok((destination, relative_source.to_path_buf()))
}

fn prepare_adopt(
    value: &str,
    company_name: &str,
    dest: Option<&str>,
    data_dir: &Path,
) -> Result<AdoptPlan, CompanyError> {
    let source = lexical_adopt_source(value, data_dir);
    if is_symlink(&source) {
        return Err(CompanyError::new(format!(
            "Refusing to adopt a symlink; specify its target instead: {}",
            source.display()
        )));
    }
    if !source.exists() {
        return Err(CompanyError::new(format!(
            "Adoption source not found: {}",
            source.display()
        )));
    }
    let resolved_source = resolve_path(&source);
    if resolved_source == data_dir {
        return Err(CompanyError::new(
            "The data directory itself cannot be adopted",
        ));
    }
    let relative_source = resolved_source
        .strip_prefix(data_dir)
        .map_err(|_| {
            CompanyError::new(format!(
                "Adoption source is outside the data directory: {}",
                source.display()
            ))
        })?
        .to_path_buf();
    let (destination, _) =
        expected_adopt_destination(&resolved_source, company_name, dest, data_dir)?;
    if destination.exists() || is_symlink(&destination) {
        return Err(CompanyError::new(format!(
            "Adoption destination already exists: {}",
            destination.display()
        )));
    }
    let managed = managed_company_dir(company_name, data_dir)?;
    if destination.strip_prefix(&managed).is_err() {
        return Err(CompanyError::new(format!(
            "Unsafe adoption destination: {}",
            destination.display()
        )));
    }
    Ok(AdoptPlan {
        source: resolved_source,
        destination,
        relative_source,
    })
}

fn copy_tree(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let entry_path = entry.path();
        let target_path = destination.join(entry.file_name());
        let metadata = fs::symlink_metadata(&entry_path)?;
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&entry_path)?;
            symlink(&target, &target_path)?;
        } else if metadata.is_dir() {
            copy_tree(&entry_path, &target_path)?;
        } else {
            fs::copy(&entry_path, &target_path)?;
        }
    }
    Ok(())
}

fn move_path(source: &Path, destination: &Path) -> io::Result<()> {
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(18) => {
            let metadata = fs::symlink_metadata(source)?;
            if metadata.is_dir() {
                copy_tree(source, destination)?;
                fs::remove_dir_all(source)?;
            } else {
                fs::copy(source, destination)?;
                fs::remove_file(source)?;
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn python_relpath(path: &Path, start: &Path) -> PathBuf {
    let path_components: Vec<_> = path.components().collect();
    let start_components: Vec<_> = start.components().collect();
    let mut common = 0;
    while common < path_components.len()
        && common < start_components.len()
        && path_components[common] == start_components[common]
    {
        common += 1;
    }
    let mut out = PathBuf::new();
    for _ in common..start_components.len() {
        out.push("..");
    }
    for component in &path_components[common..] {
        out.push(component.as_os_str());
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub fn adopt_assets(
    paths: &[String],
    company_name: &str,
    dest: Option<&str>,
    leave_symlinks: bool,
    data_dir: &Path,
    _role: &str,
    now: &DateTime<FixedOffset>,
) -> Result<Vec<AdoptResult>, CompanyError> {
    let root = resolve_path(data_dir);
    let _ = company_must_exist(company_name, &root)?;
    let _ = normalize_adopt_destination(dest)?;
    if paths.is_empty() {
        return Err(CompanyError::new("At least one adoption path is required"));
    }

    let mut plans = Vec::with_capacity(paths.len());
    for value in paths {
        plans.push(prepare_adopt(value, company_name, dest, &root)?);
    }
    let mut destinations: HashSet<PathBuf> = HashSet::new();
    for plan in &plans {
        if !destinations.insert(plan.destination.clone()) {
            return Err(CompanyError::new(format!(
                "Multiple adoption sources have the same destination: {}",
                plan.destination.display()
            )));
        }
    }
    for (index, plan) in plans.iter().enumerate() {
        for other in plans.iter().skip(index + 1) {
            let nested = (other.source != plan.source && other.source.starts_with(&plan.source))
                || (other.source != plan.source && plan.source.starts_with(&other.source));
            if nested {
                return Err(CompanyError::new(format!(
                    "Cannot adopt nested sources together: {}, {}",
                    plan.source.display(),
                    other.source.display()
                )));
            }
        }
    }

    let backup_root = root
        .join("backup")
        .join(format!("company-adopt-{}", backup_timestamp(now)));
    let mut results = Vec::with_capacity(plans.len());
    for plan in &plans {
        let backup_path = backup_root.join(&plan.relative_source);
        let archive_result = (|| -> io::Result<()> {
            if let Some(parent) = backup_path.parent() {
                fs::create_dir_all(parent)?;
            }
            if plan.source.is_dir() {
                copy_tree(&plan.source, &backup_path)
            } else {
                fs::copy(&plan.source, &backup_path).map(|_| ())
            }
        })();
        if let Err(error) = archive_result {
            return Err(CompanyError::new(format!(
                "Failed to archive adoption source: {}",
                settings_store::python_os_error(&error, &plan.backup_error_path(&backup_path))
            )));
        }
        let adopt_result = (|| -> io::Result<()> {
            if let Some(parent) = plan.destination.parent() {
                fs::create_dir_all(parent)?;
            }
            move_path(&plan.source, &plan.destination)?;
            if leave_symlinks {
                let parent = plan.source.parent().unwrap_or_else(|| Path::new("."));
                let relative_target = python_relpath(&plan.destination, parent);
                symlink(&relative_target, &plan.source)?;
            }
            Ok(())
        })();
        if let Err(error) = adopt_result {
            return Err(CompanyError::new(format!(
                "Failed to adopt {} to {}: {}",
                plan.source.display(),
                plan.destination.display(),
                settings_store::python_os_error(&error, &plan.destination)
            )));
        }
        results.push(AdoptResult {
            source: plan.source.clone(),
            destination: plan.destination.clone(),
            backup_path,
            symlink_created: leave_symlinks,
        });
    }
    Ok(results)
}

impl AdoptPlan {
    fn backup_error_path(&self, backup_path: &Path) -> PathBuf {
        if backup_path.exists() || is_symlink(backup_path) {
            backup_path.to_path_buf()
        } else {
            self.source.clone()
        }
    }
}

fn load_split_manifest(
    manifest_path: &str,
    _data_dir: &Path,
) -> Result<Vec<SplitCompany>, CompanyError> {
    let path = resolve_path(&expanduser(manifest_path));
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            return Err(CompanyError::new(format!(
                "Failed to read split manifest {}: {}",
                path.display(),
                settings_store::python_os_error(&error, &path)
            )));
        }
    };

    let manifest_value = if path
        .extension()
        .map(|extension| extension.to_string_lossy().eq_ignore_ascii_case("json"))
        .unwrap_or(false)
    {
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => value,
            Err(error) => {
                return Err(CompanyError::new(format!(
                    "Invalid JSON manifest {}: {}",
                    path.display(),
                    python_json_error(&error, &text)
                )));
            }
        }
    } else {
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => value,
            Err(_) => match parse_yaml_value(&text) {
                Ok(value) => value,
                Err(error) => {
                    return Err(CompanyError::new(format!(
                        "Invalid YAML manifest {}: {}",
                        path.display(),
                        error
                    )));
                }
            },
        }
    };

    let raw_companies = match &manifest_value {
        Value::Object(map) => match map.get("companies") {
            Some(Value::Array(companies)) => companies,
            _ => {
                return Err(CompanyError::new(
                    "Split manifest must contain a 'companies' list",
                ));
            }
        },
        _ => {
            return Err(CompanyError::new(
                "Split manifest must contain a 'companies' list",
            ));
        }
    };

    let mut companies = Vec::with_capacity(raw_companies.len());
    let mut seen_names: HashSet<String> = HashSet::new();
    for (index, raw_company) in raw_companies.iter().enumerate() {
        let object = match raw_company {
            Value::Object(map) => map,
            _ => {
                return Err(CompanyError::new(format!(
                    "Manifest company entry {index} must be an object"
                )));
            }
        };
        let name = validate_company_name_value(object.get("name"))?;
        if !seen_names.insert(name.clone()) {
            return Err(CompanyError::new(format!(
                "Duplicate company in manifest: {name}"
            )));
        }
        let display_name = match object.get("display_name") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err(CompanyError::new(format!(
                    "display_name for {name} must be a string"
                )));
            }
        };
        let members_value = object
            .get("members")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let raw_members = match &members_value {
            Value::Array(items) => items,
            _ => {
                return Err(CompanyError::new(format!(
                    "members for {name} must be a list of Anima names"
                )));
            }
        };
        let mut members = Vec::new();
        let mut member_seen = HashSet::new();
        for member in raw_members {
            let Value::String(member_name) = member else {
                return Err(CompanyError::new(format!(
                    "members for {name} must be a list of Anima names"
                )));
            };
            if member_seen.insert(member_name.clone()) {
                members.push(member_name.clone());
            }
        }
        let adopt_value = object
            .get("adopt")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let raw_adopt = match &adopt_value {
            Value::Array(items) => items,
            _ => {
                return Err(CompanyError::new(format!(
                    "adopt for {name} must be a list"
                )));
            }
        };
        let mut adopt = Vec::new();
        for (adopt_index, item) in raw_adopt.iter().enumerate() {
            let item_object = match item {
                Value::Object(map) => map,
                _ => {
                    return Err(CompanyError::new(format!(
                        "adopt entry {adopt_index} for {name} requires a path"
                    )));
                }
            };
            let path_value = match item_object.get("path") {
                Some(Value::String(text)) => text.clone(),
                _ => {
                    return Err(CompanyError::new(format!(
                        "adopt entry {adopt_index} for {name} requires a path"
                    )));
                }
            };
            let dest = match item_object.get("dest") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => {
                    return Err(CompanyError::new(format!(
                        "dest in adopt entry {adopt_index} for {name} must be a string"
                    )));
                }
            };
            let _ = normalize_adopt_destination(dest.as_deref())?;
            let symlink_value = match item_object.get("symlink") {
                None => true,
                Some(Value::Bool(flag)) => *flag,
                Some(_) => {
                    return Err(CompanyError::new(format!(
                        "symlink in adopt entry {adopt_index} for {name} must be a boolean"
                    )));
                }
            };
            adopt.push(SplitAdopt {
                path: path_value,
                dest,
                symlink: symlink_value,
            });
        }
        companies.push(SplitCompany {
            name,
            display_name,
            members,
            adopt,
        });
    }
    Ok(companies)
}

fn display_company_path(path: &Path, data_dir: &Path) -> String {
    match path.strip_prefix(data_dir) {
        Ok(relative) => {
            if relative.as_os_str().is_empty() {
                ".".to_string()
            } else {
                relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/")
            }
        }
        Err(_) => path.display().to_string(),
    }
}

fn split_resolve_strict(source: &Path) -> Result<PathBuf, CompanyError> {
    match fs::canonicalize(source) {
        Ok(path) => Ok(path),
        Err(error) => {
            let target = match fs::read_link(source) {
                Ok(link) if link.is_absolute() => resolve_path(&link),
                Ok(link) => {
                    let parent = source.parent().unwrap_or_else(|| Path::new("."));
                    resolve_path(&parent.join(link))
                }
                Err(_) => source.to_path_buf(),
            };
            Err(CompanyError::new(format!(
                "Invalid adoption symlink {}: {}",
                source.display(),
                settings_store::python_os_error(&error, &target)
            )))
        }
    }
}

fn split_adopt_status(
    item: &SplitAdopt,
    company_name: &str,
    data_dir: &Path,
) -> Result<(Option<String>, Option<AdoptPlan>), CompanyError> {
    let source = lexical_adopt_source(&item.path, data_dir);
    let item_dest = item.dest.as_deref();
    if is_symlink(&source) {
        let resolved = split_resolve_strict(&source)?;
        let (destination, _) =
            expected_adopt_destination(&source, company_name, item_dest, data_dir)?;
        if resolved == resolve_path(&destination) && destination.exists() {
            let line = format!(
                "SKIP adopt {}: already moved to {}",
                display_company_path(&source, data_dir),
                display_company_path(&destination, data_dir)
            );
            return Ok((Some(line), None));
        }
        return Err(CompanyError::new(format!(
            "Adoption source is an unexpected symlink: {}",
            source.display()
        )));
    }
    let plan = prepare_adopt(&item.path, company_name, item_dest, data_dir)?;
    Ok((None, Some(plan)))
}

pub fn split_companies(
    manifest_path: &str,
    execute: bool,
    data_dir: &Path,
    role: &str,
    now: &DateTime<FixedOffset>,
) -> Result<Vec<String>, SplitError> {
    let root = resolve_path(data_dir);
    let companies = load_split_manifest(manifest_path, &root).map_err(SplitError::Company)?;
    let mut lines: Vec<String> = Vec::new();
    for company in &companies {
        let step = (|| -> Result<(), CompanyError> {
            let name = company.name.as_str();
            let directory = managed_company_dir(name, &root)?;
            if execute {
                let changed = create_company(name, company.display_name.as_deref(), &root, now)?;
                if changed {
                    lines.push(format!("CREATE {name}"));
                } else {
                    lines.push(format!("SKIP create {name}: already exists"));
                }
            } else if company_is_complete(&directory) {
                lines.push(format!("SKIP create {name}: already exists"));
            } else {
                lines.push(format!("DRY-RUN CREATE {name}"));
            }

            for member in &company.members {
                let anima_directory = anima_dir(member, &root)?;
                let link = directory.join("animas").join(member);
                if read_anima_company(&anima_directory).as_deref() == Some(name)
                    && membership_link_is_correct(&link, member)
                {
                    lines.push(format!("SKIP assign {member}: already assigned to {name}"));
                } else if execute {
                    let assign_lines = assign_animas(
                        std::slice::from_ref(member),
                        Some(name),
                        false,
                        &root,
                        role,
                    )?;
                    lines.extend(assign_lines);
                } else {
                    lines.push(format!("DRY-RUN ASSIGN {member} -> {name}"));
                }
            }

            for item in &company.adopt {
                let (skipped, plan) = split_adopt_status(item, name, &root)?;
                if let Some(line) = skipped {
                    lines.push(line);
                    continue;
                }
                let plan = plan.unwrap();
                if execute {
                    let result = adopt_assets(
                        &[plan.source.to_string_lossy().into_owned()],
                        name,
                        item.dest.as_deref(),
                        item.symlink,
                        &root,
                        role,
                        now,
                    )?
                    .into_iter()
                    .next()
                    .unwrap();
                    lines.push(format!(
                        "ADOPT {} -> {}",
                        display_company_path(&result.source, &root),
                        display_company_path(&result.destination, &root)
                    ));
                } else {
                    lines.push(format!(
                        "DRY-RUN ADOPT {} -> {}",
                        display_company_path(&plan.source, &root),
                        display_company_path(&plan.destination, &root)
                    ));
                }
            }
            Ok(())
        })();
        if let Err(error) = step {
            let message = if error.is_unexpected() {
                format!("Unexpected split failure: {}", error.message())
            } else {
                error.message().to_string()
            };
            return Err(SplitError::Split(SplitExecutionError {
                completed_lines: lines,
                message,
            }));
        }
    }
    Ok(lines)
}

/// Convert a YAML document into JSON-shaped values with PyYAML 1.1 plain-scalar
/// resolution (notably `yes`/`no`/`on`/`off` booleans and `null`).
fn parse_yaml_value(text: &str) -> Result<Value, String> {
    let mut collector = EventCollector { events: Vec::new() };
    let mut parser = Parser::new_from_str(text);
    parser
        .load(&mut collector, true)
        .map_err(|error| format_yaml_error(text, &error))?;
    let mut index = 0;
    let mut value = parse_yaml_node(&collector.events, &mut index);
    // Empty streams and documents are `None` under `yaml.safe_load`.
    if collector
        .events
        .iter()
        .filter(|event| **event == Event::DocumentStart)
        .count()
        > 1
    {
        return Err(
            "expected a single document in the stream\n  in \"<unicode string>\", line 1, column 1"
                .to_string(),
        );
    }
    if value.is_none() {
        value = Some(Value::Null);
    }
    Ok(value.unwrap())
}

struct EventCollector {
    events: Vec<Event>,
}

impl EventReceiver for EventCollector {
    fn on_event(&mut self, event: Event) {
        self.events.push(event);
    }
}

fn parse_yaml_node(events: &[Event], index: &mut usize) -> Option<Value> {
    while *index < events.len() {
        match &events[*index] {
            Event::StreamStart
            | Event::DocumentStart
            | Event::DocumentEnd
            | Event::StreamEnd
            | Event::Nothing => {
                *index += 1;
            }
            Event::Scalar(text, style, _, _) => {
                *index += 1;
                return Some(yaml_scalar_to_value(text, *style));
            }
            Event::SequenceStart(_, _) => {
                *index += 1;
                let mut items = Vec::new();
                while *index < events.len() && events[*index] != Event::SequenceEnd {
                    if let Some(item) = parse_yaml_node(events, index) {
                        items.push(item);
                    }
                }
                if *index < events.len() {
                    *index += 1;
                }
                return Some(Value::Array(items));
            }
            Event::MappingStart(_, _) => {
                *index += 1;
                let mut map = Map::new();
                while *index < events.len() && events[*index] != Event::MappingEnd {
                    let key = parse_yaml_node(events, index);
                    let value = parse_yaml_node(events, index);
                    let key_string = match key {
                        Some(Value::String(text)) => text,
                        Some(other) => match other {
                            Value::Null => "null".to_string(),
                            Value::Bool(flag) => flag.to_string(),
                            Value::Number(number) => number.to_string(),
                            Value::Array(_) | Value::Object(_) => board_view::py_repr(&other),
                            Value::String(text) => text,
                        },
                        None => "null".to_string(),
                    };
                    let value = value.unwrap_or(Value::Null);
                    if key_string == "<<"
                        && let Value::Object(merged) = value
                    {
                        for (merged_key, merged_value) in merged {
                            if !map.contains_key(&merged_key) {
                                map.insert(merged_key, merged_value);
                            }
                        }
                        continue;
                    }
                    map.insert(key_string, value);
                }
                if *index < events.len() {
                    *index += 1;
                }
                return Some(Value::Object(map));
            }
            Event::Alias(_) => {
                *index += 1;
                return Some(Value::Null);
            }
            _ => {
                *index += 1;
            }
        }
    }
    None
}

fn yaml_scalar_to_value(text: &str, style: TScalarStyle) -> Value {
    if style != TScalarStyle::Plain {
        return Value::String(text.to_string());
    }
    if matches!(text, "" | "~" | "null" | "Null" | "NULL") {
        return Value::Null;
    }
    let is_bool = matches!(
        text,
        "y" | "Y"
            | "yes"
            | "Yes"
            | "YES"
            | "n"
            | "N"
            | "no"
            | "No"
            | "NO"
            | "true"
            | "True"
            | "TRUE"
            | "false"
            | "False"
            | "FALSE"
            | "on"
            | "On"
            | "ON"
            | "off"
            | "Off"
            | "OFF"
    );
    if is_bool {
        let truthy = matches!(
            text,
            "y" | "Y" | "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON"
        );
        return Value::Bool(truthy);
    }
    if let Some(number) = parse_yaml_int(text) {
        return Value::Number(serde_json::Number::from(number));
    }
    Value::String(text.to_string())
}

fn parse_yaml_int(text: &str) -> Option<i64> {
    let (sign, rest) = if let Some(rest) = text.strip_prefix('-') {
        (-1_i64, rest)
    } else if let Some(rest) = text.strip_prefix('+') {
        (1_i64, rest)
    } else {
        (1_i64, text)
    };
    let digits = rest.replace('_', "");
    if digits.is_empty() {
        return None;
    }
    let parsed = if let Some(hex) = digits.strip_prefix("0x") {
        i64::from_str_radix(hex, 16).ok()?
    } else if let Some(binary) = digits.strip_prefix("0b") {
        i64::from_str_radix(binary, 2).ok()?
    } else if digits.len() > 1
        && digits.starts_with('0')
        && digits.chars().all(|c| ('0'..='7').contains(&c))
    {
        i64::from_str_radix(&digits[1..], 8).ok()?
    } else if digits.chars().all(|c| c.is_ascii_digit()) {
        digits.parse::<i64>().ok()?
    } else {
        return None;
    };
    Some(sign * parsed)
}

fn yaml_mark_line(text: &str, line: usize) -> &str {
    text.split('\n').nth(line.saturating_sub(1)).unwrap_or("")
}

fn yaml_context_position(text: &str, marker_index: usize, opener: char) -> Option<(usize, usize)> {
    let end = marker_index.min(text.len());
    let position = text[..end].rfind(opener).or_else(|| text.rfind(opener))?;
    let before = &text[..position];
    let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let line_start = before.rfind('\n').map(|index| index + 1).unwrap_or(0);
    Some((line, position - line_start))
}

fn format_yaml_error(text: &str, error: &ScanError) -> String {
    let marker = error.marker();
    let line = marker.line();
    let column = marker.col();
    let source_line = yaml_mark_line(text, line);
    let info = error.info();
    let (context, problem) = if let Some(rest) =
        info.strip_prefix("while parsing a flow sequence, ")
    {
        let position = yaml_context_position(text, marker.index(), '[');
        (
            position
                .map(|(ctx_line, ctx_col)| ("while parsing a flow sequence", ctx_line, ctx_col)),
            Some(rest.to_string()),
        )
    } else if let Some(rest) = info.strip_prefix("while parsing a flow mapping, ") {
        let position = yaml_context_position(text, marker.index(), '{');
        (
            position.map(|(ctx_line, ctx_col)| ("while parsing a flow mapping", ctx_line, ctx_col)),
            Some(rest.to_string()),
        )
    } else {
        (None, Some(info.to_string()))
    };
    let mut out = String::new();
    if let Some((label, ctx_line, ctx_col)) = context {
        out.push_str(label);
        out.push_str("\n  in \"<unicode string>\", line ");
        out.push_str(&ctx_line.to_string());
        out.push_str(", column ");
        out.push_str(&(ctx_col + 1).to_string());
        out.push_str(":\n    ");
        out.push_str(yaml_mark_line(text, ctx_line));
        out.push_str("\n    ");
        out.push_str(&" ".repeat(ctx_col));
        out.push_str("^\n");
    }
    if let Some(problem) = problem {
        let problem = pyyaml_problem_text(&problem);
        out.push_str(&problem);
        out.push_str("\n  in \"<unicode string>\", line ");
        out.push_str(&line.to_string());
        out.push_str(", column ");
        out.push_str(&(column + 1).to_string());
        out.push_str(":\n    ");
        out.push_str(source_line);
        out.push_str("\n    ");
        out.push_str(&" ".repeat(column));
        out.push('^');
    }
    out
}

fn pyyaml_problem_text(info: &str) -> String {
    match info {
        "unexpected eof" => "expected ',' or ']', but got '<stream end>'".to_string(),
        "expected ',' or ']'" => "expected ',' or ']', but got '<stream end>'".to_string(),
        other => other.to_string(),
    }
}
