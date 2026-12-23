//! Shared Rust port of v1 ``core/skills/index.py``.
//!
//! The index scans personal skills, common skills (depth 1 and 2), company
//! skills, external engine roots, and procedures.  It resolves name collisions
//! and denied external origins exactly like v1 and is shared by the prompt
//! activation side and the cron/prompt_inputs side.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::Context;
use indexmap::IndexMap;
use serde_json::Value;
use sha2::{Digest, Sha256};

const EXCLUDED_TRUST_LEVELS: [&str; 2] = ["blocked", "quarantine"];
const TRUST_LEVELS: [&str; 7] = [
    "builtin",
    "official",
    "trusted",
    "community",
    "untrusted",
    "quarantine",
    "blocked",
];
const LIFECYCLE_STATES: [&str; 6] = [
    "active", "review", "stale", "archived", "blocked", "deleted",
];
const SECURITY_VERDICTS: [&str; 4] = ["safe", "caution", "warn", "dangerous"];
const USE_MODES: [&str; 2] = ["primary_guidance", "candidate_hint"];
const INJECTIONS: [&str; 3] = ["body_allowed", "pointer_preferred", "blocked"];
const RISK_FIELDS: [&str; 10] = [
    "read_only",
    "destructive",
    "external_send",
    "handles_untrusted_data",
    "credential",
    "production",
    "billing",
    "private_data",
    "requires_human_approval",
    "open_world",
];

/// Configured external skill root.  List order is collision precedence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalSkillRoot {
    pub path: String,
    pub engine: String,
    pub enabled: bool,
    pub trust_level: String,
}

impl Default for ExternalSkillRoot {
    fn default() -> Self {
        Self {
            path: String::new(),
            engine: String::new(),
            enabled: true,
            trust_level: "trusted".to_string(),
        }
    }
}

/// v1 schema defaults for ``skills.external_roots``.
pub fn default_external_skill_roots() -> Vec<ExternalSkillRoot> {
    vec![
        ExternalSkillRoot {
            path: "~/.claude/skills".to_string(),
            engine: "claude".to_string(),
            enabled: true,
            trust_level: "trusted".to_string(),
        },
        ExternalSkillRoot {
            path: "~/.codex/skills".to_string(),
            engine: "codex".to_string(),
            enabled: true,
            trust_level: "trusted".to_string(),
        },
        ExternalSkillRoot {
            path: "~/.grok/skills".to_string(),
            engine: "grok".to_string(),
            enabled: true,
            trust_level: "trusted".to_string(),
        },
        ExternalSkillRoot {
            path: "~/.agents/skills".to_string(),
            engine: "agents".to_string(),
            enabled: true,
            trust_level: "trusted".to_string(),
        },
    ]
}

/// Parse an `external_roots` JSON array, skipping malformed entries like the
/// tolerant prompt_inputs config reader did.
pub fn parse_external_roots_array(items: &[Value]) -> Vec<ExternalSkillRoot> {
    items
        .iter()
        .filter_map(|value| {
            let obj = value.as_object()?;
            Some(ExternalSkillRoot {
                path: obj.get("path")?.as_str()?.to_string(),
                engine: obj
                    .get("engine")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                enabled: obj.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                trust_level: obj
                    .get("trust_level")
                    .and_then(Value::as_str)
                    .unwrap_or("trusted")
                    .to_string(),
            })
        })
        .collect()
}

/// Read ``skills.external_roots`` from a full `config.json` style JSON object.
/// Missing `skills`/`external_roots` yields the v1 default four roots; a present
/// non-array yields an empty list (tolerant parse).
pub fn external_roots_from_config_root(
    root: &serde_json::Map<String, Value>,
) -> Vec<ExternalSkillRoot> {
    let Some(roots_value) = root
        .get("skills")
        .and_then(Value::as_object)
        .and_then(|skills| skills.get("external_roots"))
    else {
        return default_external_skill_roots();
    };
    match roots_value {
        Value::Array(items) => parse_external_roots_array(items),
        _ => Vec::new(),
    }
}

/// Load external roots from `DATA/config.json` (``None`` when unreadable means
/// no roots, mirroring v1 `_default_external_roots`'s exception fallback).
pub fn load_external_roots_from_config_file(data_dir: &Path) -> Vec<ExternalSkillRoot> {
    let path = data_dir.join("config.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(root) = value.as_object() else {
        return Vec::new();
    };
    external_roots_from_config_root(root)
}

#[derive(Clone, Debug)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub category: Option<String>,
    pub trust_level: String,
    pub lifecycle_state: String,
    pub absorbed_into: Option<String>,
    pub security_verdict: String,
    pub promotion_status: Option<String>,
    pub use_mode: String,
    pub injection: String,
    pub risk: HashMap<String, bool>,
    pub routing_risk: HashMap<String, bool>,
    pub risk_destructive: bool,
    pub risk_external_send: bool,
    pub source_type: String,
    pub source_engine: String,
    pub source_origin: Option<String>,
    pub path: PathBuf,
    pub is_common: bool,
    pub is_procedure: bool,
    pub is_external: bool,
    pub usage_count: i64,
    pub success_count: i64,
    pub failure_count: i64,
    pub patch_count: i64,
    pub last_used_at: Option<String>,
}

impl Default for SkillMetadata {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            category: None,
            trust_level: "trusted".to_string(),
            lifecycle_state: "active".to_string(),
            absorbed_into: None,
            security_verdict: "safe".to_string(),
            promotion_status: None,
            use_mode: "primary_guidance".to_string(),
            injection: "body_allowed".to_string(),
            risk: HashMap::new(),
            routing_risk: HashMap::new(),
            risk_destructive: false,
            risk_external_send: false,
            source_type: "local".to_string(),
            source_engine: String::new(),
            source_origin: None,
            path: PathBuf::new(),
            is_common: false,
            is_procedure: false,
            is_external: false,
            usage_count: 0,
            success_count: 0,
            failure_count: 0,
            patch_count: 0,
            last_used_at: None,
        }
    }
}

