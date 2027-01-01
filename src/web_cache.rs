//! Caching and compression for the browser UI, so that a phone on a slow line downloads
//! each file once and repeated polls cost a few bytes.

use axum::{
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use std::path::Path;
use tower_http::compression::{
    CompressionLayer, Predicate,
    predicate::{DefaultPredicate, NotForContentType},
};

/// The URL names the exact content, so a browser never has to ask again.
pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";
/// Larger JSON answers are passed through without an ETag.
const MAX_TAGGED_BYTES: u64 = 8 << 20;

/// Name the content of `dir`. The same files give the same version, so a restart
/// does not make every phone download the UI again.
pub fn content_version(dir: &Path) -> std::io::Result<String> {
    fn collect(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                collect(&path, out)?;
            } else {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    collect(dir, &mut files)?;
    files.sort();
    let mut hash = Sha256::new();
    for file in files {
        let bytes = std::fs::read(&file)?;
        let name = file.strip_prefix(dir).unwrap_or(&file);
        hash.update(name.to_string_lossy().as_bytes());
        hash.update([0]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
    }
    Ok(hex(&hash.finalize()[..8]))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Compress text. Event streams must reach the reader as they are written, and media
/// is compressed already; the default predicate leaves out the former and images.
pub fn compression() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(
        DefaultPredicate::new()
            .and(NotForContentType::const_new("audio/"))
            .and(NotForContentType::const_new("video/"))
            .and(NotForContentType::const_new("font/"))
            .and(NotForContentType::const_new("application/zip"))
            .and(NotForContentType::const_new("application/pdf"))
            .and(NotForContentType::const_new("application/octet-stream")),
    )
}

/// Answer a repeated `GET /api/...` with 304 when the JSON is what the client has.
pub async fn conditional_json(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let wanted =
        (req.method() == Method::GET && path.contains("/api/") && !path.contains("/api/vault/"))
            .then(|| req.headers().get(header::IF_NONE_MATCH).cloned());
    let res = next.run(req).await;
    let Some(known) = wanted else { return res };
    let is_json = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let size = axum::body::HttpBody::size_hint(res.body()).exact();
    if res.status() != StatusCode::OK
        || !is_json
        || res.headers().contains_key(header::ETAG)
        || res.headers().contains_key(header::CONTENT_ENCODING)
        || size.is_none_or(|n| n > MAX_TAGGED_BYTES)
    {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_TAGGED_BYTES as usize).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let tag = format!("W/\"{}\"", hex(&Sha256::digest(&bytes)[..12]));
    let same = known
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == tag));
    if let Ok(value) = HeaderValue::from_str(&tag) {
        parts.headers.insert(header::ETAG, value);
    }
    if same {
        parts.status = StatusCode::NOT_MODIFIED;
        parts.headers.remove(header::CONTENT_LENGTH);
        parts.headers.remove(header::CONTENT_TYPE);
        return Response::from_parts(parts, Body::empty());
    }
    Response::from_parts(parts, Body::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, middleware, routing::get};
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route(
                "/api/list",
                get(|| async { Json(serde_json::json!({"text": "あ".repeat(500)})) }),
            )
            .route(
                "/api/stream",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")],
                        "data: x\n\n".repeat(50),
                    )
                }),
            )
            .layer(middleware::from_fn(conditional_json))
            .layer(compression())
    }

    async fn ask(path: &str, headers: &[(header::HeaderName, &str)]) -> Response {
        let mut req = Request::get(path);
        for (name, value) in headers {
            req = req.header(name, *value);
        }
        app()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn unchanged_json_is_not_sent_twice() {
        let first = ask("/api/list", &[]).await;
        assert_eq!(first.status(), StatusCode::OK);
        let tag = first.headers()[header::ETAG].to_str().unwrap().to_owned();
        let again = ask("/api/list", &[(header::IF_NONE_MATCH, &tag)]).await;
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        assert!(to_bytes(again.into_body(), 10).await.unwrap().is_empty());
        let other = ask("/api/list", &[(header::IF_NONE_MATCH, "W/\"old\"")]).await;
        assert_eq!(other.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn json_is_compressed_and_event_streams_are_not() {
        let json = ask("/api/list", &[(header::ACCEPT_ENCODING, "gzip")]).await;
        assert_eq!(json.headers()[header::CONTENT_ENCODING], "gzip");
        let stream = ask("/api/stream", &[(header::ACCEPT_ENCODING, "gzip")]).await;
        assert!(!stream.headers().contains_key(header::CONTENT_ENCODING));
    }

    #[test]
    fn version_follows_content_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        std::fs::write(dir.path().join("a/x.js"), "1").unwrap();
        let first = content_version(dir.path()).unwrap();
        std::fs::write(dir.path().join("a/x.js"), "1").unwrap();
        assert_eq!(content_version(dir.path()).unwrap(), first);
        std::fs::write(dir.path().join("a/x.js"), "2").unwrap();
        assert_ne!(content_version(dir.path()).unwrap(), first);
    }
}
