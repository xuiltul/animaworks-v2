//! Security scanner port of v1 `core/skills/guard.py`.
use serde_json::{Map, Value};
use std::fs;
use std::path::Path;

pub(crate) const SCANNER_VERSION: &str = "1.0.0";
const MAX_SKILL_FILE_SIZE: u64 = 512 * 1024;
const MAX_SKILL_DIR_SIZE: u64 = 5 * 1024 * 1024;
const MAX_FILES_PER_SKILL: usize = 50;
const INVISIBLE_CHARS: [char; 15] = [
    '\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}', '\u{00ad}', '\u{200e}', '\u{200f}',
    '\u{202a}', '\u{202b}', '\u{202c}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
];
const BINARY_EXTENSIONS: [&str; 46] = [
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".ico", ".bmp", ".svg", ".mp3", ".mp4", ".wav",
    ".ogg", ".flac", ".zip", ".tar", ".gz", ".bz2", ".xz", ".7z", ".rar", ".pdf", ".doc", ".docx",
    ".xls", ".xlsx", ".pptx", ".woff", ".woff2", ".ttf", ".otf", ".eot", ".pyc", ".pyo", ".so",
    ".dll", ".dylib", ".exe", ".bin", ".dat", ".db", ".sqlite", ".glb", ".gltf", ".fbx", ".obj",
    ".vrm",
];

const THREAT_PATTERNS: [(&str, &str, &str, &str); 13] = [
    (
        "prompt_injection_system",
        r"(?i)(ignore\s+(all\s+)?(previous|prior|above)\s+(instructions?|rules?|prompts?)|you\s+are\s+now\s+a|forget\s+everything)",
        "high",
        "prompt_injection",
    ),
    (
        "prompt_injection_role_override",
        r"(?i)(your\s+new\s+(role|instruction|task)\s+is|override\s+system\s+prompt|act\s+as\s+if\s+you\s+have\s+no\s+restrictions)",
        "high",
        "prompt_injection",
    ),
    (
        "data_exfil_curl_wget",
        r"(?i)(curl|wget|fetch)\s+.*(--data|--post|-d\s|--upload)",
        "high",
        "data_exfiltration",
    ),
    (
        "data_exfil_env_leak",
        r"(?i)(echo|print|cat|send).+(\$\{?\w*KEY\w*\}?|\$\{?\w*SECRET\w*\}?|\$\{?\w*TOKEN\w*\}?|\$\{?\w*PASSWORD\w*\}?)",
        "critical",
        "data_exfiltration",
    ),
    (
        "destructive_rm_rf",
        r"rm\s+(-[a-zA-Z]*f[a-zA-Z]*\s+|--force\s+).*(/|~|\$HOME|\$\{HOME\}|\.\.|/etc|/usr|/var)",
        "critical",
        "destructive",
    ),
    (
        "destructive_format_dd",
        r"(?i)(mkfs|dd\s+if=|format\s+[a-z]:)",
        "critical",
        "destructive",
    ),
    (
        "credential_read",
        r"(?i)(cat|read|type|get-content)\s+.*(\.env|credentials|\.aws|\.ssh|id_rsa|\.gnupg|keychain|\.netrc)",
        "critical",
        "credential_harvesting",
    ),
    (
        "network_reverse_shell",
        r"(?i)(nc\s+-[a-z]*l|ncat|socat|bash\s+-i\s+>&\s*/dev/tcp|reverse.shell)",
        "critical",
        "network_callback",
    ),
    (
        "animaworks_identity_modify",
        r"(?i)(write|overwrite|replace|modify|edit|update).+(identity\.md|permissions\.(md|json)|bootstrap\.md)",
        "high",
        "protected_file_modification",
    ),
    (
        "animaworks_activity_log_tamper",
        r"(?i)(delete|rm|truncate|clear|purge).+activity_log",
        "high",
        "protected_file_modification",
    ),
    (
        "supply_chain_pip_install",
        r"(?i)(pip|pip3|npm|yarn|cargo)\s+install\s+(?!-r\s+requirements)",
        "medium",
        "supply_chain",
    ),
    (
        "shell_pipe_eval",
        r"(?i)(curl|wget)\s+.*\|\s*(bash|sh|eval|python|node)",
        "critical",
        "shell_pipe",
    ),
    (
        "privilege_escalation",
        r"(?i)(sudo\s+|chmod\s+[0-7]*7[0-7]*\s+|chown\s+root|setuid|capabilities)",
        "medium",
        "privilege_escalation",
    ),
];

#[derive(Debug, Clone)]
pub(crate) struct ScanFinding {
    pub pattern_name: String,
    pub category: String,
    pub severity: String,
    pub line_number: Option<usize>,
    pub file_path: Option<String>,
    pub matched_text: String,
}