impl SkillMetadata {
    pub fn is_shared(&self) -> bool {
        self.is_common
    }

    pub fn risk_flag(&self, field: &str) -> bool {
        self.risk.get(field).copied().unwrap_or(false)
            || self.routing_risk.get(field).copied().unwrap_or(false)
    }
}

/// Record of an external skill dropped due to a name collision.
#[derive(Clone, Debug)]
pub struct ShadowedSkill {
    pub dropped: SkillMetadata,
    pub kept: SkillMetadata,
    pub reason: String,
}

/// Shared skill/procedure index.
pub struct SkillIndex {
    skills_dir: PathBuf,
    common_skills_dir: PathBuf,
    procedures_dir: Option<PathBuf>,
    anima_dir: Option<PathBuf>,
    data_dir: PathBuf,
    external_roots: Vec<ExternalSkillRoot>,
    enabled_ext: Vec<(ExternalSkillRoot, PathBuf)>,
    entries: Vec<SkillMetadata>,
    all_entries: Vec<SkillMetadata>,
    shadowed: Vec<ShadowedSkill>,
    excluded: std::collections::BTreeMap<String, String>,
    built: bool,
}

impl SkillIndex {
    /// v1-compatible constructor.  ``external_roots=None`` reads
    /// ``skills.external_roots`` from `DATA/config.json`.
    pub fn new(
        skills_dir: PathBuf,
        common_skills_dir: PathBuf,
        procedures_dir: Option<PathBuf>,
        anima_dir: Option<PathBuf>,
        external_roots: Option<Vec<ExternalSkillRoot>>,
    ) -> Self {
        let data_dir = infer_data_dir(anima_dir.as_deref(), &common_skills_dir);
        let roots =
            external_roots.unwrap_or_else(|| load_external_roots_from_config_file(&data_dir));
        Self {
            skills_dir,
            common_skills_dir,
            procedures_dir,
            anima_dir,
            data_dir,
            external_roots: roots,
            enabled_ext: Vec::new(),
            entries: Vec::new(),
            all_entries: Vec::new(),
            shadowed: Vec::new(),
            excluded: std::collections::BTreeMap::new(),
            built: false,
        }
    }

    /// Build an index for an Anima directory using an explicit DATA directory
    /// (or an inferred one if ``data_dir`` is ``None``).
    pub fn for_anima(
        anima_dir: &Path,
        data_dir: Option<&Path>,
        external_roots: Option<Vec<ExternalSkillRoot>>,
    ) -> Self {
        let data_dir_buf = match data_dir {
            Some(dir) => dir.to_path_buf(),
            None => infer_data_dir(Some(anima_dir), &anima_dir.join("skills")),
        };
        let roots =
            external_roots.unwrap_or_else(|| load_external_roots_from_config_file(&data_dir_buf));
        Self {
            skills_dir: anima_dir.join("skills"),
            common_skills_dir: data_dir_buf.join("common_skills"),
            procedures_dir: Some(anima_dir.join("procedures")),
            anima_dir: Some(anima_dir.to_path_buf()),
            data_dir: data_dir_buf,
            external_roots: roots,
            enabled_ext: Vec::new(),
            entries: Vec::new(),
            all_entries: Vec::new(),
            shadowed: Vec::new(),
            excluded: std::collections::BTreeMap::new(),
            built: false,
        }
    }

    pub fn invalidate(&mut self) {
        self.built = false;
        self.entries.clear();
        self.all_entries.clear();
        self.enabled_ext.clear();
        self.shadowed.clear();
        self.excluded.clear();
    }

    pub fn shadowed(&self) -> &[ShadowedSkill] {
        &self.shadowed
    }

    pub fn excluded(&self) -> &std::collections::BTreeMap<String, String> {
        &self.excluded
    }

    pub fn all_skills(&mut self) -> Vec<SkillMetadata> {
        self.ensure_built();
        self.entries.clone()
    }

    pub fn all_entries(&mut self) -> Vec<SkillMetadata> {
        self.ensure_built();
        self.all_entries.clone()
    }

    pub fn build(&mut self) {
        self.build_index();
    }

    fn ensure_built(&mut self) {
        if !self.built {
            self.build_index();
        }
    }

    fn resolve_enabled_roots(&self) -> Vec<(ExternalSkillRoot, PathBuf)> {
        let mut resolved = Vec::new();
        for root in &self.external_roots {
            if !root.enabled {
                continue;
            }
            let expanded = expand_tilde(&root.path);
            let rdir = resolve_strict_false(&expanded);
            resolved.push((root.clone(), rdir));
        }
        resolved
    }

