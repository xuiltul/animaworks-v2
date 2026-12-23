//! Ports of v1 `server/routes/media_proxy.py` and the full-body upload / remake-preview
//! asset routes in `server/routes/assets.py`.
use crate::{Shared, rt::config::MediaProxyConfig};
use axum::{
    Json, Router,
    extract::{ConnectInfo, FromRequest, Multipart, Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    os::unix::fs::PermissionsExt,
    path::{Path as FsPath, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_UPLOAD_BYTES: usize = 20 * 1024 * 1024;

/// One upstream response captured by the media-proxy fetcher.
#[derive(Clone, Debug)]
pub struct FetchResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub content_length: Option<String>,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

/// Upstream failures. v1 formats `httpx.HTTPError` into the 502 detail; its timeout exceptions
/// stringify to an empty message, which `Timeout` preserves.
#[derive(Clone, Debug)]
pub enum FetchError {
    Timeout,
    Other(String),
}

impl FetchError {
    fn message(&self) -> String {
        match self {
            FetchError::Timeout => String::new(),
            FetchError::Other(message) => message.clone(),
        }
    }
}

pub trait Fetcher: Send + Sync {
    fn fetch(
        &self,
        url: String,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<FetchResponse, FetchError>> + Send>>;
}

struct ReqwestFetcher;

impl Fetcher for ReqwestFetcher {
    fn fetch(
        &self,
        url: String,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<FetchResponse, FetchError>> + Send>> {
        Box::pin(async move {
            let client = reqwest::Client::builder()
                .connect_timeout(connect_timeout)
                .read_timeout(read_timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|err| FetchError::Other(err.to_string()))?;
            let response = client.get(&url).send().await.map_err(map_reqwest_error)?;
            let status = response.status().as_u16();
            let content_type = header_string(response.headers().get(header::CONTENT_TYPE));
            let content_length = header_string(response.headers().get(header::CONTENT_LENGTH));
            let location = header_string(response.headers().get(header::LOCATION));
            let body = response.bytes().await.map_err(map_reqwest_error)?.to_vec();
            Ok(FetchResponse {
                status,
                content_type,
                content_length,
                location,
                body,
            })
        })
    }
}

fn header_string(value: Option<&HeaderValue>) -> Option<String> {
    value
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn map_reqwest_error(err: reqwest::Error) -> FetchError {
    if err.is_timeout() {
        FetchError::Timeout
    } else {
        FetchError::Other(err.to_string())
    }
}

/// Per-App media proxy rate-limit buckets plus the test-only local-HTTP allowance and fetcher,
/// and the asset-generation worker used by the browser asset routes.
pub struct MediaProxyState {
    buckets: Mutex<HashMap<String, VecDeque<Instant>>>,
    allow_local_http: bool,
    fetcher: Arc<dyn Fetcher>,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    assets_worker: crate::rt::assets_worker::AssetsWorker,
}

impl Default for MediaProxyState {
    fn default() -> Self {
        Self::new(Arc::new(ReqwestFetcher), false)
    }
}

impl MediaProxyState {
    pub fn new(fetcher: Arc<dyn Fetcher>, allow_local_http: bool) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            allow_local_http,
            fetcher,
            clock: Arc::new(Instant::now),
            assets_worker: Default::default(),
        }
    }

    /// Production state with the v1-venv asset worker and the server's env copy.
    pub fn for_production(data_dir: PathBuf) -> Self {
        Self {
            assets_worker: crate::rt::assets_worker::production(
                data_dir,
                std::env::vars().collect(),
            ),
            ..Self::default()
        }
    }

    pub(crate) fn assets_worker(&self) -> &crate::rt::assets_worker::AssetsWorker {
        &self.assets_worker
    }

    #[cfg(test)]
    pub fn with_assets_worker(mut self, worker: crate::rt::assets_worker::AssetsWorker) -> Self {
        self.assets_worker = worker;
        self
    }

    /// Golden/unit tests serve fixtures from a local HTTP server. v1 refuses local hosts and
    /// non-HTTPS schemes, so the Python golden wraps `_validate_proxy_target` and the Rust side
    /// turns on this per-App allowance.
    #[cfg(test)]
    pub fn for_tests_allow_local_http() -> Self {
        Self::new(Arc::new(ReqwestFetcher), true)
    }

    #[cfg(test)]
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> Instant + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/media/proxy", get(proxy_external_image))
        .route(
            "/api/animas/{name}/assets/upload-fullbody",
            post(upload_fullbody).layer(axum::extract::DefaultBodyLimit::max(100 << 20)),
        )
        .route(
            "/api/animas/{name}/assets/remake-preview",
            get(list_remake_previews)
                .post(crate::web_assets_generate::remake_preview)
                .delete(delete_remake_preview),
        )
}

fn detail(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"detail": message.into()}))).into_response()
}

fn route_not_found() -> Response {
    detail(StatusCode::NOT_FOUND, "Not Found")
}

fn missing_field_422(location: &str, field: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
            "detail": [{
                "type": "missing",
                "loc": [location, field],
                "msg": "Field required",
                "input": null,
            }]
        })),
    )
        .into_response()
}

fn is_private_or_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_private_or_local_v4(ip),
        IpAddr::V6(ip) => is_private_or_local_v6(ip),
    }
}

/// Python 3.12 `ipaddress` `is_private | is_loopback | is_link_local | is_multicast |
/// is_reserved` for IPv4. `ipaddress` marks the documentation, benchmark and 0/8 blocks
/// private as well as RFC1918, and does not mark carrier-grade NAT (100.64/10).
fn is_private_or_local_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, d] = ip.octets();
    let private = a == 0
        || a == 10
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224;
    private && !(a == 192 && b == 0 && c == 0 && (d == 9 || d == 10))
}

