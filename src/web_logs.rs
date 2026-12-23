//! v1 `server/routes/logs_routes.py` (L): the server log list, reads and tail stream.
//!
//! The search dirs are fixed at server start (`StaticConfig::log_dirs`, v1 `_LOG_SEARCH_DIRS`).
//! `rglob` follows CPython 3.12 `pathlib`: the root, then `Path.walk(follow_symlinks=False)`
//! top-down with each directory's children in `readdir` order (symlinked dirs are not entered),
//! each directory's `readdir` entries matched with `fnmatch` (case-sensitive, dotfiles
//! included), duplicates dropped. Rust `read_dir` uses the same `readdir` order.
//!
//! PdM first part: helpers, `GET /api/system/logs` and `GET /api/system/logs/{filename}`. Left
//! for the follow-up (see the handoff): `GET /api/system/logs/file/read`,
//! `GET /api/system/logs/stream`, the golden.

use std::path::{Path, PathBuf};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::Shared;

type Refusal = (StatusCode, Json<Value>);

fn bad(text: &str) -> Refusal {
    (StatusCode::BAD_REQUEST, Json(json!({"detail": text})))
}

/// v1 `_validate_filename`.
pub(crate) fn validate_filename(filename: &str) -> Result<(), Refusal> {
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return Err(bad("Invalid filename"));
    }
    if filename.starts_with('.') {
        return Err(bad("Invalid filename"));
    }
    Ok(())
}

/// v1 `_validate_file_ref`. `Path(file_ref).parts` never holds an empty part (pathlib folds
/// `a//b` and drops a trailing `/`), so only `..` is refused among the parts.
pub(crate) fn validate_file_ref(file_ref: &str) -> Result<(), Refusal> {
    let invalid = || bad("Invalid file reference");
    if file_ref.trim().is_empty() {
        return Err(invalid());
    }
    if file_ref.starts_with('/') {
        return Err(invalid());
    }
    if file_ref.split('/').any(|part| part == "..") {
        return Err(invalid());
    }
    if file_ref.starts_with('.') {
        return Err(invalid());
    }
    Ok(())
}

/// `readdir` order, like `os.scandir`.
fn scandir(dir: &Path) -> Vec<std::fs::DirEntry> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(Result::ok).collect(),
        Err(_) => Vec::new(),
    }
}

/// CPython 3.12 `_RecursiveWildcardSelector._iterate_directories`: the root, then for each
/// directory `Path.walk()` visits (top-down, a stack fed with reversed child dirs), its child
/// dirs in `readdir` order. Symlinks to dirs are not dirs here.
fn iterate_directories(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf()];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let children: Vec<PathBuf> = scandir(&dir)
            .into_iter()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect();
        out.extend(children.iter().cloned());
        stack.extend(children.into_iter().rev());
    }
    out
}

/// `fnmatch` of a pattern that is either a literal name or `*<suffix>` (the only two shapes
/// these routes pass to `rglob`); `*` matches any run, dotfiles included.
fn name_matches(name: &str, pattern: &str) -> bool {
    match pattern.strip_prefix('*') {
        Some(suffix) if !suffix.contains(['*', '?', '[']) => name.ends_with(suffix),
        _ if !pattern.contains(['*', '?', '[']) => name == pattern,
        _ => false,
    }
}

/// `Path(root).rglob(pattern)` for the two pattern shapes above.
fn rglob(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for dir in iterate_directories(root) {
        for entry in scandir(&dir) {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name_matches(name, pattern) {
                let path = dir.join(name);
                if seen.insert(path.clone()) {
                    out.push(path);
                }
            }
        }
    }
    out
}

/// `datetime.fromtimestamp(st_mtime, tz=UTC).isoformat()`.
fn utc_mtime_iso(meta: &std::fs::Metadata) -> Option<String> {
    let since = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let t = since.as_secs() as f64 + f64::from(since.subsec_nanos()) * 1e-9;
    let (secs, micros) = crate::rt::state::py_fromtimestamp_parts(t);
    let utc = chrono::DateTime::from_timestamp(secs, micros * 1000)?;
    Some(crate::rt::state::format_iso(&utc.fixed_offset()))
}