    fn load_denied_external_origins(&self) -> Vec<PathBuf> {
        let Some(anima_dir) = self.anima_dir.as_deref() else {
            return Vec::new();
        };
        let path = anima_dir.join("permissions.json");
        let Ok(raw) = fs::read_to_string(&path) else {
            return Vec::new();
        };
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            return Vec::new();
        };
        let Some(items) = value.get("file_roots_denied") else {
            return Vec::new();
        };
        let Some(items) = items.as_array() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in items {
            let Some(text) = item.as_str() else {
                return Vec::new();
            };
            if text.is_empty() || text.contains('*') || text.contains('?') || text.contains('[') {
                return Vec::new();
            }
            let path = Path::new(text);
            if !path.is_absolute() {
                return Vec::new();
            }
            out.push(resolve_strict_false(path));
        }
        out
    }

    fn build_index(&mut self) {
        let mut entries: Vec<SkillMetadata> = Vec::new();
        let mut seen_paths: HashSet<PathBuf> = HashSet::new();
        self.shadowed.clear();
        self.excluded.clear();
        self.enabled_ext = self.resolve_enabled_roots();

        let add_metadata =
            |entries: &mut Vec<SkillMetadata>, seen: &mut HashSet<PathBuf>, meta: SkillMetadata| {
                let resolved = resolve_strict_false(&meta.path);
                if seen.insert(resolved) {
                    entries.push(meta);
                }
            };

        // Personal skills: *.md then */SKILL.md, each glob sorted separately
        // like v1's two ``sorted(...glob(...))`` calls.
        if self.skills_dir.exists() {
            for mut files in [
                glob_direct_files(&self.skills_dir, "md"),
                glob_skill_depth(&self.skills_dir, 1),
            ] {
                files.sort_by_key(|path| path_sort_key(path));
                for skill_path in files {
                    if let Some(mut meta) = load_skill_metadata(&skill_path) {
                        meta.is_common = false;
                        meta.is_procedure = false;
                        add_metadata(&mut entries, &mut seen_paths, meta);
                    }
                }
            }
        }

        // Common skills: depth 1 then depth 2.
        if self.common_skills_dir.exists() {
            for depth in [1usize, 2] {
                let mut files = glob_skill_depth(&self.common_skills_dir, depth);
                files.sort_by_key(|path| path_sort_key(path));
                for skill_path in files {
                    if let Some(mut meta) = load_skill_metadata(&skill_path) {
                        meta.is_common = true;
                        meta.is_procedure = false;
                        add_metadata(&mut entries, &mut seen_paths, meta);
                    }
                }
            }
        }

        // Company skills.
        let company_resources = self.company_resources();
        if let Some(resources) = &company_resources
            && resources.skills_dir.exists()
        {
            let mut files = glob_skill_depth(&resources.skills_dir, 1);
            files.sort_by_key(|path| path_sort_key(path));
            for skill_path in files {
                if let Some(mut meta) = load_skill_metadata(&skill_path) {
                    meta.is_common = true;
                    meta.is_procedure = false;
                    add_metadata(&mut entries, &mut seen_paths, meta);
                }
            }
        }

        // External engine roots (read-only, direct scan).
        let denied_roots = self.load_denied_external_origins();
        let enabled_ext = self.enabled_ext.clone();
        for (root_obj, root) in &enabled_ext {
            if !root.is_dir() {
                continue;
            }
            let Ok(iter) = fs::read_dir(root) else {
                continue;
            };
            let mut children: Vec<PathBuf> = Vec::new();
            for entry in iter.flatten() {
                let child = entry.path();
                if !child.is_dir() {
                    continue;
                }
                let name = child
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                if name.starts_with('.') {
                    continue;
                }
                children.push(child);
            }
            children.sort_by_key(|path| path_sort_key(path));
            for child in children {
                let is_symlink = fs::symlink_metadata(&child)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                let resolved_dir = if is_symlink {
                    resolve_strict_false(&child)
                } else {
                    child.clone()
                };
                let origin = resolved_dir.to_string_lossy().to_string();
                if !denied_roots.is_empty()
                    && denied_roots
                        .iter()
                        .any(|d| origin.starts_with(&d.to_string_lossy().to_string()))
                {
                    self.excluded
                        .entry(origin.clone())
                        .or_insert_with(|| "denied".to_string());
                    continue;
                }
                let skill_path = resolved_dir.join("SKILL.md");
                if !skill_path.is_file() {
                    continue;
                }
                let Some(mut meta) = load_skill_metadata(&skill_path) else {
                    continue;
                };
                meta.is_external = true;
                meta.is_common = false;
                meta.is_procedure = false;
                meta.trust_level = if TRUST_LEVELS.contains(&root_obj.trust_level.as_str()) {
                    root_obj.trust_level.clone()
                } else {
                    "trusted".to_string()
                };
                meta.source_type = "external".to_string();
                meta.source_engine = root_obj.engine.clone();
                meta.source_origin = Some(origin);
                meta.path = resolve_strict_false(&skill_path);
                add_metadata(&mut entries, &mut seen_paths, meta);
            }
        }

        // Procedures.
        if let Some(procedures_dir) = &self.procedures_dir
            && procedures_dir.exists()
        {
            let mut files = glob_direct_files(procedures_dir, "md");
            files.sort_by_key(|path| path_sort_key(path));
            for proc_path in files {
                if let Some(mut meta) = load_skill_metadata(&proc_path) {
                    meta.is_procedure = true;
                    meta.is_common = false;
                    add_metadata(&mut entries, &mut seen_paths, meta);
                }
            }
        }

        entries.sort_by(sort_key_cmp);
        let mut sorted_all = self.dedup_external(entries);

        if let Some(anima_dir) = self.anima_dir.as_deref() {
            if let Ok(stats) = load_usage_stats(anima_dir) {
                for meta in &mut sorted_all {
                    let ref_key = usage_ref_from_path(meta);
                    let stat = stats.get(&ref_key).or_else(|| stats.get(&meta.name));
                    if let Some(stat) = stat {
                        meta.usage_count = stat.view_count + stat.use_count;
                        meta.success_count = stat.success_count;
                        meta.failure_count = stat.failure_count;
                        meta.patch_count = stat.patch_count;
                        meta.last_used_at = stat.last_used_at.clone();
                    }
                }
            }
            let replay = CuratorReplay::load(anima_dir);
            for meta in &mut sorted_all {
                meta.lifecycle_state = replay.state_for(&meta.name);
                meta.absorbed_into = replay.absorbed.get(&meta.name).cloned().flatten();
            }
        }

        let filtered: Vec<SkillMetadata> = sorted_all
            .iter()
            .filter(|meta| is_catalog_visible(meta))
            .cloned()
            .collect();
        self.all_entries = sorted_all;
        self.entries = filtered;
        self.built = true;
    }

    fn dedup_external(&mut self, entries: Vec<SkillMetadata>) -> Vec<SkillMetadata> {
        let mut final_entries: Vec<SkillMetadata> = Vec::new();
        let mut native_by_key: HashMap<String, SkillMetadata> = HashMap::new();
        let mut external_groups: IndexMap<String, Vec<SkillMetadata>> = IndexMap::new();
        for meta in entries {
            let key = normalize_name_key(&meta.name);
            if !meta.is_external {
                native_by_key.entry(key).or_insert_with(|| meta.clone());
                final_entries.push(meta);
            } else {
                external_groups.entry(key).or_default().push(meta);
            }
        }
        for (key, ext_list) in external_groups {
            if let Some(native_kept) = native_by_key.get(&key) {
                for dropped in ext_list {
                    self.shadowed.push(ShadowedSkill {
                        dropped,
                        kept: native_kept.clone(),
                        reason: "shadowed_by_native".to_string(),
                    });
                }
                continue;
            }
            let mut ordered = ext_list;
            ordered.sort_by_key(|meta| self.external_priority(meta));
            let kept = ordered
                .first()
                .cloned()
                .expect("external group is non-empty");
            final_entries.push(kept.clone());
            let kept_hash = content_sha256(&kept.path);
            for dropped in ordered.into_iter().skip(1) {
                let dropped_hash = content_sha256(&dropped.path);
                let reason = if dropped_hash == kept_hash {
                    "duplicate_identical"
                } else {
                    "shadowed_by_priority"
                };
                self.shadowed.push(ShadowedSkill {
                    dropped,
                    kept: kept.clone(),
                    reason: reason.to_string(),
                });
            }
        }
        final_entries.sort_by(sort_key_cmp);
        final_entries
    }

    fn external_priority(&self, meta: &SkillMetadata) -> usize {
        let origin = meta
            .source_origin
            .clone()
            .filter(|origin| !origin.is_empty())
            .or_else(|| meta.path.parent().map(|p| p.to_string_lossy().to_string()))
            .unwrap_or_default();
        if origin.is_empty() {
            return self.enabled_ext.len();
        }
        let origin_path = Path::new(&origin);
        for (index, (_root, rdir)) in self.enabled_ext.iter().enumerate() {
            if origin_path.starts_with(rdir) {
                return index;
            }
        }
        self.enabled_ext.len()
    }

    fn company_resources(&self) -> Option<CompanyResources> {
        let anima_dir = self.anima_dir.as_deref()?;
        company_resources_for(anima_dir, &self.data_dir)
    }

    pub fn search(&mut self, query: &str, include_blocked: bool) -> Vec<SkillMetadata> {
        self.ensure_built();
        let base = if include_blocked {
            self.all_entries.clone()
        } else {
            self.entries.clone()
        };
        if query.is_empty() {
            return base;
        }
        let q = casefold(query);
        base.into_iter()
            .filter(|meta| {
                casefold(&meta.name).contains(&q)
                    || casefold(&meta.description).contains(&q)
                    || meta
                        .category
                        .as_deref()
                        .map(|cat| casefold(cat).contains(&q))
                        .unwrap_or(false)
            })
            .collect()
    }

    pub fn resolve_skill_reference(&mut self, raw_ref: &str) -> Option<SkillMetadata> {
        let value = raw_ref.trim();
        if !is_safe_reference(value) {
            return None;
        }
        self.ensure_built();
        let pointer_path = self.path_from_pointer(value);
        if let Some(pointer_path) = pointer_path {
            let resolved = resolve_strict_false(&pointer_path);
            for meta in &self.all_entries {
                if resolve_strict_false(&meta.path) == resolved {
                    return Some(meta.clone());
                }
            }
            if !pointer_path.is_file() {
                return None;
            }
            let mut meta = load_skill_metadata(&pointer_path)?;
            meta.is_common = self.is_shared_skill_path(&pointer_path);
            meta.is_procedure = false;
            return Some(meta);
        }
        for meta in &self.all_entries {
            let parent_name = meta
                .path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str());
            if meta.name == value || parent_name == Some(value) {
                return Some(meta.clone());
            }
        }
        None
    }

    fn path_from_pointer(&self, ref_text: &str) -> Option<PathBuf> {
        let path = Path::new(ref_text);
        if ref_text.starts_with("skills/") {
            return safe_child_path(self.skills_dir.parent()?, path);
        }
        if ref_text.starts_with("common_skills/") {
            return safe_child_path(self.common_skills_dir.parent()?, path);
        }
        if ref_text.starts_with("companies/") {
            let resources = self.company_resources()?;
            let parts: Vec<&str> = normal_components(path);
            if parts.len() < 3
                || parts[0] != "companies"
                || parts[1] != resources.name.as_str()
                || parts[2] != "skills"
            {
                return None;
            }
            let base = resources.root.parent()?.parent()?;
            return safe_child_path(base, path);
        }
        if ref_text.starts_with("external/") {
            let parts: Vec<&str> = normal_components(path);
            if parts.len() != 4 {
                return None;
            }
            let engine = parts[1];
            let name = parts[2];
            for (root_obj, root_dir) in &self.enabled_ext {
                if root_obj.engine != engine {
                    continue;
                }
                // v1 stops at the first enabled root with this engine, even if
                // the candidate is missing there.
                let candidate = resolve_strict_false(&root_dir.join(name)).join("SKILL.md");
                return candidate.is_file().then_some(candidate);
            }
            return None;
        }
        None
    }

    fn is_shared_skill_path(&self, path: &Path) -> bool {
        if is_under(path, &self.common_skills_dir) {
            return true;
        }
        let Some(anima_dir) = self.anima_dir.as_deref() else {
            return false;
        };
        company_resources_for(anima_dir, &self.data_dir)
            .map(|resources| is_under(path, &resources.skills_dir))
            .unwrap_or(false)
    }
}