fn ipv6_prefix(ip: u128, net: [u16; 8], bits: u32) -> bool {
    let mut net_addr = 0u128;
    for segment in net {
        net_addr = (net_addr << 16) | segment as u128;
    }
    let mask = u128::MAX << (128 - bits);
    (ip & mask) == (net_addr & mask)
}

/// Python 3.12 `ipaddress` `is_private | is_loopback | is_link_local | is_multicast |
/// is_reserved` for IPv6.
fn is_private_or_local_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_or_local_v4(v4);
    }
    let addr = u128::from(ip);
    let private = [
        ([0, 0, 0, 0, 0, 0, 0, 1], 128),
        ([0, 0, 0, 0, 0, 0, 0, 0], 128),
        ([0, 0, 0, 0, 0, 0xffff, 0, 0], 96),
        ([0x0064, 0xff9b, 0x0001, 0, 0, 0, 0, 0], 48),
        ([0x0100, 0, 0, 0, 0, 0, 0, 0], 64),
        ([0x2001, 0, 0, 0, 0, 0, 0, 0], 23),
        ([0x2001, 0x0db8, 0, 0, 0, 0, 0, 0], 32),
        ([0x2002, 0, 0, 0, 0, 0, 0, 0], 16),
        ([0x3fff, 0, 0, 0, 0, 0, 0, 0], 20),
        ([0xfc00, 0, 0, 0, 0, 0, 0, 0], 7),
        ([0xfe80, 0, 0, 0, 0, 0, 0, 0], 10),
    ];
    let reserved = [
        ([0, 0, 0, 0, 0, 0, 0, 0], 8),
        ([0x0100, 0, 0, 0, 0, 0, 0, 0], 8),
        ([0x0200, 0, 0, 0, 0, 0, 0, 0], 7),
        ([0x0400, 0, 0, 0, 0, 0, 0, 0], 6),
        ([0x0800, 0, 0, 0, 0, 0, 0, 0], 5),
        ([0x1000, 0, 0, 0, 0, 0, 0, 0], 4),
        ([0x4000, 0, 0, 0, 0, 0, 0, 0], 3),
        ([0x6000, 0, 0, 0, 0, 0, 0, 0], 3),
        ([0x8000, 0, 0, 0, 0, 0, 0, 0], 3),
        ([0xa000, 0, 0, 0, 0, 0, 0, 0], 3),
        ([0xc000, 0, 0, 0, 0, 0, 0, 0], 3),
        ([0xe000, 0, 0, 0, 0, 0, 0, 0], 4),
        ([0xf000, 0, 0, 0, 0, 0, 0, 0], 5),
        ([0xf800, 0, 0, 0, 0, 0, 0, 0], 6),
        ([0xfe00, 0, 0, 0, 0, 0, 0, 0], 9),
        ([0xff00, 0, 0, 0, 0, 0, 0, 0], 8),
    ];
    if private
        .into_iter()
        .any(|(net, bits)| ipv6_prefix(addr, net, bits))
        && !ipv6_private_exception(addr)
    {
        return true;
    }
    reserved
        .into_iter()
        .any(|(net, bits)| ipv6_prefix(addr, net, bits))
}

fn ipv6_private_exception(addr: u128) -> bool {
    const EXCEPTIONS: &[([u16; 8], u32)] = &[
        ([0x2001, 0x0001, 0, 0, 0, 0, 0, 1], 128),
        ([0x2001, 0x0001, 0, 0, 0, 0, 0, 2], 128),
        ([0x2001, 0x0003, 0, 0, 0, 0, 0, 0], 32),
        ([0x2001, 0x0004, 0x0112, 0, 0, 0, 0, 0], 48),
        ([0x2001, 0x0020, 0, 0, 0, 0, 0, 0], 28),
        ([0x2001, 0x0030, 0, 0, 0, 0, 0, 0], 28),
    ];
    EXCEPTIONS
        .iter()
        .any(|(net, bits)| ipv6_prefix(addr, *net, *bits))
}

fn is_private_or_local_host(host: &str) -> bool {
    let host_l = host.trim().to_ascii_lowercase();
    if matches!(host_l.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return true;
    }
    if let Ok(ip) = host_l.parse::<IpAddr>() {
        return is_private_or_local_ip(ip);
    }
    let Ok(addresses) = (host_l.as_str(), 0).to_socket_addrs() else {
        return true;
    };
    let mut seen = false;
    for address in addresses {
        seen = true;
        if is_private_or_local_ip(address.ip()) {
            return true;
        }
    }
    !seen
}

/// Python `urllib.parse.urlsplit` scheme/hostname extraction, used for validation errors
/// before handing a valid target to `url`.
fn python_url_parts(raw: &str) -> (String, Option<String>) {
    let Some(colon) = raw.find(':') else {
        return (String::new(), None);
    };
    let candidate = &raw[..colon];
    let mut chars = candidate.chars();
    let valid_scheme = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !valid_scheme {
        return (String::new(), None);
    }
    let scheme = candidate.to_ascii_lowercase();
    let rest = &raw[colon + 1..];
    let Some(after_slashes) = rest.strip_prefix("//") else {
        return (scheme, None);
    };
    let netloc = after_slashes
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let authority = netloc.rsplit('@').next().unwrap_or(netloc);
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        match stripped.find(']') {
            Some(end) => &stripped[..end],
            None => authority,
        }
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    let host = if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    };
    (scheme, host)
}

fn is_host_allowed(host: &str, allowed_domains: &[String]) -> bool {
    let host_l = host.to_ascii_lowercase();
    allowed_domains
        .iter()
        .any(|domain| host_l == *domain || host_l.ends_with(&format!(".{domain}")))
}