/// v1 `_collect_log_files`. `stat()` follows symlinks; a dangling `*.log` symlink raises in
/// v1 (FastAPI's unhandled 500), so it is an error here too.
pub(crate) fn collect_log_files(dirs: &[PathBuf]) -> Result<Vec<Value>, std::io::Error> {
    let mut files: Vec<(String, Value)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for log_dir in dirs {
        if !log_dir.exists() {
            continue;
        }
        for log_file in rglob(log_dir, "*.log") {
            let name = log_file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !seen.insert(name.clone()) {
                continue;
            }
            let meta = std::fs::metadata(&log_file)?;
            let modified = utc_mtime_iso(&meta).unwrap_or_default();
            let rel = log_file
                .strip_prefix(log_dir)
                .map(|rel| rel.to_string_lossy().into_owned())
                .unwrap_or_default();
            files.push((
                modified.clone(),
                json!({
                    "name": name,
                    "path": rel,
                    "size_bytes": meta.len(),
                    "modified": modified,
                }),
            ));
        }
    }
    // `files.sort(key=modified, reverse=True)`: stable, so equal keys keep rglob order.
    files.sort_by(|left, right| right.0.cmp(&left.0));
    Ok(files.into_iter().map(|(_, file)| file).collect())
}

fn canonical_under(path: &Path, root: &Path) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(path).ok()?;
    resolved.starts_with(root).then_some(resolved)
}

/// v1 `_resolve_log_path`: a relative path with more than one part is looked up as given; a
/// bare name is the top-level file plus every `rglob(name)` match; candidates resolve symlinks
/// and must stay under the resolved root; the newest (`st_mtime`) wins.
pub(crate) fn resolve_log_path(dirs: &[PathBuf], filename: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = filename
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let mut matches: Vec<PathBuf> = Vec::new();
    for log_dir in dirs {
        let Ok(root) = std::fs::canonicalize(log_dir) else {
            continue;
        };
        if parts.len() > 1 {
            if let Some(candidate) = canonical_under(&log_dir.join(filename), &root)
                && candidate.is_file()
            {
                matches.push(candidate);
            }
            continue;
        }
        if let Some(top) = canonical_under(&log_dir.join(filename), &root)
            && top.is_file()
        {
            matches.push(top);
        }
        for candidate in rglob(log_dir, filename) {
            if let Some(resolved) = canonical_under(&candidate, &root)
                && resolved.is_file()
            {
                matches.push(resolved);
            }
        }
    }
    // `{str(path): path}` keeps the first position of each path; `max` keeps the first maximum.
    let mut unique: Vec<PathBuf> = Vec::new();
    for path in matches {
        if !unique.contains(&path) {
            unique.push(path);
        }
    }
    let mut best: Option<(f64, PathBuf)> = None;
    for path in unique {
        let mtime = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|since| since.as_secs() as f64 + f64::from(since.subsec_nanos()) * 1e-9)
            .unwrap_or(f64::MIN);
        if best.as_ref().is_none_or(|(top, _)| mtime > *top) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, path)| path)
}

/// Python `str.splitlines()` (no keepends): `\n`, `\r`, `\r\n`, `\v`, `\f`, `\x1c`-`\x1e`,
/// `\x85`, `\u2028`, `\u2029`.
fn py_splitlines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(std::mem::take(&mut current));
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => out.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// `log_path.read_text(encoding="utf-8", errors="replace").splitlines()`.
fn read_lines(path: &Path) -> std::io::Result<Vec<String>> {
    let bytes = std::fs::read(path)?;
    Ok(py_splitlines(&String::from_utf8_lossy(&bytes)))
}

/// Parse `offset` and `limit` into `errors` in v1 FastAPI validation order.
fn parse_page(
    params: &std::collections::HashMap<String, String>,
    errors: &mut Vec<Value>,
) -> (i64, i64) {
    use crate::rt::internal_api::validation::query_int;
    let offset = query_int(
        params.get("offset").map(String::as_str),
        "offset",
        0,
        0,
        i64::MAX,
    )
    .unwrap_or_else(|mut items| {
        errors.append(&mut items);
        0
    });
    let limit = query_int(
        params.get("limit").map(String::as_str),
        "limit",
        200,
        1,
        5000,
    )
    .unwrap_or_else(|mut items| {
        errors.append(&mut items);
        200
    });
    (offset, limit)
}

fn query_response(errors: Vec<Value>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(crate::rt::internal_api::validation::validation_body(errors)),
    )
        .into_response()
}

/// `offset: int = Query(0, ge=0)`, `limit: int = Query(200, ge=1, le=5000)` in v1 order.
fn page_query(raw: Option<&str>) -> Result<(i64, i64), Response> {
    let params = crate::web::raw_query_params(raw);
    let mut errors = Vec::new();
    let (offset, limit) = parse_page(&params, &mut errors);
    if errors.is_empty() {
        Ok((offset, limit))
    } else {
        Err(query_response(errors))
    }
}