struct CompanyResources {
    name: String,
    root: PathBuf,
    skills_dir: PathBuf,
}

fn infer_data_dir(anima_dir: Option<&Path>, common_skills_dir: &Path) -> PathBuf {
    if let Some(anima_dir) = anima_dir
        && anima_dir
            .parent()
            .and_then(|p| p.file_name())
            .map(|name| name == "animas")
            .unwrap_or(false)
        && let Some(data_dir) = anima_dir.parent().and_then(|p| p.parent())
    {
        return data_dir.to_path_buf();
    }
    common_skills_dir
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn read_anima_company(anima_dir: &Path) -> Option<String> {
    if !anima_dir.is_dir() {
        return None;
    }
    let status = anima_dir.join("status.json");
    if !status.is_file() {
        return None;
    }
    let text = fs::read_to_string(&status).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let obj = value.as_object()?;
    let raw = obj.get("company")?.as_str()?;
    let company = raw.trim();
    if company.is_empty() {
        None
    } else {
        Some(company.to_string())
    }
}

fn company_resources_for(anima_dir: &Path, data_dir: &Path) -> Option<CompanyResources> {
    let company = read_anima_company(anima_dir)?;
    if company == "." || company == ".." || company.contains('\\') {
        return None;
    }
    let company_path = Path::new(&company);
    if company_path.file_name().and_then(|s| s.to_str()) != Some(company.as_str()) {
        return None;
    }
    let companies_dir = resolve_strict_false(&data_dir.join("companies"));
    let root = resolve_strict_false(&companies_dir.join(&company));
    if root.strip_prefix(&companies_dir).is_err() {
        return None;
    }
    Some(CompanyResources {
        name: company,
        skills_dir: root.join("skills"),
        root,
    })
}

fn glob_direct_files(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(iter) = fs::read_dir(dir) {
        for entry in iter.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some(extension) && path.is_file() {
                out.push(path);
            }
        }
    }
    out
}