fn validate_proxy_target(
    raw_url: &str,
    config: &MediaProxyConfig,
    allow_local_http: bool,
) -> Result<reqwest::Url, (StatusCode, &'static str)> {
    let (scheme, host) = python_url_parts(raw_url);
    if scheme != "https" {
        if !(allow_local_http && scheme == "http" && host.as_deref() == Some("127.0.0.1")) {
            return Err((StatusCode::BAD_REQUEST, "Only HTTPS URLs are allowed"));
        }
        return reqwest::Url::parse(raw_url)
            .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid URL host"));
    }
    let host = match host {
        Some(host) if !host.is_empty() => host,
        _ => return Err((StatusCode::BAD_REQUEST, "Invalid URL host")),
    };
    let parsed =
        reqwest::Url::parse(raw_url).map_err(|_| (StatusCode::BAD_REQUEST, "Invalid URL host"))?;
    if is_private_or_local_host(&host) {
        return Err((StatusCode::BAD_REQUEST, "Blocked private/local address"));
    }
    if config.mode == "allowlist" && !is_host_allowed(&host, &config.allowed_domains) {
        return Err((StatusCode::FORBIDDEN, "Host is not in allowlist"));
    }
    Ok(parsed)
}

fn check_rate_limit(
    state: &MediaProxyState,
    client_host: &str,
    config: &MediaProxyConfig,
) -> Option<i64> {
    let now = (state.clock)();
    let window_s = config.rate_limit_window_s.max(1);
    let max_requests = config.rate_limit_requests.max(1);
    let window = Duration::from_secs(window_s as u64);
    let mut buckets = state.buckets.lock().unwrap_or_else(|p| p.into_inner());
    let bucket = buckets.entry(client_host.to_string()).or_default();
    while let Some(front) = bucket.front() {
        if now.saturating_duration_since(*front) >= window {
            bucket.pop_front();
        } else {
            break;
        }
    }
    if bucket.len() >= max_requests as usize {
        let elapsed = now.saturating_duration_since(bucket[0]).as_secs_f64();
        let retry_after = (window_s as f64 - elapsed) as i64;
        return Some(retry_after.max(1));
    }
    bucket.push_back(now);
    buckets.retain(|host, queue| {
        host == client_host
            || queue
                .back()
                .is_some_and(|last| now.saturating_duration_since(*last) < window)
    });
    None
}

fn detect_image_content_type(body: &[u8]) -> Option<&'static str> {
    if body.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if body.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if body.starts_with(b"GIF87a") || body.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if body.len() >= 12 && body.starts_with(b"RIFF") && &body[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

pub(crate) fn request_client_host(req: &Request) -> String {
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect| connect.0.ip())
        .or_else(|| {
            req.extensions()
                .get::<axum::extract::connect_info::MockConnectInfo<SocketAddr>>()
                .map(|mock| mock.0.ip())
        });
    let forwarded_for: Vec<String> = req
        .headers()
        .get_all("x-forwarded-for")
        .iter()
        .map(|value| value.as_bytes().iter().map(|&b| b as char).collect())
        .collect();
    crate::auth::uvicorn_client_host(peer_ip, &forwarded_for)
        .unwrap_or_else(|| "unknown".to_string())
}

pub(crate) async fn proxy_fetch_bytes(
    a: &crate::App,
    raw_url: &str,
    client_host: &str,
) -> Result<(Vec<u8>, &'static str), (StatusCode, String, Option<i64>)> {
    let config = crate::rt::config::load_config(Some(a.root.as_path()))
        .map(|config| config.server.media_proxy)
        .unwrap_or_else(|_| MediaProxyConfig::default());
    let allow_local_http = a.media_proxy.allow_local_http;

    let mut current_url = validate_proxy_target(raw_url, &config, allow_local_http)
        .map_err(|(status, message)| (status, message.to_string(), None))?;

    if let Some(retry_after) = check_rate_limit(&a.media_proxy, client_host, &config) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests".to_string(),
            Some(retry_after),
        ));
    }

    let connect_timeout = Duration::from_secs_f64(config.timeout_connect_s.max(0.0));
    let read_timeout = Duration::from_secs_f64(config.timeout_read_s.max(0.0));
    let attempts = config.max_redirects.saturating_add(1);
    if attempts <= 0 {
        return Err((
            StatusCode::from_u16(508).unwrap(),
            "Too many redirects".to_string(),
            None,
        ));
    }
    let mut upstream: Option<FetchResponse> = None;
    let mut exhausted = true;
    for _ in 0..attempts {
        let response = match a
            .media_proxy
            .fetcher
            .fetch(current_url.to_string(), connect_timeout, read_timeout)
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return Err((
                    StatusCode::BAD_GATEWAY,
                    format!("Failed to fetch upstream image: {}", error.message()),
                    None,
                ));
            }
        };
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            upstream = Some(response);
            exhausted = false;
            break;
        }
        let location = response
            .location
            .as_ref()
            .filter(|location| !location.is_empty())
            .cloned();
        let Some(location) = location else {
            return Err((
                StatusCode::BAD_GATEWAY,
                "Invalid redirect location".to_string(),
                None,
            ));
        };
        let next_url = match current_url.join(&location) {
            Ok(url) => url,
            Err(_) => {
                return Err((
                    StatusCode::BAD_GATEWAY,
                    "Invalid redirect location".to_string(),
                    None,
                ));
            }
        };
        current_url = validate_proxy_target(next_url.as_str(), &config, allow_local_http)
            .map_err(|(status, message)| (status, message.to_string(), None))?;
        upstream = Some(response);
    }
    if exhausted {
        return Err((
            StatusCode::from_u16(508).unwrap(),
            "Too many redirects".to_string(),
            None,
        ));
    }
    let Some(upstream) = upstream else {
        return Err((
            StatusCode::BAD_GATEWAY,
            "Failed to fetch upstream image".to_string(),
            None,
        ));
    };
    if upstream.status >= 400 {
        let status =
            StatusCode::from_u16(upstream.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return Err((status, "Upstream image fetch failed".to_string(), None));
    }

    let content_type = upstream
        .content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if content_type == "image/svg+xml"
        || (!content_type.is_empty()
            && !matches!(
                content_type.as_str(),
                "image/jpeg" | "image/png" | "image/gif" | "image/webp"
            ))
    {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Unsupported media type".to_string(),
            None,
        ));
    }
    if let Some(declared_size) = upstream.content_length
        && let Ok(declared_size) = declared_size.trim().parse::<i64>()
        && declared_size > config.max_bytes
    {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "Image too large".to_string(),
            None,
        ));
    }
    if upstream.body.len() as i64 > config.max_bytes {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "Image too large".to_string(),
            None,
        ));
    }
    let Some(detected_type) = detect_image_content_type(&upstream.body) else {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Invalid image payload".to_string(),
            None,
        ));
    };
    if !content_type.is_empty() && detected_type != content_type {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content type mismatch".to_string(),
            None,
        ));
    }
    Ok((upstream.body, detected_type))
}

