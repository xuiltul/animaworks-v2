//! v1 `core/voice/front_conversation.py` 43-153: memory snippets for the
//! voice front lane. VO3c-1a ports the read-only memory helpers only.

use regex::Regex;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

const MEMORY_TEXT_JA: [&str; 5] = [
    "## 最近の出来事 ({filename})\n{body}",
    "## 知っていること ({filename})\n{body}",
    "（記憶はまだない）",
    "（「{query}」に関する記憶は見つからなかった）",
    "（記憶の読み取りに失敗した）",
];

fn episode_date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}\.md$").expect("valid episode date regex"))
}

fn noise_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::RegexBuilder::new(r"^#+ Raw notes.*$\n?")
            .multi_line(true)
            .build()
            .expect("valid noise line regex")
    })
}

fn frontmatter_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n---(?:\r?\n|$)").expect("valid frontmatter regex"))
}

fn io_err(err: std::io::Error) -> String {
    err.to_string()
}

/// v1 `_read_memory_file`: read safely, limiting large files to their final 200 KiB.
pub fn read_memory_file(path: &Path) -> Result<String, String> {
    let metadata = fs::metadata(path).map_err(io_err)?;
    let mut text = if metadata.len() > 1024 * 1024 {
        let mut file = File::open(path).map_err(io_err)?;
        file.seek(SeekFrom::End(-(200 * 1024))).map_err(io_err)?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).map_err(io_err)?;
        String::from_utf8_lossy(&buf).into_owned()
    } else {
        let bytes = fs::read(path).map_err(io_err)?;
        let text = String::from_utf8(bytes).map_err(|err| err.to_string())?;
        // Python's text-mode read uses universal newlines.
        if text.contains('\r') {
            text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            text
        }
    };
    if text.starts_with("---")
        && let Some(found) = frontmatter_end_re().find(&text[3..])
    {
        text = text[3 + found.end()..].to_string();
    }
    Ok(text.trim().to_string())
}

fn collect_md_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(io_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io_err)?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type().map_err(io_err)?;
        if file_type.is_dir() {
            collect_md_files(&path, out)?;
        } else if file_type.is_file() && entry.file_name().to_string_lossy().ends_with(".md") {
            out.push(path);
        }
    }
    Ok(())
}

fn relative_parts_contains(path: &Path, base: &Path, part: &str) -> bool {
    path.strip_prefix(base)
        .map(|rel| {
            rel.components()
                .any(|component| component.as_os_str() == part)
        })
        .unwrap_or(false)
}

/// v1 `_memory_files`: searchable memory files, excluding archived knowledge.
pub fn memory_files(anima_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for scope in ["knowledge", "episodes", "procedures"] {
        let scope_dir = anima_dir.join(scope);
        if !scope_dir.is_dir() {
            continue;
        }
        let start = files.len();
        collect_md_files(&scope_dir, &mut files)?;
        if scope == "knowledge" {
            let mut kept = Vec::with_capacity(files.len() - start);
            for path in files.drain(start..) {
                if !relative_parts_contains(&path, &scope_dir, "archive") {
                    kept.push(path);
                }
            }
            files.extend(kept);
        }
    }
    Ok(files)
}