/// `file: str = Query(..., min_length=1)`, then offset and limit in FastAPI declaration order.
fn file_query(raw: Option<&str>) -> Result<(String, i64, i64), Response> {
    let params = crate::web::raw_query_params(raw);
    let mut errors = Vec::new();
    let file = match params.get("file") {
        None => {
            errors.push(json!({
                "type": "missing",
                "loc": ["query", "file"],
                "msg": "Field required",
                "input": null,
            }));
            String::new()
        }
        Some(value) if value.is_empty() => {
            errors.push(json!({
                "type": "string_too_short",
                "loc": ["query", "file"],
                "msg": "String should have at least 1 character",
                "input": "",
                "ctx": {"min_length": 1},
            }));
            String::new()
        }
        Some(value) => value.clone(),
    };
    let (offset, limit) = parse_page(&params, &mut errors);
    if errors.is_empty() {
        Ok((file, offset, limit))
    } else {
        Err(query_response(errors))
    }
}

fn page(lines: &[String], offset: i64, limit: i64) -> &[String] {
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(lines.len());
    let end = start
        .saturating_add(usize::try_from(limit).unwrap_or(0))
        .min(lines.len());
    &lines[start..end]
}

fn unhandled() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        "Internal Server Error",
    )
        .into_response()
}

/// `GET /api/system/logs`.
async fn list_logs(State(a): State<Shared>) -> Response {
    let dirs = a.static_config.log_dirs.clone();
    match tokio::task::spawn_blocking(move || collect_log_files(&dirs)).await {
        Ok(Ok(files)) => Json(json!({"files": files})).into_response(),
        _ => unhandled(),
    }
}

/// `GET /api/system/logs/{filename}` (v1 158-186).
async fn read_log(
    State(a): State<Shared>,
    axum::extract::Path(filename): axum::extract::Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Response {
    // Starlette matches on the decoded path: a `%2F` never reaches this route (404).
    if crate::web::has_encoded_slash(&[filename.as_str()]) {
        return crate::web::route_not_found().into_response();
    }
    let (offset, limit) = match page_query(raw.as_deref()) {
        Ok(page) => page,
        Err(response) => return response,
    };
    if let Err(refusal) = validate_filename(&filename) {
        return refusal.into_response();
    }
    let dirs = a.static_config.log_dirs.clone();
    let name = filename.clone();
    let read = tokio::task::spawn_blocking(move || {
        resolve_log_path(&dirs, &name).map(|path| read_lines(&path))
    })
    .await;
    match read {
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("Log file not found: {filename}")})),
        )
            .into_response(),
        Ok(Some(Ok(lines))) => Json(json!({
            "filename": filename,
            "total_lines": lines.len(),
            "offset": offset,
            "limit": limit,
            "lines": page(&lines, offset, limit),
        }))
        .into_response(),
        Ok(Some(Err(err))) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("Failed to read log: {err}")})),
        )
            .into_response(),
        Err(_) => unhandled(),
    }
}

/// `GET /api/system/logs/file/read` (v1 187-228).
async fn read_log_file(
    State(a): State<Shared>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Response {
    let (file, offset, limit) = match file_query(raw.as_deref()) {
        Ok(query) => query,
        Err(response) => return response,
    };
    if let Err(refusal) = validate_file_ref(&file) {
        return refusal.into_response();
    }
    let dirs = a.static_config.log_dirs.clone();
    let name = file.clone();
    let read = tokio::task::spawn_blocking(move || {
        resolve_log_path(&dirs, &name).map(|path| {
            let filename = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            (filename, read_lines(&path))
        })
    })
    .await;
    match read {
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("Log file not found: {file}")})),
        )
            .into_response(),
        Ok(Some((filename, Ok(lines)))) => Json(json!({
            "filename": filename,
            "path": file,
            "total_lines": lines.len(),
            "offset": offset,
            "limit": limit,
            "lines": page(&lines, offset, limit),
        }))
        .into_response(),
        Ok(Some((_, Err(err)))) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("Failed to read log: {err}")})),
        )
            .into_response(),
        Err(_) => unhandled(),
    }
}