async fn proxy_external_image(State(a): State<Shared>, req: Request) -> Response {
    let params = crate::web::raw_query_params(req.uri().query());
    let Some(raw_url) = params.get("url") else {
        return missing_field_422("query", "url");
    };
    let client_host = request_client_host(&req);
    let (body, detected_type) = match proxy_fetch_bytes(&a, raw_url, &client_host).await {
        Ok(result) => result,
        Err((status, message, retry_after)) => {
            let mut response = detail(status, message);
            if let Some(retry_after) = retry_after {
                response.headers_mut().insert(
                    header::RETRY_AFTER,
                    HeaderValue::from_str(&retry_after.to_string())
                        .unwrap_or(HeaderValue::from_static("1")),
                );
            }
            return response;
        }
    };

    let mut response = Response::new(axum::body::Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(detected_type),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    response.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn upload_fullbody(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    if name.contains('/') {
        return route_not_found();
    }
    let mut multipart = match Multipart::from_request(req, &()).await {
        Ok(multipart) => multipart,
        Err(_) => return missing_field_422("body", "file"),
    };
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut image_style = "anime".to_string();
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(_) => return missing_field_422("body", "file"),
        };
        let field_name = field.name().unwrap_or_default().to_string();
        match field_name.as_str() {
            "file" => {
                if file_bytes.is_none() {
                    match field.bytes().await {
                        Ok(bytes) => file_bytes = Some(bytes.to_vec()),
                        Err(_) => return missing_field_422("body", "file"),
                    }
                }
            }
            "image_style" => {
                if let Ok(text) = field.text().await {
                    image_style = text;
                }
            }
            _ => {}
        }
    }
    let Some(raw) = file_bytes else {
        return missing_field_422("body", "file");
    };

    let anima_dir = a.root.join("animas").join(&name);
    if !anima_dir.exists() {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    let assets_dir = anima_dir.join("assets");
    if let Err(err) = std::fs::create_dir_all(&assets_dir) {
        return detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to create assets directory: {err}"),
        );
    }
    if raw.len() > MAX_UPLOAD_BYTES {
        return detail(StatusCode::PAYLOAD_TOO_LARGE, "File too large (max 20 MB)");
    }
    if raw.len() < 8 {
        return detail(StatusCode::BAD_REQUEST, "Empty or invalid image file");
    }
    let is_png = raw.starts_with(b"\x89PNG\r\n\x1a\n");
    let is_jpeg = raw.starts_with(b"\xff\xd8\xff");
    if !(is_png || is_jpeg) {
        return detail(
            StatusCode::BAD_REQUEST,
            "Only PNG or JPEG uploads are supported",
        );
    }

    let out_name = if image_style == "realistic" {
        "avatar_fullbody_realistic.png"
    } else {
        "avatar_fullbody.png"
    };
    let out_path = assets_dir.join(out_name);
    let existing_mode = std::fs::metadata(&out_path)
        .ok()
        .map(|meta| meta.permissions().mode() & 0o777);
    let mode = existing_mode.unwrap_or(0o644);
    if let Err(err) = crate::rt::state::atomic_write_bytes(&out_path, &raw, Some(mode), true) {
        return detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to write uploaded image: {err}"),
        );
    }

    a.events.emit(
        "anima.assets_updated",
        json!({
            "name": name,
            "assets": [out_name],
            "errors": [],
        }),
    );

    Json(json!({
        "path": out_path.to_string_lossy().to_string(),
        "url": format!("/api/animas/{name}/assets/{out_name}"),
        "filename": out_name,
    }))
    .into_response()
}

async fn list_remake_previews(State(a): State<Shared>, Path(name): Path<String>) -> Response {
    if name.contains('/') {
        return route_not_found();
    }
    let anima_dir = a.root.join("animas").join(&name);
    if !anima_dir.exists() {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    let assets_dir = anima_dir.join("assets");
    let mut previews: Vec<String> = if assets_dir.exists() {
        std::fs::read_dir(&assets_dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter_map(|entry| {
                        let name = entry.file_name().to_str()?.to_string();
                        (name.starts_with("_preview_") && name.ends_with(".png")).then_some(name)
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    previews.sort();
    let mut backups: Vec<String> = std::fs::read_dir(&anima_dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_dir())
                .filter_map(|entry| {
                    let name = entry.file_name().to_str()?.to_string();
                    name.starts_with("assets_backup_").then_some(name)
                })
                .collect()
        })
        .unwrap_or_default();
    backups.sort();
    backups.reverse();
    let backup_id = backups.first().cloned();
    Json(json!({
        "previews": previews,
        "backup_id": backup_id,
    }))
    .into_response()
}

fn backup_dirs(anima_dir: &FsPath) -> Vec<PathBuf> {
    let mut backups: Vec<PathBuf> = std::fs::read_dir(anima_dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("assets_backup_"))
                })
                .collect()
        })
        .unwrap_or_default();
    backups.sort();
    backups.reverse();
    backups
}

