//! M1a: the Web UI memory tab's file routes, ported from v1 `server/routes/memory_routes.py`
//! 113-233 (episodes, episode calendar, knowledge and procedures). Read-only: the preview
//! serves them on production DATA.
use super::*;
use crate::rt::internal_api::validation;
use crate::rt::memory::frontmatter::parse_frontmatter;
use chrono::Datelike;
use std::collections::{HashMap, HashSet};
use std::path::Path as FsPath;
use std::sync::OnceLock;

type Reply = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn anima_dir(root: &FsPath, name: &str) -> PathBuf {
    // v1: `request.app.state.animas_dir / name`, then `.exists()`.
    crate::rt::paths::animas_dir_in(root).join(name)
}

/// v1 `MemoryManager.list_*_files`: stems of `_glob_host_readable(dir, "*.md")`, sorted by the
/// canonical path (reverse for episodes), after the host deny roots.
fn list_stems(root: &FsPath, anima_dir: &FsPath, sub: &str, reverse: bool) -> Vec<String> {
    crate::rt::prompt::readers::host_readable_glob_md(
        &anima_dir.join(sub),
        anima_dir,
        root,
        reverse,
    )
    .into_iter()
    .filter_map(|path| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
    })
    .collect()
}

/// Python `Path.read_text(encoding="utf-8")`: strict UTF-8 and universal newlines. The error is
/// the text of `str(exc)` for the OSError or UnicodeDecodeError v1 reports.
pub(crate) fn py_read_text(path: &FsPath) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|err| crate::rt::settings_store::python_os_error(&err, path))?;
    let text =
        String::from_utf8(bytes).map_err(|err| py_utf8_error(err.as_bytes(), err.utf8_error()))?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// CPython's UnicodeDecodeError text for the strict UTF-8 codec. Rust and CPython both report
/// the maximal invalid subpart, so `error_len` gives CPython's end position.
fn py_utf8_error(bytes: &[u8], err: std::str::Utf8Error) -> String {
    let start = err.valid_up_to();
    let (end, reason) = match err.error_len() {
        None => (bytes.len(), "unexpected end of data"),
        Some(len) => {
            let lead = bytes[start];
            let invalid_start = (0x80..=0xC1).contains(&lead) || lead >= 0xF5;
            (
                start + len,
                if invalid_start {
                    "invalid start byte"
                } else {
                    "invalid continuation byte"
                },
            )
        }
    };
    if end - start == 1 {
        format!(
            "'utf-8' codec can't decode byte 0x{:02x} in position {start}: {reason}",
            bytes[start]
        )
    } else {
        format!(
            "'utf-8' codec can't decode bytes in position {start}-{}: {reason}",
            end - 1
        )
    }
}

async fn blocking<F>(job: F) -> Reply
where
    F: FnOnce() -> Reply + Send + 'static,
{
    tokio::task::spawn_blocking(job).await.unwrap_or_else(|_| {
        Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "internal error"})),
        ))
    })
}

fn list_route(root: PathBuf, name: String, sub: &'static str, reverse: bool) -> Reply {
    let dir = anima_dir(&root, &name);
    if !dir.exists() {
        return Err(api::not_found(&name));
    }
    Ok(Json(
        json!({"files": list_stems(&root, &dir, sub, reverse)}),
    ))
}

/// v1 get_episode / get_knowledge / get_procedure: `<dir>/<key>.md`, `exists()` then
/// `read_text()`. v1 does not apply the host deny roots on this path; neither does this port.
fn file_route(
    root: PathBuf,
    name: String,
    sub: &'static str,
    key: String,
    key_field: &'static str,
    missing: &'static str,
) -> Reply {
    let dir = anima_dir(&root, &name);
    if !dir.exists() {
        return Err(api::not_found(&name));
    }
    let path = dir.join(sub).join(format!("{key}.md"));
    if !path.exists() {
        return Err((StatusCode::NOT_FOUND, Json(json!({"detail": missing}))));
    }
    match py_read_text(&path) {
        Ok(content) => Ok(Json(json!({key_field: key, "content": content}))),
        Err(err) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("Failed to read file: {err}")})),
        )),
    }
}