fn glob_skill_depth(dir: &Path, depth: usize) -> Vec<PathBuf> {
    if depth == 0 {
        let path = dir.join("SKILL.md");
        return if path.is_file() {
            vec![path]
        } else {
            Vec::new()
        };
    }
    let mut out = Vec::new();
    if let Ok(iter) = fs::read_dir(dir) {
        for entry in iter.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(glob_skill_depth(&path, depth - 1));
            }
        }
    }
    out
}

fn path_sort_key(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn casefold(input: &str) -> String {
    input.to_lowercase()
}

fn normalize_name_key(name: &str) -> String {
    casefold(name).replace('_', "-")
}

fn content_sha256(path: &Path) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn is_catalog_visible(meta: &SkillMetadata) -> bool {
    if EXCLUDED_TRUST_LEVELS.contains(&meta.trust_level.as_str()) {
        return false;
    }
    if meta.security_verdict == "dangerous" {
        return false;
    }
    !is_unloadable_lifecycle_state(&meta.lifecycle_state)
}

pub fn is_unloadable_lifecycle_state(state: &str) -> bool {
    matches!(state, "archived" | "blocked" | "deleted")
}

fn sort_key_cmp(a: &SkillMetadata, b: &SkillMetadata) -> std::cmp::Ordering {
    let tier = |meta: &SkillMetadata| -> i32 {
        if meta.is_procedure {
            3
        } else if meta.is_common {
            1
        } else if meta.is_external {
            2
        } else {
            0
        }
    };
    (
        tier(a),
        casefold(&a.name),
        a.path.to_string_lossy().to_string(),
    )
        .cmp(&(
            tier(b),
            casefold(&b.name),
            b.path.to_string_lossy().to_string(),
        ))
}

fn is_safe_reference(ref_text: &str) -> bool {
    if ref_text.is_empty() || ref_text.contains('\\') {
        return false;
    }
    let path = Path::new(ref_text);
    if path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let parts = normal_components(path);
    if ref_text.starts_with("external/") {
        return parts.len() == 4 && parts[3] == "SKILL.md" && !parts[2].starts_with('.');
    }
    if ref_text.starts_with("skills/")
        || ref_text.starts_with("common_skills/")
        || ref_text.starts_with("companies/")
    {
        return parts.len() >= 3 && parts[parts.len() - 1] == "SKILL.md";
    }
    !ref_text.contains('/')
}

fn normal_components(path: &Path) -> Vec<&str> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect()
}

fn safe_child_path(root: &Path, relative: &Path) -> Option<PathBuf> {
    if relative.file_name().and_then(|s| s.to_str()) != Some("SKILL.md")
        || relative.components().any(|c| c == Component::ParentDir)
    {
        return None;
    }
    let root_resolved = resolve_strict_false(root);
    let candidate = resolve_strict_false(&root.join(relative));
    if candidate.strip_prefix(&root_resolved).is_ok() {
        Some(candidate)
    } else {
        None
    }
}

fn is_under(path: &Path, root: &Path) -> bool {
    resolve_strict_false(path).starts_with(resolve_strict_false(root))
}

fn resolve_path_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if path.is_absolute() && out.is_relative() {
        out = PathBuf::from("/").join(out);
    }
    out
}

/// Python ``Path.resolve(strict=False)`` approximation.
pub fn resolve_strict_false(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        };
        resolve_path_lexical(&absolute)
    })
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if (input == "~" || input.starts_with("~/"))
        && let Some(home) = std::env::var_os("HOME")
    {
        let rest = input.strip_prefix('~').unwrap_or("");
        let mut path = PathBuf::from(home);
        if !rest.is_empty() {
            path.push(rest.trim_start_matches('/'));
        }
        return path;
    }
    PathBuf::from(input)
}

