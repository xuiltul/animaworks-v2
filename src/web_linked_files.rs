//! Files an anima handed over as a link in a chat reply, e.g.
//! `[Report](sandbox:/home/user/work/report.pdf)`:
//! `GET /api/animas/{name}/files/{path}` and, for Office files, `.../file-previews/{path}`.
//!
//! A path is served only if that anima linked it in a reply it sent, and never if it goes
//! through a hidden file or directory, so the routes cannot be used to read other files.

use crate::Shared;
use crate::attachments::{respond_file, respond_preview};
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path as FsPath, PathBuf};

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/animas/{name}/files/{*path}", get(file))
        .route("/api/animas/{name}/file-previews/{*path}", get(preview))
}

async fn file(
    State(a): State<Shared>,
    Path((name, path)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let (path, file_name) = resolve(&a, &name, path).await?;
    let inline = query.get("inline").map(String::as_str);
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    respond_file(&path, &file_name, inline, range, true, false).await
}

async fn preview(
    State(a): State<Shared>,
    Path((name, path)): Path<(String, String)>,
) -> Result<Response, StatusCode> {
    let (path, file_name) = resolve(&a, &name, path).await?;
    respond_preview(&path, &file_name, false).await
}

async fn resolve(
    a: &crate::App,
    name: &str,
    path: String,
) -> Result<(PathBuf, String), StatusCode> {
    let anima_dir = a.people.get(name).ok_or(StatusCode::NOT_FOUND)?.dir.clone();
    // Reading the logs, and a path on a network mount, can block for a while.
    tokio::task::spawn_blocking(move || resolve_linked(&anima_dir, &format!("/{path}")))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)
}

fn resolve_linked(anima_dir: &FsPath, path: &str) -> Option<(PathBuf, String)> {
    let requested = FsPath::new(path);
    if requested.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    let real = requested.canonicalize().ok()?;
    let own_dir = anima_dir.canonicalize().ok()?;
    let visible = real.strip_prefix(&own_dir).unwrap_or(&real);
    let hidden = visible
        .components()
        .any(|c| matches!(c, Component::Normal(part) if part.to_string_lossy().starts_with('.')));
    if hidden || !real.is_file() || !was_linked(anima_dir, path) {
        return None;
    }
    let file_name = requested.file_name()?.to_string_lossy().into_owned();
    Some((real, file_name))
}

/// Whether a reply in the activity log links to the path. Newest day first: links are
/// mostly opened soon after they arrive.
fn was_linked(anima_dir: &FsPath, path: &str) -> bool {
    let mut days: Vec<PathBuf> = std::fs::read_dir(anima_dir.join("activity_log"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|day| day.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    days.sort();
    days.iter().rev().any(|day| {
        let Ok(log) = std::fs::File::open(day) else {
            return false;
        };
        BufReader::new(log)
            .split(b'\n')
            .map_while(Result::ok)
            .any(|line| reply_links_to(&line, path))
    })
}

fn reply_links_to(line: &[u8], path: &str) -> bool {
    let line = String::from_utf8_lossy(line);
    if !line.contains("\"response_sent\"") || !line.contains("](") {
        return false;
    }
    serde_json::from_str::<Value>(&line).is_ok_and(|entry| {
        entry.get("type").and_then(Value::as_str) == Some("response_sent")
            && entry
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|content| {
                    links_to(content, path)
                        || (content.contains('%')
                            && links_to(&crate::web::percent_decode_path(content), path))
                })
    })
}

/// Whether `path` is the whole target of a Markdown link in `content`.
fn links_to(content: &str, path: &str) -> bool {
    content.match_indices(path).any(|(at, _)| {
        let before = &content[..at];
        let before = before
            .strip_suffix("sandbox:")
            .or_else(|| before.strip_suffix("file://"))
            .unwrap_or(before);
        let ends = matches!(
            content[at + path.len()..].chars().next(),
            Some(')' | '>' | ' ' | '#')
        );
        ends && (before.ends_with("](") || before.ends_with("](<"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serves_only_what_the_anima_linked() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        // Not under `tmp`, whose own name starts with a dot; keep the linked path
        // inside the writable target dir so it has no hidden path components.
        let work_dir = tempfile::Builder::new()
            .prefix("aw-linked-")
            .tempdir_in(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target"))
            .unwrap();
        let work = work_dir.path().to_path_buf();
        let anima = root.join("sora");
        std::fs::create_dir_all(anima.join("activity_log")).unwrap();
        std::fs::create_dir_all(work.join(".ssh")).unwrap();
        for file in [
            "報告 (1).pdf",
            "a b.txt",
            "other.txt",
            "asked.txt",
            ".ssh/key",
        ] {
            std::fs::write(work.join(file), "x").unwrap();
        }
        std::os::unix::fs::symlink(work.join(".ssh/key"), work.join("alias.txt")).unwrap();
        let w = work.display();
        let reply = format!(
            "[報告](sandbox:{w}/報告 (1).pdf) ![b](<sandbox:{w}/a%20b.txt>) \
             [k](sandbox:{w}/.ssh/key) [a]({w}/alias.txt) [up](sandbox:{w}/x/../other.txt) \
             [gone](sandbox:{w}/gone.txt) 本文の {w}/other.txt"
        );
        let log = [
            json!({"type": "message_received", "content": format!("[x](sandbox:{w}/asked.txt)")}),
            json!({"type": "response_sent", "content": reply}),
        ];
        std::fs::write(
            anima.join("activity_log/2026-12-21.jsonl"),
            log.map(|entry| entry.to_string()).join("\n"),
        )
        .unwrap();

        let open = |file: &str| resolve_linked(&anima, &format!("{w}/{file}")).map(|(_, n)| n);
        assert_eq!(open("報告 (1).pdf").as_deref(), Some("報告 (1).pdf"));
        assert_eq!(open("a b.txt").as_deref(), Some("a b.txt"));
        for refused in [
            "報告",
            "other.txt",
            "asked.txt",
            "x/../other.txt",
            ".ssh/key",
            "alias.txt",
            "gone.txt",
        ] {
            assert_eq!(open(refused), None, "{refused}");
        }
    }
}