pub(crate) async fn list_episodes(State(a): State<Shared>, Path(name): Path<String>) -> Reply {
    let root = a.root.clone();
    blocking(move || list_route(root, name, "episodes", true)).await
}

pub(crate) async fn list_knowledge(State(a): State<Shared>, Path(name): Path<String>) -> Reply {
    let root = a.root.clone();
    blocking(move || list_route(root, name, "knowledge", false)).await
}

pub(crate) async fn list_procedures(State(a): State<Shared>, Path(name): Path<String>) -> Reply {
    let root = a.root.clone();
    blocking(move || list_route(root, name, "procedures", false)).await
}

pub(crate) async fn get_episode(
    State(a): State<Shared>,
    Path((name, date)): Path<(String, String)>,
) -> Reply {
    let root = a.root.clone();
    blocking(move || file_route(root, name, "episodes", date, "date", "Episode not found")).await
}

pub(crate) async fn get_knowledge(
    State(a): State<Shared>,
    Path((name, topic)): Path<(String, String)>,
) -> Reply {
    let root = a.root.clone();
    blocking(move || {
        file_route(
            root,
            name,
            "knowledge",
            topic,
            "topic",
            "Knowledge not found",
        )
    })
    .await
}

pub(crate) async fn get_procedure(
    State(a): State<Shared>,
    Path((name, proc_name)): Path<(String, String)>,
) -> Reply {
    let root = a.root.clone();
    blocking(move || {
        file_route(
            root,
            name,
            "procedures",
            proc_name,
            "name",
            "Procedure not found",
        )
    })
    .await
}

/// v1 `GET /animas/{name}/conversation` (`memory_routes.py` 234-271): the current default
/// conversation state, with its turn content and summary preview truncated for display.
pub(crate) async fn get_conversation(State(a): State<Shared>, Path(name): Path<String>) -> Reply {
    let root = a.root.clone();
    blocking(move || conversation(root, name)).await
}

fn conversation(root: PathBuf, name: String) -> Reply {
    let dir = anima_dir(&root, &name);
    if !dir.exists() {
        return Err(api::not_found(&name));
    }
    let model_config = crate::rt::config::load_model_config_in(&root, &dir)
        .map_err(|_| api::fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))?;
    let helper: crate::rt::memory::conversation::HelperLlm =
        Arc::new(|_| Box::pin(async { Ok::<String, anyhow::Error>(String::new()) }));
    let conv = crate::rt::memory::conversation::memory::ConversationMemory::new(
        &dir,
        model_config,
        "default",
        helper,
    );
    let state = conv.load();
    let has_summary = !state.compressed_summary.is_empty();
    let summary_preview: String = state.compressed_summary.chars().take(300).collect();
    let turns: Vec<Value> = state
        .turns
        .iter()
        .map(|turn| {
            let content = if turn.content.chars().count() > 200 {
                format!("{}...", turn.content.chars().take(200).collect::<String>())
            } else {
                turn.content.clone()
            };
            json!({
                "role": turn.role,
                "content": content,
                "timestamp": turn.timestamp,
                "token_estimate": turn.token_estimate,
            })
        })
        .collect();
    Ok(Json(json!({
        "anima": name,
        "total_turn_count": state.total_turn_count(),
        "raw_turns": state.turns.len(),
        "compressed_turn_count": state.compressed_turn_count,
        "has_summary": has_summary,
        "summary_preview": if has_summary { summary_preview } else { String::new() },
        "total_token_estimate": state.total_token_estimate(),
        "turns": turns,
    })))
}

fn collect_md_paths(dir: &FsPath, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // v1 `Path.rglob("*.md")` walks directories without following symlinks; symlinks to
        // files are yielded and checked with `is_file()` (which follows) later.
        if file_type.is_dir() {
            collect_md_paths(&path, out);
        } else if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".md"))
        {
            out.push(path);
        }
    }
}

fn relative_component_key(source_dir: &FsPath, path: &FsPath) -> Vec<String> {
    path.strip_prefix(source_dir)
        .unwrap_or(path)
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// Python `Path.with_suffix("")` on on-disk POSIX paths: strip the final extension, but a
/// leading-dot-only name such as `.md` has no suffix.
fn without_md_suffix(rel: &FsPath) -> String {
    let components: Vec<String> = rel
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let mut components = components;
    if let Some(last) = components.last_mut()
        && let Some(dot) = last.rfind('.')
        && dot > 0
    {
        last.truncate(dot);
    }
    components.join("/")
}

fn python_stem(path: &FsPath) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[..dot].to_string(),
        _ => name,
    }
}