async fn delete_remake_preview(State(a): State<Shared>, Path(name): Path<String>) -> Response {
    if name.contains('/') {
        return route_not_found();
    }
    let anima_dir = a.root.join("animas").join(&name);
    if !anima_dir.exists() {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    let backups = backup_dirs(&anima_dir);
    let Some(latest_backup) = backups.first() else {
        return detail(StatusCode::NOT_FOUND, "No backup found to restore");
    };
    let backup_used = latest_backup
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string();
    let assets_dir = anima_dir.join("assets");
    if assets_dir.exists() {
        let result = if assets_dir.is_dir() {
            std::fs::remove_dir_all(&assets_dir)
        } else {
            std::fs::remove_file(&assets_dir)
        };
        if let Err(err) = result {
            return detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to remove current assets: {err}"),
            );
        }
    }
    if let Err(err) = std::fs::rename(latest_backup, &assets_dir) {
        return detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to restore assets backup: {err}"),
        );
    }
    if let Ok(entries) = std::fs::read_dir(&assets_dir) {
        for entry in entries.filter_map(Result::ok) {
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if file_name.starts_with("_preview_") && file_name.ends_with(".png") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Json(json!({
        "status": "restored",
        "backup_used": backup_used,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{App, web_events::EventHub};
    use axum::body::Body;
    use axum::http::{Method, Request as HttpRequest};
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use std::fs;
    use std::sync::Arc;
    use tower::ServiceExt as _;

    #[derive(Clone)]
    struct FakeFetcher {
        responses: Arc<Mutex<VecDeque<Result<FetchResponse, FetchError>>>>,
        calls: Arc<Mutex<Vec<(String, Duration, Duration)>>>,
    }

    impl FakeFetcher {
        fn new(responses: Vec<Result<FetchResponse, FetchError>>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(responses.into())),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn calls(&self) -> Vec<(String, Duration, Duration)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Fetcher for FakeFetcher {
        fn fetch(
            &self,
            url: String,
            connect_timeout: Duration,
            read_timeout: Duration,
        ) -> Pin<Box<dyn Future<Output = Result<FetchResponse, FetchError>> + Send>> {
            let responses = self.responses.clone();
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap()
                    .push((url, connect_timeout, read_timeout));
                responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Err(FetchError::Other("no fake response".to_string())))
            })
        }
    }

    fn test_app(
        root: PathBuf,
        media_proxy: MediaProxyState,
        events: EventHub,
        read_only: bool,
    ) -> Shared {
        Arc::new(App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                &(root.clone()),
            )),
            c1b: Default::default(),
            root: root.clone(),
            state: root.join("state"),
            people: Default::default(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: Vec::new(),
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only,
            chat: Default::default(),
            events,
            cli: None,
            now: chrono::Utc::now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            media_proxy,
            voice: Default::default(),
            system: Default::default(),
        })
    }

    fn test_request(
        method: &str,
        target: &str,
        body: Vec<u8>,
        headers: &[(&str, String)],
        xff: Option<&str>,
    ) -> HttpRequest<Body> {
        let mut builder = HttpRequest::builder()
            .method(Method::from_bytes(method.as_bytes()).unwrap())
            .uri(target)
            .header("host", "127.0.0.1:18500")
            .header("accept", "*/*")
            .header("user-agent", "testclient");
        if let Some(xff) = xff {
            builder = builder.header("x-forwarded-for", xff);
        }
        if !matches!(method, "GET" | "HEAD") {
            builder = builder.header("origin", "http://127.0.0.1:18500");
        }
        for (key, value) in headers {
            builder = builder.header(*key, value);
        }
        let mut request = builder.body(Body::from(body)).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000))));
        request
    }

    fn multipart_body(
        boundary: &str,
        file: Option<(&str, &str, &[u8])>,
        image_style: Option<&str>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some((filename, content_type, data)) = file {
            out.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
                )
                .as_bytes(),
            );
            out.extend_from_slice(data);
            out.extend_from_slice(b"\r\n");
        }
        if let Some(style) = image_style {
            out.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"image_style\"\r\n\r\n{style}\r\n"
                )
                .as_bytes(),
            );
        }
        out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        out
    }

    fn snapshot_tree(root: &FsPath) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(base: &FsPath, path: &FsPath, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            let Ok(entries) = fs::read_dir(path) else {
                return;
            };
            let mut entries: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
            entries.sort();
            for path in entries {
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                if path.is_dir() {
                    out.push((rel, Vec::new()));
                    walk(base, &path, out);
                } else {
                    out.push((rel, fs::read(&path).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out
    }

    #[test]
    fn private_local_ip_matches_python_312_ipaddress() {
        let cases: &[(&str, bool)] = &[
            ("8.8.8.8", false),
            ("93.184.216.34", false),
            ("100.64.0.1", false),
            ("192.0.0.9", false),
            ("192.0.0.10", false),
            ("192.0.0.11", true),
            ("192.0.0.170", true),
            ("192.0.0.171", true),
            ("192.0.0.172", true),
            ("192.0.2.1", true),
            ("198.18.0.1", true),
            ("198.19.255.255", true),
            ("198.20.0.1", false),
            ("198.51.100.1", true),
            ("203.0.113.1", true),
            ("224.0.0.1", true),
            ("239.255.255.255", true),
            ("240.0.0.1", true),
            ("255.255.255.255", true),
            ("::1", true),
            ("::", true),
            ("::ffff:8.8.8.8", false),
            ("::ffff:10.0.0.1", true),
            ("::ffff:192.0.0.9", false),
            ("64:ff9b:1::1", true),
            ("100::1", true),
            ("2001::1", true),
            ("2001:1::1", false),
            ("2001:1::2", false),
            ("2001:1::3", true),
            ("2001:db8::1", true),
            ("2001:3::1", false),
            ("2001:4:112::1", false),
            ("2001:20::1", false),
            ("2001:30::1", false),
            ("2002::1", true),
            ("3fff::1", true),
            ("3fff:1000::1", false),
            ("fc00::1", true),
            ("fdff::1", true),
            ("fe80::1", true),
            ("fe7f::1", true),
            ("fec0::1", false),
            ("ff00::1", true),
            ("2001:200::1", false),
        ];
        for (text, expected) in cases {
            let ip: IpAddr = text.parse().unwrap();
            assert_eq!(
                is_private_or_local_ip(ip),
                *expected,
                "classification for {text}"
            );
        }
        for host in ["localhost", "LOCALHOST", " 127.0.0.1 ", "::1"] {
            assert!(is_private_or_local_host(host), "{host}");
        }
        assert!(!is_private_or_local_host("8.8.8.8"));
        assert!(!is_private_or_local_host("100.64.0.1"));
    }

    #[test]
    fn proxy_target_validation_errors_and_allowlist() {
        let open = MediaProxyConfig {
            mode: "open_with_scan".to_string(),
            allowed_domains: Vec::new(),
            ..MediaProxyConfig::default()
        };
        let allowlist = MediaProxyConfig {
            mode: "allowlist".to_string(),
            allowed_domains: vec!["8.8.8.8".to_string(), "images.example.com".to_string()],
            ..MediaProxyConfig::default()
        };
        let error = |result: Result<reqwest::Url, (StatusCode, &'static str)>| result.unwrap_err();

        assert_eq!(
            error(validate_proxy_target("http://8.8.8.8/a.png", &open, false)),
            (StatusCode::BAD_REQUEST, "Only HTTPS URLs are allowed")
        );
        assert_eq!(
            error(validate_proxy_target("", &open, false)),
            (StatusCode::BAD_REQUEST, "Only HTTPS URLs are allowed")
        );
        assert_eq!(
            error(validate_proxy_target("not a url", &open, false)),
            (StatusCode::BAD_REQUEST, "Only HTTPS URLs are allowed")
        );
        assert_eq!(
            error(validate_proxy_target("HTTP://8.8.8.8/a.png", &open, false)),
            (StatusCode::BAD_REQUEST, "Only HTTPS URLs are allowed")
        );
        assert_eq!(
            error(validate_proxy_target("https://", &open, false)),
            (StatusCode::BAD_REQUEST, "Invalid URL host")
        );
        assert_eq!(
            error(validate_proxy_target("https:///a.png", &open, false)),
            (StatusCode::BAD_REQUEST, "Invalid URL host")
        );
        assert_eq!(
            error(validate_proxy_target(
                "https://10.0.0.1/a.png",
                &open,
                false
            )),
            (StatusCode::BAD_REQUEST, "Blocked private/local address")
        );
        assert_eq!(
            error(validate_proxy_target(
                "https://example.org/a.png",
                &allowlist,
                false
            )),
            (StatusCode::FORBIDDEN, "Host is not in allowlist")
        );
        assert!(validate_proxy_target("https://8.8.8.8/a.png", &open, false).is_ok());
        assert!(validate_proxy_target("https://8.8.8.8/a.png", &allowlist, false).is_ok());
        assert!(validate_proxy_target("https://100.64.0.1/a.png", &open, false).is_ok());
        assert!(validate_proxy_target("https://192.0.0.9/a.png", &open, false).is_ok());

        assert_eq!(
            error(validate_proxy_target(
                "http://127.0.0.1:1234/a.png",
                &open,
                false
            )),
            (StatusCode::BAD_REQUEST, "Only HTTPS URLs are allowed")
        );
        assert!(validate_proxy_target("http://127.0.0.1:1234/a.png", &open, true).is_ok());
        assert_eq!(
            error(validate_proxy_target("http://10.0.0.1/a.png", &open, true)),
            (StatusCode::BAD_REQUEST, "Only HTTPS URLs are allowed")
        );
        assert_eq!(
            validate_proxy_target("http://127.0.0.1/a.png", &allowlist, true)
                .unwrap()
                .as_str(),
            "http://127.0.0.1/a.png"
        );

        assert!(is_host_allowed(
            "cdn.example.com",
            &["example.com".to_string()]
        ));
        assert!(is_host_allowed("EXAMPLE.COM", &["example.com".to_string()]));
        assert!(!is_host_allowed(
            "badexample.com",
            &["example.com".to_string()]
        ));
        assert!(!is_host_allowed("example.com", &[]));
    }

    #[test]
    fn rate_limit_window_expiry_clamping_and_per_state_buckets() {
        let base = Instant::now();
        let now = Arc::new(Mutex::new(base));
        let clock = {
            let now = now.clone();
            Arc::new(move || *now.lock().unwrap()) as Arc<dyn Fn() -> Instant + Send + Sync>
        };
        let state_a = MediaProxyState::new(Arc::new(FakeFetcher::new(Vec::new())), false)
            .with_clock(clock.clone());
        let state_b =
            MediaProxyState::new(Arc::new(FakeFetcher::new(Vec::new())), false).with_clock(clock);
        let config = MediaProxyConfig {
            rate_limit_requests: 2,
            rate_limit_window_s: 10,
            ..MediaProxyConfig::default()
        };

        assert_eq!(check_rate_limit(&state_a, "a", &config), None);
        assert_eq!(check_rate_limit(&state_a, "a", &config), None);
        assert_eq!(check_rate_limit(&state_a, "a", &config), Some(10));
        assert_eq!(check_rate_limit(&state_b, "a", &config), None);
        assert_eq!(check_rate_limit(&state_a, "b", &config), None);

        *now.lock().unwrap() = base + Duration::from_secs(3);
        assert_eq!(check_rate_limit(&state_a, "a", &config), Some(7));
        *now.lock().unwrap() = base + Duration::from_secs(10);
        assert_eq!(check_rate_limit(&state_a, "a", &config), None);

        let clamped = MediaProxyConfig {
            rate_limit_requests: 0,
            rate_limit_window_s: 0,
            ..MediaProxyConfig::default()
        };
        assert_eq!(check_rate_limit(&state_a, "c", &clamped), None);
        assert_eq!(check_rate_limit(&state_a, "c", &clamped), Some(1));
    }

    #[tokio::test]
    async fn proxy_route_uses_root_config_xff_rate_limit_and_fetcher_timeouts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        fs::write(
            root.join("config.json"),
            json!({
                "locale": "ja",
                "setup_complete": true,
                "system": {"mode": "server", "timezone": "Asia/Tokyo"},
                "server": {"media_proxy": {
                    "mode": "allowlist",
                    "allowed_domains": ["127.0.0.1"],
                    "max_bytes": 64,
                    "max_redirects": 3,
                    "timeout_connect_s": 1.5,
                    "timeout_read_s": 2.5,
                    "rate_limit_requests": 1,
                    "rate_limit_window_s": 10
                }},
                "animas": {}
            })
            .to_string(),
        )
        .unwrap();
        let png = b"\x89PNG\r\n\x1a\npayload".to_vec();
        let ok = || {
            Ok(FetchResponse {
                status: 200,
                content_type: Some("image/png".to_string()),
                content_length: Some(png.len().to_string()),
                location: None,
                body: png.clone(),
            })
        };
        let fetcher = FakeFetcher::new(vec![ok(), ok()]);
        let frozen = Instant::now();
        let state = MediaProxyState::new(Arc::new(fetcher.clone()), true)
            .with_clock(Arc::new(move || frozen));
        let app = test_app(root, state, EventHub::default(), false);
        let router = routes().with_state(app);
        let target = "/api/media/proxy?url=http%3A%2F%2F127.0.0.1%3A1%2Fa.png";

        let first = router
            .clone()
            .oneshot(test_request(
                "GET",
                target,
                Vec::new(),
                &[],
                Some("203.0.113.7"),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_body = axum::body::to_bytes(first.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(first_body.as_ref(), png.as_slice());
        let calls = fetcher.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "http://127.0.0.1:1/a.png");
        assert_eq!(calls[0].1, Duration::from_secs_f64(1.5));
        assert_eq!(calls[0].2, Duration::from_secs_f64(2.5));

        let limited = router
            .clone()
            .oneshot(test_request(
                "GET",
                target,
                Vec::new(),
                &[],
                Some("203.0.113.7"),
            ))
            .await
            .unwrap();
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.headers().get(header::RETRY_AFTER).unwrap(), "10");
        let body = axum::body::to_bytes(limited.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"detail": "Too many requests"})
        );
        assert_eq!(fetcher.calls().len(), 1);

        let other = router
            .oneshot(test_request(
                "GET",
                target,
                Vec::new(),
                &[],
                Some("203.0.113.8"),
            ))
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::OK);
        assert_eq!(fetcher.calls().len(), 2);
    }

    #[tokio::test]
    async fn upload_fullbody_writes_atomically_emits_event_and_preserves_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        fs::create_dir_all(root.join("animas/alice")).unwrap();
        let events = EventHub::default();
        let (client_id, mut rx) = events.connect();
        let app = test_app(
            root.clone(),
            MediaProxyState::default(),
            events.clone(),
            false,
        );
        let router = routes().with_state(app);
        let boundary = "----unit-boundary";
        let content_type = format!("multipart/form-data; boundary={boundary}");
        let png = b"\x89PNG\r\n\x1a\nunit-upload".to_vec();
        let body = multipart_body(boundary, Some(("upload.png", "image/png", &png)), None);
        let response = router
            .clone()
            .oneshot(test_request(
                "POST",
                "/api/animas/alice/assets/upload-fullbody",
                body,
                &[("content-type", content_type.clone())],
                Some("203.0.113.1"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let out_path = root.join("animas/alice/assets/avatar_fullbody.png");
        assert_eq!(
            serde_json::from_slice::<Value>(&response_body).unwrap(),
            json!({
                "path": out_path.to_string_lossy(),
                "url": "/api/animas/alice/assets/avatar_fullbody.png",
                "filename": "avatar_fullbody.png",
            })
        );
        assert_eq!(fs::read(&out_path).unwrap(), png);
        assert_eq!(
            fs::metadata(&out_path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let entries: Vec<_> = fs::read_dir(root.join("animas/alice/assets"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("avatar_fullbody.png")]
        );
        let frame: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(
            frame,
            json!({
                "type": "anima.assets_updated",
                "data": {
                    "name": "alice",
                    "assets": ["avatar_fullbody.png"],
                    "errors": [],
                },
            })
        );

        fs::set_permissions(&out_path, fs::Permissions::from_mode(0o600)).unwrap();
        let jpeg = b"\xff\xd8\xff-unit-overwrite".to_vec();
        let body = multipart_body(
            boundary,
            Some(("upload.jpg", "image/jpeg", &jpeg)),
            Some("anime"),
        );
        let response = router
            .clone()
            .oneshot(test_request(
                "POST",
                "/api/animas/alice/assets/upload-fullbody",
                body,
                &[("content-type", content_type.clone())],
                Some("203.0.113.1"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(fs::read(&out_path).unwrap(), jpeg);
        assert_eq!(
            fs::metadata(&out_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(rx.try_recv().is_ok());

        let realistic = b"\xff\xd8\xff-unit-realistic".to_vec();
        let body = multipart_body(
            boundary,
            Some(("upload.jpg", "image/jpeg", &realistic)),
            Some("realistic"),
        );
        let response = router
            .clone()
            .oneshot(test_request(
                "POST",
                "/api/animas/alice/assets/upload-fullbody",
                body,
                &[("content-type", content_type.clone())],
                Some("203.0.113.1"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            fs::read(root.join("animas/alice/assets/avatar_fullbody_realistic.png")).unwrap(),
            realistic
        );
        assert_eq!(
            fs::metadata(root.join("animas/alice/assets/avatar_fullbody_realistic.png"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert!(rx.try_recv().is_ok());

        let body = multipart_body(boundary, None, Some("realistic"));
        let missing = router
            .clone()
            .oneshot(test_request(
                "POST",
                "/api/animas/alice/assets/upload-fullbody",
                body,
                &[("content-type", content_type.clone())],
                Some("203.0.113.1"),
            ))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = axum::body::to_bytes(missing.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"detail": [{
                "type": "missing",
                "loc": ["body", "file"],
                "msg": "Field required",
                "input": null,
            }]})
        );

        let tiny = b"\x89PNG".to_vec();
        let body = multipart_body(boundary, Some(("tiny.png", "image/png", &tiny)), None);
        let invalid = router
            .clone()
            .oneshot(test_request(
                "POST",
                "/api/animas/alice/assets/upload-fullbody",
                body,
                &[("content-type", content_type.clone())],
                Some("203.0.113.1"),
            ))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(invalid.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"detail": "Empty or invalid image file"})
        );

        let unknown_body = multipart_body(boundary, Some(("upload.png", "image/png", &png)), None);
        let unknown = router
            .oneshot(test_request(
                "POST",
                "/api/animas/ghost/assets/upload-fullbody",
                unknown_body,
                &[("content-type", content_type)],
                Some("203.0.113.1"),
            ))
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(unknown.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"detail": "Anima not found: ghost"})
        );
        events.disconnect(client_id);
    }

    #[tokio::test]
    async fn remake_preview_read_only_get_and_delete_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let alice = root.join("animas/alice");
        let assets = alice.join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("_preview_b.png"), b"preview-b").unwrap();
        fs::write(assets.join("_preview_a.png"), b"preview-a").unwrap();
        fs::write(assets.join("avatar_fullbody.png"), b"current").unwrap();
        fs::create_dir_all(alice.join("assets_backup_001")).unwrap();
        fs::write(
            alice.join("assets_backup_001/avatar_fullbody.png"),
            b"old-1",
        )
        .unwrap();
        fs::create_dir_all(alice.join("assets_backup_002")).unwrap();
        fs::write(
            alice.join("assets_backup_002/avatar_fullbody.png"),
            b"old-2",
        )
        .unwrap();
        fs::write(
            alice.join("assets_backup_002/_preview_old.png"),
            b"old-preview",
        )
        .unwrap();
        fs::create_dir_all(root.join("animas/bob")).unwrap();

        let before = snapshot_tree(&root);
        let app = test_app(
            root.clone(),
            MediaProxyState::default(),
            EventHub::default(),
            true,
        );
        let router = routes().with_state(app);
        let response = router
            .clone()
            .oneshot(test_request(
                "GET",
                "/api/animas/alice/assets/remake-preview",
                Vec::new(),
                &[],
                Some("203.0.113.2"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "previews": ["_preview_a.png", "_preview_b.png"],
                "backup_id": "assets_backup_002",
            })
        );
        assert_eq!(snapshot_tree(&root), before, "GET preview must not write");

        let empty_get = router
            .clone()
            .oneshot(test_request(
                "GET",
                "/api/animas/bob/assets/remake-preview",
                Vec::new(),
                &[],
                Some("203.0.113.2"),
            ))
            .await
            .unwrap();
        assert_eq!(empty_get.status(), StatusCode::OK);
        let body = axum::body::to_bytes(empty_get.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"previews": [], "backup_id": null})
        );
        assert!(!root.join("animas/bob/assets").exists());

        let no_backup = router
            .clone()
            .oneshot(test_request(
                "DELETE",
                "/api/animas/bob/assets/remake-preview",
                Vec::new(),
                &[],
                Some("203.0.113.2"),
            ))
            .await
            .unwrap();
        assert_eq!(no_backup.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(no_backup.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"detail": "No backup found to restore"})
        );

        let deleted = router
            .oneshot(test_request(
                "DELETE",
                "/api/animas/alice/assets/remake-preview",
                Vec::new(),
                &[],
                Some("203.0.113.2"),
            ))
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
        let body = axum::body::to_bytes(deleted.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "status": "restored",
                "backup_used": "assets_backup_002",
            })
        );
        assert_eq!(
            fs::read(alice.join("assets/avatar_fullbody.png")).unwrap(),
            b"old-2"
        );
        assert!(!alice.join("assets/_preview_old.png").exists());
        assert!(!alice.join("assets_backup_002").exists());
        assert!(alice.join("assets_backup_001").exists());
        assert!(!alice.join("assets/_preview_a.png").exists());
        assert!(!alice.join("assets/avatar_fullbody.png").is_symlink());
    }
}