fn file_name_string(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn take_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn casefold(text: &str) -> String {
    text.to_lowercase()
}

struct MemoryMatch {
    count: usize,
    path: PathBuf,
    text: String,
    position: usize,
    mtime: SystemTime,
}

fn read_memory_snippets_inner(
    anima_dir: &Path,
    query: &str,
    max_chars: usize,
    page: usize,
) -> Result<String, ()> {
    let clean_query = query.trim();
    if clean_query.is_empty() {
        let mut sections: Vec<String> = Vec::new();
        let episodes_dir = anima_dir.join("episodes");
        let mut episodes = Vec::new();
        if episodes_dir.is_dir() {
            collect_md_files(&episodes_dir, &mut episodes).map_err(|_| ())?;
        }
        episodes.sort_by(|a, b| {
            let a_name = file_name_string(a);
            let b_name = file_name_string(b);
            let a_date = episode_date_re().is_match(&a_name);
            let b_date = episode_date_re().is_match(&b_name);
            b_date.cmp(&a_date).then_with(|| b_name.cmp(&a_name))
        });
        if let Some(episode) = episodes.first() {
            let episode_text = read_memory_file(episode).map_err(|_| ())?;
            let episode_chars: Vec<char> = episode_text.chars().collect();
            let len = episode_chars.len() as i64;
            let episode_limit = (max_chars as f64 * 0.6) as i64;
            if episode_limit <= 0 {
                return Err(());
            }
            let windows = ((len + episode_limit - 1) / episode_limit).max(1);
            let page_offset = (page % windows as usize) as i64;
            let end = (len - page_offset * episode_limit).clamp(0, len) as usize;
            let start = (end as i64 - episode_limit).max(0) as usize;
            let body: String = episode_chars[start..end].iter().collect();
            let filename = file_name_string(episode);
            sections.push(format!("## 最近の出来事 ({filename})\n{body}"));
        }

        let knowledge_dir = anima_dir.join("knowledge");
        let mut knowledge_files = Vec::new();
        if knowledge_dir.is_dir() {
            collect_md_files(&knowledge_dir, &mut knowledge_files).map_err(|_| ())?;
            knowledge_files
                .retain(|path| !relative_parts_contains(path, &knowledge_dir, "archive"));
            let mut keyed: Vec<(SystemTime, PathBuf)> = Vec::with_capacity(knowledge_files.len());
            for path in knowledge_files {
                let mtime = fs::metadata(&path)
                    .map_err(|_| ())?
                    .modified()
                    .map_err(|_| ())?;
                keyed.push((mtime, path));
            }
            keyed.sort_by_key(|item| std::cmp::Reverse(item.0));
            knowledge_files = keyed.into_iter().map(|(_, path)| path).collect();
        }
        if !knowledge_files.is_empty() {
            let offset = (page % knowledge_files.len()) * 3 % knowledge_files.len();
            knowledge_files.rotate_left(offset);
        }
        for knowledge in knowledge_files.iter().take(3) {
            let body = read_memory_file(knowledge).map_err(|_| ())?;
            let body = take_chars(&body, 200);
            let filename = file_name_string(knowledge);
            sections.push(format!("## 知っていること ({filename})\n{body}"));
        }
        let result = if sections.is_empty() {
            MEMORY_TEXT_JA[2].to_string()
        } else {
            sections.join("\n\n")
        };
        return Ok(take_chars(&result, max_chars));
    }

    let terms: Vec<String> = casefold(clean_query)
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let mut matches: Vec<MemoryMatch> = Vec::new();
    for path in memory_files(anima_dir).map_err(|_| ())? {
        let text = read_memory_file(&path).map_err(|_| ())?;
        let text = noise_line_re().replace_all(&text, "").into_owned();
        let folded = casefold(&text);
        let mut positions = Vec::new();
        for term in &terms {
            if let Some(byte_pos) = folded.find(term) {
                positions.push(folded[..byte_pos].chars().count());
            }
        }
        if positions.is_empty() {
            continue;
        }
        let count: usize = terms.iter().map(|term| folded.matches(term).count()).sum();
        let position = *positions.iter().min().unwrap_or(&0);
        let mtime = fs::metadata(&path)
            .map_err(|_| ())?
            .modified()
            .map_err(|_| ())?;
        matches.push(MemoryMatch {
            count,
            path,
            text,
            position,
            mtime,
        });
    }
    if matches.is_empty() {
        let message = format!("（「{}」に関する記憶は見つからなかった）", clean_query);
        return Ok(take_chars(&message, max_chars));
    }
    matches.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.count.cmp(&a.count)));
    let mut sections = Vec::new();
    for matched in matches.iter().take(4) {
        let chars: Vec<char> = matched.text.chars().collect();
        let start = matched.position.saturating_sub(300);
        let end = (matched.position + 300).min(chars.len());
        let snippet: String = chars[start..end].iter().collect();
        let relative = matched
            .path
            .strip_prefix(anima_dir)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| matched.path.to_string_lossy().into_owned());
        sections.push(format!("## {relative}\n{snippet}"));
    }
    Ok(take_chars(&sections.join("\n\n"), max_chars))
}