/// v1 `datetime.fromtimestamp(st_mtime, tz=get_app_timezone()).isoformat()`: CPython rounds
/// the float `st_mtime` to the microsecond (half-even), so do not truncate the nanoseconds.
fn mtime_iso(path: &FsPath) -> Option<String> {
    crate::rt::state::py_mtime_iso(path)
}

fn wikilink_matches(content: &str) -> Vec<String> {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE
        .get_or_init(|| regex::Regex::new(r"\[\[([^\]|]+)(?:\|[^\]]+)?\]\]").expect("valid regex"));
    re.captures_iter(content)
        .filter_map(|captures| captures.get(1).map(|m| m.as_str().to_string()))
        .collect()
}

/// v1 `GET /animas/{name}/memory/graph` (`memory_routes.py` 320-329, `_build_explicit_graph`
/// 73-107): map Markdown wikilinks in knowledge and procedures to visible nodes.
pub(crate) async fn memory_graph(State(a): State<Shared>, Path(name): Path<String>) -> Reply {
    let root = a.root.clone();
    blocking(move || explicit_graph(root, name)).await
}

fn explicit_graph(root_dir: PathBuf, name: String) -> Reply {
    let dir = anima_dir(&root_dir, &name);
    if !dir.exists() {
        return Err(api::not_found(&name));
    }
    let root = std::fs::canonicalize(&dir).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "internal error"})),
        )
    })?;
    let mut node_ids: Vec<String> = Vec::new();
    let mut nodes: Vec<Value> = Vec::new();
    let mut links: Vec<Vec<String>> = Vec::new();
    let mut stems: HashMap<String, String> = HashMap::new();
    let mut known: HashSet<String> = HashSet::new();
    for memory_type in ["knowledge", "procedures"] {
        let source_dir = root.join(memory_type);
        let mut paths = Vec::new();
        collect_md_paths(&source_dir, &mut paths);
        paths.sort_by_key(|path| relative_component_key(&source_dir, path));
        for path in paths {
            let resolved = match std::fs::canonicalize(&path) {
                Ok(resolved) => resolved,
                Err(_) => continue,
            };
            if !resolved.starts_with(&root) || !path.is_file() {
                continue;
            }
            let Ok(content) = py_read_text(&path) else {
                continue;
            };
            let Some(rel) = path.strip_prefix(&source_dir).ok() else {
                continue;
            };
            let rel_key = without_md_suffix(rel);
            let node_id = if memory_type == "knowledge" {
                rel_key
            } else {
                format!("procedures:{rel_key}")
            };
            let (meta, _) = parse_frontmatter(&content);
            let created_at = match meta.get("created_at") {
                None | Some(Value::Null) => {
                    mtime_iso(&path).map(Value::String).unwrap_or(Value::Null)
                }
                Some(value) => value.clone(),
            };
            let updated_at = meta.get("updated_at").cloned().unwrap_or(Value::Null);
            let confidence = meta.get("confidence").cloned().unwrap_or(Value::Null);
            let source_episodes = meta
                .get("source_episodes")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let stem = python_stem(&path);
            stems.entry(stem.clone()).or_insert_with(|| node_id.clone());
            known.insert(node_id.clone());
            node_ids.push(node_id.clone());
            nodes.push(json!({
                "id": node_id,
                "memory_type": memory_type,
                "stem": stem,
                "created_at": created_at,
                "updated_at": updated_at,
                "confidence": confidence,
                "source_episodes": source_episodes,
            }));
            links.push(wikilink_matches(&content));
        }
    }
    let mut edges: Vec<Value> = Vec::new();
    for (index, source) in node_ids.iter().enumerate() {
        let mut seen: HashSet<String> = HashSet::new();
        for raw in &links[index] {
            let trimmed = raw.trim();
            let key = trimmed.strip_suffix(".md").unwrap_or(trimmed);
            let target = if known.contains(key) {
                Some(key.to_string())
            } else {
                stems.get(key).cloned()
            };
            let Some(target) = target else {
                continue;
            };
            if target == *source || !seen.insert(target.clone()) {
                continue;
            }
            edges.push(json!({
                "source": source,
                "target": target,
                "link_type": "explicit",
                "similarity": 1.0,
            }));
        }
    }
    Ok(Json(json!({
        "nodes": nodes,
        "edges": edges,
        "partial": true,
        "edges_capped": false,
    })))
}