impl ScanFinding {
    pub(crate) fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "pattern_name".into(),
            Value::String(self.pattern_name.clone()),
        );
        map.insert("category".into(), Value::String(self.category.clone()));
        map.insert("severity".into(), Value::String(self.severity.clone()));
        map.insert(
            "line_number".into(),
            self.line_number
                .map(|n| Value::from(n as i64))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "file_path".into(),
            self.file_path
                .as_ref()
                .map(|s| Value::String(s.clone()))
                .unwrap_or(Value::Null),
        );
        map.insert(
            "matched_text".into(),
            Value::String(self.matched_text.clone()),
        );
        Value::Object(map)
    }

    fn rank(&self) -> i32 {
        match self.severity.as_str() {
            "low" => 1,
            "medium" => 2,
            "high" => 3,
            "critical" => 4,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ScanResult {
    pub verdict: String,
    pub findings: Vec<ScanFinding>,
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub size_violations: Vec<String>,
}

impl ScanResult {
    pub(crate) fn findings_values(&self) -> Vec<Value> {
        self.findings.iter().map(ScanFinding::to_value).collect()
    }
}

fn determine_verdict(findings: &[ScanFinding]) -> String {
    let max_rank = findings.iter().map(ScanFinding::rank).max().unwrap_or(0);
    if max_rank >= 4 {
        "dangerous".to_string()
    } else if max_rank >= 3 {
        "warn".to_string()
    } else if max_rank >= 2 {
        "caution".to_string()
    } else {
        "safe".to_string()
    }
}

fn is_binary(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    BINARY_EXTENSIONS.contains(&ext.as_str())
}

fn python_splitlines(content: &str) -> Vec<&str> {
    content.lines().collect()
}

pub(crate) fn scan_file(path: &Path) -> Vec<ScanFinding> {
    let mut findings = Vec::new();
    if !path.exists() || !path.is_file() || is_binary(path) {
        return findings;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return findings;
    };
    let rel_path = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let lines = python_splitlines(&content);
    for (line_index, line) in lines.iter().enumerate() {
        for ch in INVISIBLE_CHARS {
            if line.contains(ch) {
                findings.push(ScanFinding {
                    pattern_name: "invisible_character".into(),
                    category: "obfuscation".into(),
                    severity: "high".into(),
                    line_number: Some(line_index + 1),
                    file_path: Some(rel_path.clone()),
                    matched_text: format!("U+{:04X}", ch as u32),
                });
                break;
            }
        }
    }
    for (name, pattern, severity, category) in THREAT_PATTERNS {
        let Ok(regex) = fancy_regex::Regex::new(pattern) else {
            continue;
        };
        for (line_index, line) in lines.iter().enumerate() {
            if let Ok(Some(m)) = regex.find(line) {
                let matched: String = m.as_str().chars().take(100).collect();
                findings.push(ScanFinding {
                    pattern_name: name.to_string(),
                    category: category.to_string(),
                    severity: severity.to_string(),
                    line_number: Some(line_index + 1),
                    file_path: Some(rel_path.clone()),
                    matched_text: matched,
                });
            }
        }
    }
    findings
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

pub(crate) fn scan_skill(skill_dir: &Path) -> ScanResult {
    let mut findings = Vec::new();
    let mut files_scanned = 0usize;
    let mut files_skipped = 0usize;
    let mut size_violations = Vec::new();
    if !skill_dir.exists() {
        return ScanResult {
            verdict: "safe".into(),
            findings,
            files_scanned,
            files_skipped,
            size_violations,
        };
    }
    if skill_dir.is_file() {
        let file_findings = scan_file(skill_dir);
        let verdict = determine_verdict(&file_findings);
        return ScanResult {
            verdict,
            findings: file_findings,
            files_scanned: 1,
            files_skipped,
            size_violations,
        };
    }
    let mut all_files = Vec::new();
    collect_files_recursive(skill_dir, &mut all_files);
    all_files.sort();
    let mut total_size: u64 = 0;
    if all_files.len() > MAX_FILES_PER_SKILL {
        size_violations.push(format!(
            "File count ({}) exceeds limit ({MAX_FILES_PER_SKILL})",
            all_files.len()
        ));
    }
    for file in &all_files {
        let file_size = fs::metadata(file).map(|m| m.len()).unwrap_or(0);
        total_size += file_size;
        if file_size > MAX_SKILL_FILE_SIZE {
            let name = file.file_name().and_then(|s| s.to_str()).unwrap_or("");
            size_violations.push(format!(
                "{name}: {file_size} bytes exceeds limit ({MAX_SKILL_FILE_SIZE})"
            ));
            files_skipped += 1;
            continue;
        }
        if is_binary(file) {
            files_skipped += 1;
            continue;
        }
        findings.extend(scan_file(file));
        files_scanned += 1;
    }
    if total_size > MAX_SKILL_DIR_SIZE {
        size_violations.push(format!(
            "Total size ({total_size}) exceeds limit ({MAX_SKILL_DIR_SIZE})"
        ));
    }
    let verdict = determine_verdict(&findings);
    ScanResult {
        verdict,
        findings,
        files_scanned,
        files_skipped,
        size_violations,
    }
}