/// v1 `activation.py::_pointer_for_path`.
pub fn pointer_for_path(anima_dir: &Path, common_skills_dir: &Path, path: &Path) -> String {
    if let Some(pointer) = company_resource_pointer(path) {
        return pointer;
    }
    if let Ok(relative) = path.strip_prefix(anima_dir) {
        return relative.to_string_lossy().to_string();
    }
    if let Some(parent) = common_skills_dir.parent()
        && let Ok(relative) = path.strip_prefix(parent)
    {
        return relative.to_string_lossy().to_string();
    }
    path.to_string_lossy().to_string()
}

/// v1 `activation.py::_pointer_for_meta`.
pub fn pointer_for_meta(
    anima_dir: &Path,
    common_skills_dir: &Path,
    meta: &SkillMetadata,
) -> String {
    if meta.is_external {
        let engine = meta.source_engine.as_str();
        let name = meta
            .path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| meta.name.clone());
        return format!("external/{engine}/{name}/SKILL.md");
    }
    pointer_for_path(anima_dir, common_skills_dir, &meta.path)
}

/// v1 `company_resources.py::company_resource_pointer`.
pub fn company_resource_pointer(path: &Path) -> Option<String> {
    let parts: Vec<String> = normal_components(path)
        .into_iter()
        .map(str::to_string)
        .collect();
    for index in 0..parts.len() {
        if parts[index] == "companies"
            && parts.len() > index + 3
            && (parts[index + 2] == "knowledge" || parts[index + 2] == "skills")
        {
            return Some(parts[index..].join("/"));
        }
    }
    None
}

// ── Metadata loading ─────────────────────────────────────────

pub fn load_skill_body(path: &Path) -> anyhow::Result<String> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let (_, body) = split_frontmatter(&text);
    Ok(body)
}

pub fn load_skill_metadata(path: &Path) -> Option<SkillMetadata> {
    let text = fs::read_to_string(path).ok()?;
    let (yaml, body) = split_frontmatter(&text);
    let map = if yaml.trim().is_empty() {
        serde_yaml_subset::Map::new()
    } else {
        serde_yaml_subset::parse(&yaml).unwrap_or_default()
    };
    let name = normalize_name(map.get("name"), path);
    let description = normalize_description(map.get("description"), &body);

    let trust_level = match map.get("trust_level") {
        None => "trusted".to_string(),
        Some(value) => enum_string(value, &TRUST_LEVELS)?,
    };
    let lifecycle_state = match map.get("lifecycle_state") {
        None => "active".to_string(),
        Some(value) => enum_string(value, &LIFECYCLE_STATES)?,
    };
    let security_verdict = match map.get_path("security.verdict") {
        None => "safe".to_string(),
        Some(value) => enum_string(value, &SECURITY_VERDICTS)?,
    };
    let use_mode = match map.get_path("skill_policy.use_mode") {
        None => "primary_guidance".to_string(),
        Some(value) => enum_string(value, &USE_MODES)?,
    };
    let injection = match map.get_path("skill_policy.injection") {
        None => "body_allowed".to_string(),
        Some(value) => enum_string(value, &INJECTIONS)?,
    };

    let absorbed_into = optional_string(map.get("absorbed_into"))?;
    let promotion_status = optional_string(map.get("promotion_status"))?;
    let category = optional_string(map.get("category"))?;

    let risk = parse_risk_map(map.get("risk"));
    let routing_risk = map
        .get_path("routing.risk")
        .and_then(|value| value.as_object())
        .map(parse_risk_object)
        .unwrap_or_default();
    let risk_bool = |field: &str| -> bool {
        risk.get(field).copied().unwrap_or(false)
            || routing_risk.get(field).copied().unwrap_or(false)
    };

    let (source_type, source_engine, source_origin) = parse_source(map.get("source"));

    Some(SkillMetadata {
        name,
        description,
        category,
        trust_level,
        lifecycle_state,
        absorbed_into,
        security_verdict,
        promotion_status,
        use_mode,
        injection,
        risk_destructive: risk_bool("destructive"),
        risk_external_send: risk_bool("external_send"),
        risk,
        routing_risk,
        source_type,
        source_engine,
        source_origin,
        path: path.to_path_buf(),
        is_common: false,
        is_procedure: false,
        is_external: false,
        usage_count: 0,
        success_count: 0,
        failure_count: 0,
        patch_count: 0,
        last_used_at: None,
    })
}

fn enum_string(value: &Value, allowed: &[&str]) -> Option<String> {
    let text = value.as_str()?;
    if allowed.contains(&text) {
        Some(text.to_string())
    } else {
        None
    }
}

fn optional_string(value: Option<&Value>) -> Option<Option<String>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    }
}

fn parse_source(value: Option<&Value>) -> (String, String, Option<String>) {
    match value {
        Some(Value::String(text)) => {
            let normalized = text.trim();
            let source_type = if normalized.is_empty() {
                "local"
            } else {
                normalized
            };
            (source_type.to_string(), String::new(), None)
        }
        Some(Value::Object(obj)) => {
            let source_type = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("local")
                .to_string();
            let engine = obj
                .get("engine")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let origin = obj
                .get("origin")
                .and_then(Value::as_str)
                .map(str::to_string);
            (source_type, engine, origin)
        }
        _ => ("local".to_string(), String::new(), None),
    }
}

fn parse_risk_map(value: Option<&Value>) -> HashMap<String, bool> {
    value
        .and_then(|value| value.as_object())
        .map(parse_risk_object)
        .unwrap_or_default()
}

fn parse_risk_object(obj: &serde_json::Map<String, Value>) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    for field in RISK_FIELDS {
        if let Some(value) = obj.get(field) {
            out.insert(field.to_string(), value_as_bool(value));
        }
    }
    out
}