/// v1 `episode_calendar` (memory_routes.py 123-156): `year: int = Query(..., ge=1, le=9999)`,
/// `month: int = Query(..., ge=1, le=12)`. FastAPI validates both before the handler runs.
pub(crate) async fn episode_calendar(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: axum::extract::Request,
) -> Reply {
    let params = crate::web::raw_query_params(req.uri().query());
    let mut errors: Vec<Value> = Vec::new();
    let mut field = |key: &str, le: i64| -> i64 {
        match params.get(key) {
            None => {
                let missing = validation::query_missing(key);
                if let Some(items) = missing.body.get("detail").and_then(Value::as_array) {
                    errors.extend(items.iter().cloned());
                }
                0
            }
            Some(raw) => match validation::query_int(Some(raw), key, 0, 1, le) {
                Ok(value) => value,
                Err(mut items) => {
                    errors.append(&mut items);
                    0
                }
            },
        }
    };
    let year = field("year", 9999);
    let month = field("month", 12);
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(validation::validation_body(errors)),
        ));
    }
    let root = a.root.clone();
    blocking(move || calendar(root, name, year as i32, month as u32)).await
}

fn calendar(root: PathBuf, name: String, year: i32, month: u32) -> Reply {
    let dir = anima_dir(&root, &name);
    if !dir.exists() {
        return Err(api::not_found(&name));
    }
    let episode_dates: std::collections::HashSet<String> =
        list_stems(&root, &dir, "episodes", true)
            .into_iter()
            .collect();
    let first = chrono::NaiveDate::from_ymd_opt(year, month, 1).expect("validated year and month");
    let next = if month == 12 {
        chrono::NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(year, month + 1, 1)
    }
    .expect("next month");
    let episodes_dir = dir.join("episodes");
    let mut days = Vec::new();
    let mut day = first;
    while day < next {
        let episode_date = format!("{:04}-{:02}-{:02}", day.year(), day.month(), day.day());
        let mut has_episode = episode_dates.contains(&episode_date);
        let mut size_bytes = 0u64;
        if has_episode {
            match std::fs::metadata(episodes_dir.join(format!("{episode_date}.md"))) {
                Ok(meta) => size_bytes = meta.len(),
                Err(_) => has_episode = false,
            }
        }
        days.push(json!({
            "date": episode_date,
            "has_episode": has_episode,
            "size_bytes": size_bytes,
        }));
        day = day.succ_opt().expect("day within range");
    }
    Ok(Json(json!({"year": year, "month": month, "days": days})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_errors_match_cpython_text() {
        let cases: &[(&[u8], &str)] = &[
            (
                b"\xff",
                "'utf-8' codec can't decode byte 0xff in position 0: invalid start byte",
            ),
            (
                b"ab\x80",
                "'utf-8' codec can't decode byte 0x80 in position 2: invalid start byte",
            ),
            (
                b"\xe3\x41",
                "'utf-8' codec can't decode byte 0xe3 in position 0: invalid continuation byte",
            ),
            (
                b"\xe3\x81\x41",
                "'utf-8' codec can't decode bytes in position 0-1: invalid continuation byte",
            ),
            (
                b"x\xe3\x81",
                "'utf-8' codec can't decode bytes in position 1-2: unexpected end of data",
            ),
            (
                b"\xe0\x80\x80",
                "'utf-8' codec can't decode byte 0xe0 in position 0: invalid continuation byte",
            ),
        ];
        for (bytes, want) in cases {
            let err = std::str::from_utf8(bytes).unwrap_err();
            assert_eq!(py_utf8_error(bytes, err), *want);
        }
    }

    #[test]
    fn read_text_uses_universal_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.md");
        std::fs::write(&path, b"a\r\nb\rc\n").unwrap();
        assert_eq!(py_read_text(&path).unwrap(), "a\nb\nc\n");
    }
}