/// v1 `read_memory_snippets`: recent or keyword-matched memory snippets.
/// `page` (empty query only) walks backwards through the latest episode and
/// rotates the knowledge picks.
pub fn read_memory_snippets(
    anima_dir: &Path,
    query: &str,
    max_chars: usize,
    page: usize,
) -> String {
    match read_memory_snippets_inner(anima_dir, query, max_chars, page) {
        Ok(result) => result,
        Err(()) => take_chars(MEMORY_TEXT_JA[4], max_chars),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;
    use std::time::{Duration, UNIX_EPOCH};
    use tempfile::TempDir;

    fn write_memory(dir: &Path, relative: &str, content: &str, mtime_secs: u64) -> PathBuf {
        let path = dir.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
        let file = File::open(&path).unwrap();
        file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(mtime_secs)))
            .unwrap();
        path
    }

    #[test]
    fn empty_memory_reports_no_memory() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(
            read_memory_snippets(tmp.path(), "  ", 1800, 0),
            "（記憶はまだない）"
        );
    }

    #[test]
    fn no_match_reports_query_and_truncates() {
        let tmp = TempDir::new().unwrap();
        write_memory(tmp.path(), "knowledge/a.md", "hello", 10);
        assert_eq!(
            read_memory_snippets(tmp.path(), " missing ", 1800, 0),
            "（「missing」に関する記憶は見つからなかった）"
        );
        assert_eq!(
            read_memory_snippets(tmp.path(), " missing ", 4, 0),
            "（「mi"
        );
    }

    #[test]
    fn reads_frontmatter_and_strips_noise_lines() {
        let tmp = TempDir::new().unwrap();
        write_memory(
            tmp.path(),
            "knowledge/note.md",
            "---\ntitle: x\n---\n## Raw notes: ignore me\nAlpha Beta\n",
            10,
        );
        assert_eq!(
            read_memory_snippets(tmp.path(), "alpha beta", 1800, 0),
            "## knowledge/note.md\nAlpha Beta"
        );
    }

    #[test]
    fn empty_query_formats_latest_episode_and_knowledge() {
        let tmp = TempDir::new().unwrap();
        write_memory(tmp.path(), "episodes/2026-12-20.md", "today body", 20);
        write_memory(tmp.path(), "episodes/2026-12-19.md", "old body", 19);
        write_memory(tmp.path(), "episodes/recovered_1.md", "recovered", 21);
        write_memory(tmp.path(), "knowledge/k1.md", "knowledge one", 11);
        write_memory(tmp.path(), "knowledge/k2.md", "knowledge two", 12);
        write_memory(tmp.path(), "knowledge/archive/k3.md", "archived", 13);
        assert_eq!(
            read_memory_snippets(tmp.path(), "", 1800, 0),
            "## 最近の出来事 (2026-12-20.md)\ntoday body\n\n## 知っていること (k2.md)\nknowledge two\n\n## 知っていること (k1.md)\nknowledge one"
        );
    }
    #[test]
    fn large_file_reads_only_last_200_kib_lossily() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("big.md");
        let marker = "TAIL_MARKER";
        let body = "x".repeat(1_050_000 - marker.len()) + marker;
        assert!(body.len() > 1024 * 1024);
        fs::write(&path, body.as_bytes()).unwrap();
        let read = read_memory_file(&path).unwrap();
        assert!(read.ends_with(marker));
        assert_eq!(read.len(), 200 * 1024);
        assert!(read.starts_with('x'));
    }
}