/// Python `json.dumps({"line": value})` (ensure_ascii=True, default separators).
fn py_json_line(key: &str, value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 24);
    out.push('{');
    out.push('"');
    out.push_str(key);
    out.push_str("\": \"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) >= 0x7f => {
                let code = c as u32;
                if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    let n = code - 0x10000;
                    let hi = 0xd800 + (n >> 10);
                    let lo = 0xdc00 + (n & 0x3ff);
                    out.push_str(&format!("\\u{hi:04x}\\u{lo:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push_str("\"}");
    out
}

/// Open a log and seek to end before replying, matching v1's generator setup while making the
/// append-after-connect golden deterministic.
fn open_stream_file(path: &Path) -> Result<std::fs::File, String> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path).map_err(|err| err.to_string())?;
    file.seek(SeekFrom::End(0)).map_err(|err| err.to_string())?;
    Ok(file)
}

/// Read one line in Python text mode (`errors="replace"` and universal newlines), returning a
/// partial line at EOF and `None` when the tail has no new bytes.
fn read_stream_line(
    file: &mut std::fs::File,
    pending: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    use std::io::Read;
    loop {
        if let Some(index) = pending
            .iter()
            .position(|byte| *byte == b'\n' || *byte == b'\r')
        {
            let terminator = pending[index];
            if terminator == b'\r' && index + 1 == pending.len() {
                let mut one = [0u8; 1];
                if file.read(&mut one)? == 1 {
                    pending.push(one[0]);
                    continue;
                }
            }
            let mut end = index + 1;
            if terminator == b'\r' && pending.get(end) == Some(&b'\n') {
                end += 1;
            }
            let bytes: Vec<u8> = pending.drain(..end).collect();
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        let mut buffer = [0u8; 4096];
        let read = file.read(&mut buffer)?;
        if read == 0 {
            if pending.is_empty() {
                return Ok(None);
            }
            let bytes = std::mem::take(pending);
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        pending.extend_from_slice(&buffer[..read]);
    }
}

fn error_frame(message: &str) -> String {
    format!("data: {}\n\n", py_json_line("error", message))
}

/// `GET /api/system/logs/stream` (v1 124-156).
async fn stream_log(
    State(a): State<Shared>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Response {
    let params = crate::web::raw_query_params(raw.as_deref());
    let file = params
        .get("file")
        .cloned()
        .unwrap_or_else(|| "animaworks.log".to_string());
    if let Err(refusal) = validate_filename(&file) {
        return refusal.into_response();
    }
    let dirs = a.static_config.log_dirs.clone();
    let name = file.clone();
    let resolved = tokio::task::spawn_blocking(move || resolve_log_path(&dirs, &name)).await;
    let path = match resolved {
        Ok(Some(path)) => path,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": format!("Log file not found: {file}")})),
            )
                .into_response();
        }
        Err(_) => return unhandled(),
    };
    let opened = tokio::task::spawn_blocking(move || open_stream_file(&path)).await;
    let stream = async_stream::stream! {
        let (mut file, mut pending) = match opened {
            Ok(Ok(file)) => (file, Vec::new()),
            Ok(Err(err)) => {
                yield Ok::<axum::body::Bytes, std::convert::Infallible>(axum::body::Bytes::from(error_frame(&err)));
                return;
            }
            Err(err) => {
                yield Ok::<axum::body::Bytes, std::convert::Infallible>(axum::body::Bytes::from(error_frame(&err.to_string())));
                return;
            }
        };
        loop {
            let next = tokio::task::spawn_blocking(move || {
                let line = read_stream_line(&mut file, &mut pending);
                (file, pending, line)
            })
            .await;
            match next {
                Ok((next_file, next_pending, Ok(Some(line)))) => {
                    file = next_file;
                    pending = next_pending;
                    // `line.rstrip()`: Unicode whitespace plus U+001C..U+001F, which `trim_end` keeps.
                    let line = line.trim_end_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
                    let frame = format!("data: {}\n\n", py_json_line("line", line));
                    yield Ok::<axum::body::Bytes, std::convert::Infallible>(axum::body::Bytes::from(frame));
                }
                Ok((next_file, next_pending, Ok(None))) => {
                    file = next_file;
                    pending = next_pending;
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                Ok((_, _, Err(err))) => {
                    yield Ok::<axum::body::Bytes, std::convert::Infallible>(axum::body::Bytes::from(error_frame(&err.to_string())));
                    break;
                }
                Err(err) => {
                    yield Ok::<axum::body::Bytes, std::convert::Infallible>(axum::body::Bytes::from(error_frame(&err.to_string())));
                    break;
                }
            }
        }
    };
    crate::web_chat::sse_response(axum::body::Body::from_stream(stream))
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/system/logs", get(list_logs))
        .route("/api/system/logs/stream", get(stream_log))
        .route("/api/system/logs/{filename}", get(read_log))
        .route("/api/system/logs/file/read", get(read_log_file))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Method, Request, header};
    use futures_util::StreamExt as _;
    use tower::ServiceExt;

    fn copy_tree(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let from = entry.path();
            let to = dst.join(entry.file_name());
            let file_type = entry.file_type().unwrap();
            if file_type.is_symlink() {
                let target = fs::read_link(&from).unwrap();
                std::os::unix::fs::symlink(target, &to).unwrap();
            } else if file_type.is_dir() {
                copy_tree(&from, &to);
            } else {
                fs::copy(&from, &to).unwrap();
            }
        }
    }

    fn set_mtime(path: &Path, stamp: i64) {
        let time = std::time::UNIX_EPOCH + Duration::from_secs(stamp as u64);
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_accessed(time).set_modified(time))
            .unwrap();
    }

    fn test_app(log_root: PathBuf) -> Shared {
        let tmp_root = log_root.parent().unwrap().parent().unwrap().join("root");
        fs::create_dir_all(&tmp_root).unwrap();
        fs::write(tmp_root.join("config.json"), r#"{"setup_complete": true}"#).unwrap();
        let state = log_root.parent().unwrap().parent().unwrap().join("state");
        fs::create_dir_all(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        Arc::new(crate::App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                &(tmp_root),
            )),
            c1b: Default::default(),
            root: tmp_root,
            state,
            people: Default::default(),
            db: Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only: false,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            media_proxy: Default::default(),
            system: Default::default(),
            now: chrono::Utc::now,
            static_config: crate::web::StaticConfig::default().with_log_dirs(vec![log_root]),
            startup: Default::default(),
            voice: Default::default(),
        })
    }

    #[tokio::test]
    async fn golden_web_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_logs");
        let golden: Value =
            serde_json::from_str(&fs::read_to_string(fixture.join("expected.json")).unwrap())
                .unwrap();
        assert_eq!(
            golden["seed"].as_str().unwrap(),
            "tests/fixtures/rt/web_logs/seed"
        );
        copy_tree(&fixture.join("seed"), &base);
        for (rel, stamp) in golden["mtimes"].as_object().unwrap() {
            set_mtime(&base.join(rel), stamp.as_i64().unwrap());
        }
        let log_root = base.join("home/.animaworks/logs");
        let app = test_app(log_root.clone());
        let (browser, _private) = crate::web::routers(app, 18500, Router::new());

        for case in golden["cases"].as_array().unwrap() {
            let id = case["id"].as_str().unwrap();
            let req = Request::builder()
                .method(Method::GET)
                .uri(case["path"].as_str().unwrap())
                .body(Body::empty())
                .unwrap();
            let resp = browser.clone().oneshot(req).await.unwrap();
            let status = resp.status().as_u16();
            let expected_status = case["status"].as_u64().unwrap() as u16;
            assert_eq!(status, expected_status, "status {id}");
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                content_type,
                case["content_type"].as_str().unwrap(),
                "content_type {id}"
            );
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&bytes);
            assert_eq!(body, case["body_text"].as_str().unwrap(), "body {id}");
        }

        let stream = &golden["stream"];
        let req = Request::builder()
            .method(Method::GET)
            .uri(stream["path"].as_str().unwrap())
            .body(Body::empty())
            .unwrap();
        let resp = browser.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status().as_u16() as u64,
            stream["status"].as_u64().unwrap()
        );
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert_eq!(content_type, stream["content_type"].as_str().unwrap());
        let mut data_stream = resp.into_body().into_data_stream();
        fs::OpenOptions::new()
            .append(true)
            .open(log_root.join(stream["file"].as_str().unwrap()))
            .unwrap()
            .write_all(stream["append_text"].as_str().unwrap().as_bytes())
            .unwrap();

        let expected_events: Vec<&str> = stream["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event.as_str().unwrap())
            .collect();
        let mut events = Vec::new();
        let mut buffer = String::new();
        while events.len() < expected_events.len() {
            let chunk = tokio::time::timeout(Duration::from_secs(5), data_stream.next())
                .await
                .expect("stream timed out")
                .expect("stream ended")
                .expect("stream body error");
            buffer.push_str(std::str::from_utf8(&chunk).unwrap());
            while let Some(index) = buffer.find("\n\n") {
                let frame = format!("{}\n\n", &buffer[..index]);
                buffer.drain(..index + 2);
                events.push(frame);
                if events.len() == expected_events.len() {
                    break;
                }
            }
        }
        drop(data_stream);
        assert_eq!(events, expected_events);
    }
}