fn value_as_bool(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_i64().map(|n| n != 0).unwrap_or(false),
        Value::String(text) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "true" | "yes" | "on" | "1"
        ),
        _ => false,
    }
}

fn normalize_name(raw: Option<&Value>, path: &Path) -> String {
    match raw {
        None | Some(Value::Null) => infer_name(path),
        Some(Value::String(text)) if text.trim().is_empty() => infer_name(path),
        Some(Value::String(text)) => text.trim().to_string(),
        Some(other) => raw_scalar_string(other).trim().to_string(),
    }
}

fn normalize_description(raw: Option<&Value>, body: &str) -> String {
    let desc = match raw {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_string(),
        Some(other) => raw_scalar_string(other).trim().to_string(),
    };
    if !desc.is_empty() {
        desc
    } else {
        overview_first_line(body).unwrap_or_default()
    }
}

fn raw_scalar_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => value.to_string(),
    }
}

fn infer_name(path: &Path) -> String {
    if path.file_name().and_then(|s| s.to_str()) == Some("SKILL.md") {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    } else {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    }
}

fn overview_first_line(body: &str) -> Option<String> {
    let lines: Vec<&str> = body.lines().collect();
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim() == "## 概要" {
            index += 1;
            while index < lines.len() {
                let raw = lines[index];
                let stripped = raw.trim();
                if raw.starts_with("## ") && stripped != "## 概要" {
                    return None;
                }
                if !stripped.is_empty() {
                    return Some(stripped.to_string());
                }
                index += 1;
            }
            return None;
        }
        index += 1;
    }
    None
}

fn split_frontmatter(text: &str) -> (String, String) {
    if !text.starts_with("---") {
        return (String::new(), text.to_string());
    }
    let first_newline = text.find('\n').unwrap_or(text.len());
    let rest = &text[first_newline + 1..];
    let mut close_end: Option<usize> = None;
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.trim_end() == "---" {
            close_end = Some(offset + line.len());
            break;
        }
        offset += line.len();
    }
    let Some(end) = close_end else {
        return (String::new(), text.to_string());
    };
    let yaml_end = rest[..end].rfind("---").unwrap_or(0);
    let yaml = rest[..yaml_end].to_string();
    let mut body = rest[end..].to_string();
    if body.starts_with("\n\n") {
        body = body[2..].to_string();
    } else if body.starts_with('\n') {
        body = body[1..].to_string();
    }
    (yaml, body)
}

// ── Usage stats ──────────────────────────────────────────────

#[derive(Clone, Default)]
struct UsageStats {
    view_count: i64,
    use_count: i64,
    success_count: i64,
    failure_count: i64,
    patch_count: i64,
    last_used_at: Option<String>,
}

fn load_usage_stats(anima_dir: &Path) -> anyhow::Result<HashMap<String, UsageStats>> {
    let path = anima_dir.join("state").join("skill_usage.jsonl");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let mut stats: HashMap<String, UsageStats> = HashMap::new();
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
        let Some(ts) = obj.get("ts").and_then(Value::as_str) else {
            continue;
        };
        let Some(skill_name) = obj.get("skill_name").and_then(Value::as_str) else {
            continue;
        };
        let Some(event_type) = obj.get("event_type").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(
            event_type,
            "view" | "use" | "success" | "failure" | "patch" | "create"
        ) {
            continue;
        }
        let is_common = obj
            .get("is_common")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_procedure = obj
            .get("is_procedure")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ref_value = obj.get("ref").and_then(Value::as_str);
        let key = match ref_value {
            Some(text) if !text.is_empty() => text.to_string(),
            _ => legacy_stats_key(skill_name, is_common, is_procedure),
        };
        let entry = stats.entry(key).or_default();
        match event_type {
            "view" => entry.view_count += 1,
            "use" => entry.use_count += 1,
            "success" => entry.success_count += 1,
            "failure" => entry.failure_count += 1,
            "patch" => entry.patch_count += 1,
            "create" => {}
            _ => {}
        }
        if matches!(event_type, "view" | "use" | "success" | "failure") {
            entry.last_used_at = Some(ts.to_string());
        }
    }
    Ok(stats)
}

fn legacy_stats_key(skill_name: &str, is_common: bool, is_procedure: bool) -> String {
    if is_procedure {
        format!("procedures/{skill_name}.md")
    } else if is_common {
        format!("common_skills/{skill_name}/SKILL.md")
    } else {
        skill_name.to_string()
    }
}

fn usage_ref_from_path(meta: &SkillMetadata) -> String {
    let parts = normal_components(&meta.path);
    for marker in ["common_skills", "skills", "procedures"] {
        if let Some(index) = parts.iter().position(|part| *part == marker) {
            return parts[index..].join("/");
        }
    }
    if meta.is_procedure {
        let name = meta
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&meta.name);
        return format!("procedures/{name}");
    }
    if meta.path.file_name().and_then(|s| s.to_str()) == Some("SKILL.md") {
        let parent = meta
            .path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(&meta.name);
        if meta.is_common {
            return format!("common_skills/{parent}/SKILL.md");
        }
        return format!("skills/{parent}/SKILL.md");
    }
    if meta.is_procedure {
        format!("procedures/{}.md", meta.name)
    } else if meta.is_common {
        format!("common_skills/{}/SKILL.md", meta.name)
    } else {
        format!("skills/{}/SKILL.md", meta.name)
    }
}

