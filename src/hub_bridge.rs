//! `/hub/*` for hub members: v1 `core/hub/mcp_app.py`, mounted at `/hub` in v1
//! `server/app.py`. It is not ported yet. With `AW_V2_HUB_UPSTREAM` set, every request under
//! `/hub/` goes as it came (method, path and query, headers, body) to v1's hub app running
//! beside this server (`scripts/hub_sidecar.py`, 127.0.0.1 only), and its answer comes back
//! unchanged. That app does what v1's server does there: the member bearer token, the `hub`
//! tool, avatar uploads and the alerts for members who stopped visiting. Unset, `/hub/` is not
//! served, as before.

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderMap, HeaderName, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
};
use std::{sync::Arc, time::Duration};

/// Larger than any request v1 accepts there (an avatar is at most a few MiB).
const MAX_BODY: usize = 16 << 20;
/// Per connection, not passed on (RFC 9110 7.6.1).
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub fn routes<S: Clone + Send + Sync + 'static>(upstream: Option<String>) -> Router<S> {
    let Some(upstream) = upstream.filter(|u| !u.trim().is_empty()) else {
        return Router::new();
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("hub bridge client");
    let upstream: Arc<str> = upstream.trim().trim_end_matches('/').into();
    Router::new().route(
        "/hub/{*rest}",
        any(move |req: Request| forward(upstream.clone(), client.clone(), req)),
    )
}

async fn forward(upstream: Arc<str>, client: reqwest::Client, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let Ok(body) = to_bytes(body, MAX_BODY).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    // The Host header goes too: v1's hub app checks it against `hub.public_hosts`.
    let sent = client
        .request(parts.method, format!("{upstream}{path}"))
        .headers(end_to_end(&parts.headers))
        .body(body)
        .send()
        .await;
    let answer = match sent {
        Ok(answer) => answer,
        Err(e) => {
            eprintln!("hub bridge: {e}");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    let mut out = Response::builder().status(answer.status());
    if let Some(headers) = out.headers_mut() {
        *headers = end_to_end(answer.headers());
        headers.remove(axum::http::header::CONTENT_LENGTH);
    }
    out.body(Body::from_stream(answer.bytes_stream()))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

fn end_to_end(headers: &HeaderMap) -> HeaderMap {
    let mut out = headers.clone();
    for name in HOP_BY_HOP {
        out.remove(HeaderName::from_static(name));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::header, routing::post};
    use tower::ServiceExt;

    /// An upstream that answers with what it received.
    async fn echo() -> String {
        let app = Router::new().route(
            "/hub/{*rest}",
            post(|req: Request| async move {
                let (parts, body) = req.into_parts();
                let body = to_bytes(body, MAX_BODY).await.unwrap();
                let header = |name: &str| {
                    parts
                        .headers
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("-")
                        .to_string()
                };
                (
                    StatusCode::ACCEPTED,
                    [("x-upstream", "v1")],
                    format!(
                        "{} {} host={} auth={} session={} body={}",
                        parts.method,
                        parts.uri,
                        header("host"),
                        header("authorization"),
                        header("mcp-session-id"),
                        String::from_utf8_lossy(&body)
                    ),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn hub_requests_reach_v1s_hub_app_unchanged() {
        let bridge = routes::<()>(Some(echo().await));
        let res = bridge
            .oneshot(
                Request::post("/hub/mcp?x=1")
                    .header(header::HOST, "hub.example.jp")
                    .header(header::AUTHORIZATION, "Bearer t")
                    .header("mcp-session-id", "s1")
                    .header(header::CONNECTION, "keep-alive")
                    .body(Body::from(r#"{"jsonrpc":"2.0"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::ACCEPTED);
        assert_eq!(res.headers()["x-upstream"], "v1");
        let text = to_bytes(res.into_body(), MAX_BODY).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&text),
            r#"POST /hub/mcp?x=1 host=hub.example.jp auth=Bearer t session=s1 body={"jsonrpc":"2.0"}"#
        );
    }

    #[tokio::test]
    async fn unset_or_down_upstream() {
        let none = routes::<()>(None)
            .oneshot(Request::post("/hub/mcp").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(none.status(), StatusCode::NOT_FOUND);
        // Nothing listens on the upstream port: 502, not a hang.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let down = routes::<()>(Some(format!("http://127.0.0.1:{port}")))
            .oneshot(Request::post("/hub/mcp").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(down.status(), StatusCode::BAD_GATEWAY);
    }
}