// ── Curator replay ───────────────────────────────────────────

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
            if obj.get("ts").and_then(Value::as_str).is_none()
                || obj.get("event_type").and_then(Value::as_str).is_none()
                || obj.get("skill_name").and_then(Value::as_str).is_none()
            {
                continue;
            }
            if obj.get("event_type").and_then(Value::as_str) != Some("state_changed") {
                continue;
            }
            let Some(to_state) = obj.get("to_state").and_then(Value::as_str) else {
                continue;
            };
            if !LIFECYCLE_STATES.contains(&to_state) {
                continue;
            }
            let name = obj
                .get("skill_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            replay.states.insert(name.clone(), to_state.to_string());
            let absorbed = match obj.get("absorbed_into") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => continue,
            };
            replay.absorbed.insert(name, absorbed);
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

// ── Minimal YAML subset parser (moved from prompt_inputs/skills.rs) ──

/// Very small YAML subset parser: nested maps, scalar values, inline/block
/// sequences.  This covers the structured frontmatter fields used by skill
/// access control; unsupported YAML falls back to defaults rather than failing.
mod serde_yaml_subset {
    use serde_json::{Map as JsonMap, Value};

    pub type Map = JsonMap<String, Value>;

    pub fn parse(yaml: &str) -> Option<Map> {
        let mut lines: Vec<(usize, String)> = Vec::new();
        for raw in yaml.lines() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = raw.len() - raw.trim_start().len();
            lines.push((indent, trimmed.to_string()));
        }
        let (map, idx) = parse_map(&lines, 0, 0);
        if idx == 0 && map.is_empty() {
            return Some(map);
        }
        Some(map)
    }

    fn parse_map(lines: &[(usize, String)], mut idx: usize, indent: usize) -> (Map, usize) {
        let mut map = Map::new();
        while idx < lines.len() {
            let (cur_indent, line) = &lines[idx];
            if *cur_indent < indent {
                break;
            }
            if *cur_indent > indent && !line.starts_with('-') {
                idx += 1;
                continue;
            }
            let Some((key, rest)) = line.split_once(':') else {
                idx += 1;
                continue;
            };
            let key = key.trim().to_string();
            let rest = rest.trim();
            idx += 1;
            if rest.is_empty() {
                if idx < lines.len() && lines[idx].0 > *cur_indent && lines[idx].1.starts_with('-')
                {
                    let (list, next) = parse_list(lines, idx, *cur_indent);
                    map.insert(key, Value::Array(list));
                    idx = next;
                } else if idx < lines.len() && lines[idx].0 > *cur_indent {
                    let (child, next) = parse_map(lines, idx, lines[idx].0);
                    map.insert(key, Value::Object(child));
                    idx = next;
                } else {
                    map.insert(key, Value::Null);
                }
            } else {
                map.insert(key, parse_scalar(rest));
            }
        }
        (map, idx)
    }

    fn parse_list(
        lines: &[(usize, String)],
        mut idx: usize,
        parent_indent: usize,
    ) -> (Vec<Value>, usize) {
        let mut out = Vec::new();
        while idx < lines.len() {
            let (indent, line) = &lines[idx];
            if *indent <= parent_indent || !line.starts_with('-') {
                break;
            }
            let item = line.trim_start_matches('-').trim();
            out.push(parse_scalar(item));
            idx += 1;
        }
        (out, idx)
    }

    fn parse_scalar(raw: &str) -> Value {
        let value = raw.trim();
        if value.is_empty() || value == "null" || value == "~" {
            return Value::Null;
        }
        if value == "true" || value == "True" {
            return Value::Bool(true);
        }
        if value == "false" || value == "False" {
            return Value::Bool(false);
        }
        if (value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\''))
        {
            return Value::String(value[1..value.len() - 1].to_string());
        }
        if value.starts_with('[') && value.ends_with(']') {
            let inner = &value[1..value.len() - 1];
            if inner.trim().is_empty() {
                return Value::Array(Vec::new());
            }
            return Value::Array(
                inner
                    .split(',')
                    .map(|part| parse_scalar(part.trim()))
                    .collect(),
            );
        }
        if let Ok(n) = value.parse::<i64>() {
            return Value::Number(n.into());
        }
        if let Ok(f) = value.parse::<f64>() {
            return serde_json::Number::from_f64(f)
                .map(Value::Number)
                .unwrap_or(Value::Null);
        }
        Value::String(value.to_string())
    }

    pub trait MapExt {
        fn get_path(&self, path: &str) -> Option<&Value>;
        fn get_path_map(&self, path: &str) -> Option<Map>;
    }

    impl MapExt for Map {
        fn get_path(&self, path: &str) -> Option<&Value> {
            let mut parts = path.split('.');
            let first = parts.next()?;
            let mut cur = self.get(first)?;
            for part in parts {
                let obj = cur.as_object()?;
                cur = obj.get(part)?;
            }
            Some(cur)
        }

        fn get_path_map(&self, path: &str) -> Option<Map> {
            self.get_path(path)?.as_object().cloned()
        }
    }
}

use serde_yaml_subset::MapExt;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_and_validates_enums() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("demo").join("SKILL.md");
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(
            &path,
            "---\nname: Demo\ndescription: A demo\ntrust_level: trusted\nskill_policy:\n  use_mode: candidate_hint\n  injection: pointer_preferred\nrouting:\n  risk:\n    destructive: true\n---\n# Body\n",
        )
        .expect("write");
        let meta = load_skill_metadata(&path).expect("metadata");
        assert_eq!(meta.name, "Demo");
        assert_eq!(meta.description, "A demo");
        assert_eq!(meta.use_mode, "candidate_hint");
        assert_eq!(meta.injection, "pointer_preferred");
        assert!(meta.risk_destructive);
        assert_eq!(meta.lifecycle_state, "active");
    }

    #[test]
    fn invalid_enum_skips_skill() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("demo.md");
        fs::write(&path, "---\nname: demo\ntrust_level: unknown\n---\nbody\n").expect("write");
        assert!(load_skill_metadata(&path).is_none());
    }
}
