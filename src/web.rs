// Browser sessions are minted only on the owner-only Unix socket.
use super::*;
use axum::{
    body::Body,
    extract::{
        ConnectInfo, Request,
        ws::{Message, WebSocketUpgrade},
    },
    http::{HeaderValue, Method, header},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Response, Sse,
        sse::{Event as Frame, KeepAlive},
    },
};
use std::{
    collections::HashMap,
    convert::Infallible,
    net::SocketAddr,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// Static asset settings for the browser pages, frozen once when the server starts.
#[derive(Clone, Debug)]
pub struct StaticConfig {
    pub dir: PathBuf,
    pub version: String,
    pub base_path: String,
    /// The server's `PATH`, read once at start: v1 `shutil.which` (vault `op` availability)
    /// looks at the server process's `PATH`; handlers never read the process env.
    pub path_env: Option<String>,
    /// v1 `_LOG_SEARCH_DIRS` (`server/routes/logs_routes.py` 18-20): `Path.home()/.animaworks/logs`
    /// of the server user, fixed at server start (tests pass temp dirs).
    pub log_dirs: Vec<PathBuf>,
}

impl StaticConfig {
    pub fn with_path_env(self, path_env: Option<String>) -> Self {
        Self { path_env, ..self }
    }

    pub fn with_log_dirs(self, log_dirs: Vec<PathBuf>) -> Self {
        Self { log_dirs, ..self }
    }

    pub fn new(dir: PathBuf, version: String, base_path: String) -> Self {
        Self {
            dir,
            version,
            base_path,
            path_env: None,
            log_dirs: Vec::new(),
        }
    }

    /// v1 `_normalize_base_path`: `` or ``/`` become empty; otherwise one leading, no trailing `/`.
    pub fn normalize_base_path(raw: &str) -> String {
        if raw.is_empty() {
            return String::new();
        }
        let trimmed = raw.trim_matches('/');
        if trimmed.is_empty() {
            String::new()
        } else {
            format!("/{trimmed}")
        }
    }
}

impl Default for StaticConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static"),
            version: "0".to_string(),
            base_path: String::new(),
            path_env: None,
            log_dirs: Vec::new(),
        }
    }
}

fn epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug)]
struct StartupState {
    phase: String,
    detail: String,
    done_count: Option<i64>,
    total_count: Option<i64>,
    started_at: f64,
    ready_at: Option<f64>,
    error: Option<String>,
    tracking: bool,
    cancel_requested: bool,
}

/// v1 `core.infra.startup_progress`: the small state behind `/startup-status`.
#[derive(Clone, Debug)]
pub struct StartupProgress {
    inner: Arc<std::sync::Mutex<StartupState>>,
}

impl Default for StartupProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl StartupProgress {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(StartupState {
                phase: "ready".to_string(),
                detail: String::new(),
                done_count: None,
                total_count: None,
                started_at: epoch_seconds(),
                ready_at: None,
                error: None,
                tracking: false,
                cancel_requested: false,
            })),
        }
    }

    fn valid_phase(phase: &str) -> bool {
        matches!(
            phase,
            "ready" | "starting" | "preflight" | "spawning_animas" | "failed"
        )
    }

    fn begin_locked(state: &mut StartupState, detail: &str) {
        state.phase = "starting".to_string();
        state.detail = detail.to_string();
        state.done_count = None;
        state.total_count = None;
        state.started_at = epoch_seconds();
        state.ready_at = None;
        state.error = None;
        state.tracking = true;
        state.cancel_requested = false;
    }

    pub fn begin_startup(&self, detail: &str) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::begin_locked(&mut state, detail);
    }

    pub fn set_phase(
        &self,
        phase: &str,
        detail: Option<&str>,
        done_count: Option<i64>,
        total_count: Option<i64>,
        error: Option<&str>,
        reset_counts: bool,
    ) {
        if !Self::valid_phase(phase) {
            return;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if phase == "starting" {
            Self::begin_locked(&mut state, detail.unwrap_or(""));
            if let Some(done) = done_count {
                state.done_count = Some(done.max(0));
            }
            if let Some(total) = total_count {
                state.total_count = Some(total.max(0));
            }
            return;
        }
        let terminal = matches!(phase, "ready" | "failed");
        if !state.tracking && !terminal {
            return;
        }
        if let Some(detail) = detail {
            state.detail = detail.to_string();
        }
        if reset_counts {
            state.done_count = None;
            state.total_count = None;
        }
        if let Some(done) = done_count {
            state.done_count = Some(done.max(0));
        }
        if let Some(total) = total_count {
            state.total_count = Some(total.max(0));
        }
        if phase != "failed" {
            state.error = None;
        }
        if let Some(error) = error {
            state.error = Some(error.to_string());
        }
        state.phase = phase.to_string();
        if phase == "ready" {
            state.ready_at = Some(epoch_seconds());
        }
        if terminal {
            state.tracking = false;
            state.cancel_requested = false;
        }
    }

    pub fn request_cancel(&self) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.tracking {
            state.cancel_requested = true;
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_requested
    }

    pub fn snapshot(&self) -> Value {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = epoch_seconds();
        let status = if state.phase == "ready" {
            "ready"
        } else if state.phase == "failed" {
            "failed"
        } else {
            "starting"
        };
        json!({
            "status": status,
            "phase": state.phase,
            "detail": state.detail,
            "done_count": state.done_count,
            "total_count": state.total_count,
            "started_at": state.started_at,
            "ready_at": state.ready_at,
            "elapsed_seconds": (now - state.started_at).max(0.0),
            "error": state.error,
        })
    }
}

/// v1 i18n `startup.detail_*` for the server locales.
pub fn startup_detail(key: &str) -> String {
    crate::rt::assets::t(&format!("startup.detail_{key}"), &[])
}

#[derive(Clone)]
struct Browser {
    host: String,
    root: PathBuf,
    internal_auth: Arc<crate::rt::internal_auth::InternalAuth>,
    tickets: Arc<Mutex<BTreeMap<String, Instant>>>,
    sessions: Arc<Mutex<BTreeMap<String, Instant>>>,
    /// v1 `app.state.setup_complete`, shared with `App.setup` so `/complete` flips the gate
    /// immediately.
    setup_complete: Arc<std::sync::atomic::AtomicBool>,
    /// `App.read_only`: the preview serves the production DATA next to v1 and writes nothing.
    read_only: bool,
    static_config: StaticConfig,
    locale: String,
}
impl Browser {
    fn mint(&self) -> String {
        let mut map = self.tickets.lock().unwrap();
        map.retain(|_, t| t.elapsed().as_secs() < 60);
        let key = Uuid::new_v4().simple().to_string();
        map.insert(key.clone(), Instant::now());
        format!("http://{}/_login#{}", self.host, key)
    }
}
enum AuthFailure {
    Timeout,
    Failure,
}

async fn load_auth_timeout(root: PathBuf) -> Result<crate::auth::AuthConfig, AuthFailure> {
    let task = tokio::task::spawn_blocking(move || crate::auth::load_auth(&root));
    match tokio::time::timeout(crate::auth::AUTH_CHECK_TIMEOUT, task).await {
        Err(_) => Err(AuthFailure::Timeout),
        Ok(Err(_)) => Err(AuthFailure::Failure),
        Ok(Ok(Ok(config))) => Ok(config),
        Ok(Ok(Err(_))) => Err(AuthFailure::Failure),
    }
}

async fn session_username_timeout(
    root: PathBuf,
    config: crate::auth::AuthConfig,
    token: String,
    read_only: bool,
) -> Result<Option<String>, AuthFailure> {
    let task = tokio::task::spawn_blocking(move || {
        let ttl = crate::auth::session_ttl_days(&root).map_err(|_| AuthFailure::Failure)?;
        let now = crate::auth_write::now_utc();
        // v1 deletes an expired session from auth.json while validating it. The read-only
        // preview serves the production DATA next to v1 and must never write auth.json, so it
        // only checks the session there.
        let username = if read_only {
            crate::auth::validate_session(&config, &token, ttl, now)
                .map_err(|_| AuthFailure::Failure)?
                .map(|session| session.username.clone())
        } else {
            crate::auth_write::validate_session_and_revoke(&root, &config, &token, ttl, now)
                .map_err(|_| AuthFailure::Failure)?
                .map(|session| session.username.clone())
        };
        Ok::<_, AuthFailure>(username)
    });
    match tokio::time::timeout(crate::auth::AUTH_CHECK_TIMEOUT, task).await {
        Err(_) => Err(AuthFailure::Timeout),
        Ok(Err(_)) => Err(AuthFailure::Failure),
        Ok(Ok(Ok(username))) => Ok(username),
        Ok(Ok(Err(failure))) => Err(failure),
    }
}

fn auth_failure_response(failure: AuthFailure) -> Response {
    match failure {
        AuthFailure::Timeout => {
            let mut res = (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "Authentication temporarily unavailable"})),
            )
                .into_response();
            res.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            res
        }
        AuthFailure::Failure => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn auth_unauthorized(error: &str, path: &str) -> Response {
    vault_no_store(
        path,
        (StatusCode::UNAUTHORIZED, Json(json!({"error": error}))).into_response(),
    )
}

/// v1 `vault_response_cache_control` (`server/app.py` 1385-1390) is the outermost middleware:
/// a response `auth_guard` returns for `/api/vault/` still gets `no-store`. v1
/// `static_cache_control` sits inside `auth_guard` and never sees those responses.
fn vault_no_store(path: &str, mut response: Response) -> Response {
    if path.starts_with("/api/vault/") {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

fn redirect_response(location: &str) -> Response {
    let mut res = StatusCode::TEMPORARY_REDIRECT.into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        res.headers_mut().insert(header::LOCATION, value);
    }
    res.headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    res
}

fn base_prefixed(base_path: &str, path: &str) -> String {
    if base_path.is_empty() {
        return path.to_string();
    }
    if path.starts_with('/') {
        format!("{base_path}{path}")
    } else {
        format!("{base_path}/{path}")
    }
}

fn json_error(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn apply_static_cache(path: &str, res: &mut Response) {
    if path.starts_with("/_v/") {
        // `versioned_static` knows whether the version is the current one.
    } else if path.ends_with(".js")
        || path.ends_with(".css")
        || path.ends_with(".html")
        || path == "/"
        || path.starts_with("/workspace")
    {
        res.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        );
    } else if path.starts_with("/api/vault/") {
        res.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
}

fn apply_security_headers(res: &mut Response) {
    for (k, v) in [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("x-frame-options", "DENY"),
    ] {
        res.headers_mut().insert(k, v.parse().unwrap());
    }
}

fn vault_write_setup_message(locale: &str) -> &'static str {
    match locale {
        "en" => "Vault values cannot be changed until setup is complete",
        "ko" => "설정이 완료될 때까지 비밀 값을 변경할 수 없습니다",
        _ => "セットアップが完了するまで秘密を書き換えることはできません",
    }
}

fn header_str(headers: &axum::http::HeaderMap, name: axum::http::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn cookie_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookies| {
            cookies
                .split(';')
                .find_map(|cookie| cookie.trim().strip_prefix(&prefix))
        })
        .map(str::to_owned)
}

/// The Rust browser guard's origin/Host/Sec-Fetch-Site checks are kept only for paths/flows
/// v1 does not have (`_login`). v1 accepts loopback and
/// private-network Host/Origin values, not just the canonical `127.0.0.1:<port>`.
fn csrf_ok(req: &Request, canonical_host: &str) -> bool {
    let headers = req.headers();
    let host_ok = header_str(headers, header::HOST).is_some_and(|host| {
        host == canonical_host || crate::auth::is_trusted_host(&crate::auth::extract_host(host))
    });
    if !host_ok {
        return false;
    }
    if header_str(headers, header::HeaderName::from_static("sec-fetch-site"))
        .is_some_and(|site| site != "same-origin" && site != "none")
    {
        return false;
    }
    let origin = header_str(headers, header::ORIGIN);
    let needs_origin = !matches!(req.method(), &Method::GET | &Method::HEAD)
        || headers.contains_key(header::UPGRADE)
        || origin.is_some_and(|value| value != "null");
    !needs_origin
        || origin
            .is_some_and(|origin| crate::auth::is_trusted_host(&crate::auth::extract_host(origin)))
}

fn aw_v2_session(
    b: &Browser,
    cookie: &str,
    config: &crate::auth::AuthConfig,
) -> Option<Option<crate::auth::RequestUser>> {
    if cookie.is_empty() {
        return None;
    }
    if !b
        .sessions
        .lock()
        .unwrap()
        .get(cookie)
        .is_some_and(|started| started.elapsed().as_secs() < 3600)
    {
        return None;
    }
    Some(
        config
            .owner
            .as_ref()
            .map(|owner| crate::auth::RequestUser::from_auth_user(owner, "aw_v2")),
    )
}

async fn guard(State(b): State<Browser>, mut req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    // v1 auth_guard is HTTP middleware: `/ws` authenticates in the route itself
    // (`ws_auth`, v1 websocket_route.py). `/ws/voice/{name}` also authenticates in its
    // route (v1 voice.py) while still using this guard for setup and the
    // read-only preview's 403 below.
    if path == "/ws" {
        return next.run(req).await;
    }
    let is_rust_entry = path == "/_login";
    if is_rust_entry {
        if !csrf_ok(&req, &b.host) {
            return StatusCode::FORBIDDEN.into_response();
        }
        if path == "/_login" && method == Method::GET {
            return Html(r#"<!doctype html><meta charset=utf-8><title>AnimaWorks</title><body><script>
const ticket=location.hash.slice(1);history.replaceState(null,"","/_login");
fetch("/_login",{method:"POST",headers:{"X-AW-Ticket":ticket}}).then(r=>{if(r.ok)location.replace("/");else document.body.textContent="このリンクは失効しました。CLIから開き直してください。"})
</script>"#).into_response();
        }
        if path == "/_login" && method == Method::POST {
            let ticket = req
                .headers()
                .get("x-aw-ticket")
                .and_then(|s| s.to_str().ok())
                .unwrap_or_default();
            if b.tickets
                .lock()
                .unwrap()
                .remove(ticket)
                .is_none_or(|started| started.elapsed().as_secs() >= 60)
            {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            let id = Uuid::new_v4().simple().to_string();
            let mut sessions = b.sessions.lock().unwrap();
            sessions.retain(|_, started| started.elapsed().as_secs() < 3600);
            sessions.insert(id.clone(), Instant::now());
            return (
                [(
                    header::SET_COOKIE,
                    format!("aw_v2={id}; Path=/; HttpOnly; SameSite=Strict; Max-Age=3600"),
                )],
                StatusCode::NO_CONTENT,
            )
                .into_response();
        }
    }

    let aw_v2_cookie = cookie_value(req.headers(), "aw_v2").unwrap_or_default();
    let mut user: Option<crate::auth::RequestUser> = None;

    if !b.setup_complete.load(std::sync::atomic::Ordering::SeqCst)
        || crate::auth::is_health_path(&path)
    {
        // v1 auth_guard: setup skip and health paths run before loading auth.json.
    } else {
        let config = match load_auth_timeout(b.root.clone()).await {
            Ok(config) => config,
            Err(failure) => return vault_no_store(&path, auth_failure_response(failure)),
        };
        let internal_header = header_str(
            req.headers(),
            header::HeaderName::from_static("x-animaworks-internal-auth"),
        );
        let peer_ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|connect| connect.0.ip())
            .or_else(|| {
                req.extensions()
                    .get::<axum::extract::connect_info::MockConnectInfo<SocketAddr>>()
                    .map(|mock| mock.0.ip())
            });
        // v1 sees the client after uvicorn's proxy-header rewrite (latin-1 header text).
        let forwarded_for: Vec<String> = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .map(|v| v.as_bytes().iter().map(|&b| b as char).collect())
            .collect();
        let client_ip = crate::auth::uvicorn_client_host(peer_ip, &forwarded_for)
            .and_then(|host| host.parse::<std::net::IpAddr>().ok());
        let safe_localhost = config.trust_localhost
            && crate::auth::is_safe_localhost_request(
                client_ip,
                header_str(req.headers(), header::ORIGIN),
                header_str(req.headers(), header::HOST),
            );
        let bypass = if config.auth_mode == "local_trust"
            || (path.starts_with("/api/internal/")
                && b.internal_auth.verify(internal_header).is_some())
        {
            true
        } else {
            if safe_localhost && let Some(owner) = config.owner.as_ref() {
                user = Some(crate::auth::RequestUser::from_auth_user(owner, "localhost"));
            }
            safe_localhost
                || crate::auth::is_auth_whitelisted(&path)
                || (matches!(method, Method::GET | Method::HEAD)
                    && crate::auth::is_public_icon_asset(&path))
                || (!path.starts_with("/api/") && path != "/ws" && !path.starts_with("/ws/"))
                || path.starts_with("/ws/voice/")
        };
        if !bypass {
            let token = cookie_value(req.headers(), "session_token").filter(|v| !v.is_empty());
            let username = if let Some(token) = token {
                match session_username_timeout(b.root.clone(), config.clone(), token, b.read_only)
                    .await
                {
                    Ok(username) => username,
                    Err(failure) => return vault_no_store(&path, auth_failure_response(failure)),
                }
            } else {
                None
            };
            if let Some(username) = username {
                match crate::auth::find_user(&config, &username) {
                    Some(found) => {
                        user = Some(crate::auth::RequestUser::from_auth_user(found, "session"));
                    }
                    None => return auth_unauthorized("User not found", &path),
                }
            } else if let Some(aw_user) = aw_v2_session(&b, &aw_v2_cookie, &config) {
                if !csrf_ok(&req, &b.host) {
                    return StatusCode::FORBIDDEN.into_response();
                }
                user = aw_user;
            } else {
                return auth_unauthorized("Unauthorized", &path);
            }
        }
    }

    if !b.setup_complete.load(std::sync::atomic::Ordering::SeqCst) {
        let setup_allowed = path.starts_with("/api/setup")
            || path.starts_with("/setup")
            || path.starts_with("/_v/")
            || path.starts_with("/shared/")
            || path == "/modules/api.js";
        if setup_allowed {
            let mut res = next.run(req).await;
            apply_security_headers(&mut res);
            apply_static_cache(&path, &mut res);
            if !path.starts_with("/api/setup") {
                res.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("no-cache, no-store, must-revalidate"),
                );
            }
            return res;
        }
        if path == "/" {
            return redirect_response(&base_prefixed(&b.static_config.base_path, "/setup/"));
        }
        if path.starts_with("/api/") {
            let vault_write = path.starts_with("/api/vault/")
                && ((method == Method::PUT && path.starts_with("/api/vault/shared/"))
                    || (method == Method::POST
                        && (path == "/api/vault/sync/apply"
                            || path == "/api/vault/migrate-config"
                            || path.ends_with("/delete")
                            || path.ends_with("/rollback")
                            || path.ends_with("/reissue-token"))));
            if vault_write {
                let mut res = json_error(
                    StatusCode::FORBIDDEN,
                    json!({"error": vault_write_setup_message(&b.locale)}),
                );
                res.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                apply_security_headers(&mut res);
                return res;
            }
            let mut res = json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "Setup not yet complete"}),
            );
            apply_security_headers(&mut res);
            return res;
        }
        return redirect_response(&base_prefixed(&b.static_config.base_path, "/setup/"));
    }
    if path.starts_with("/api/setup") {
        let mut res = json_error(
            StatusCode::FORBIDDEN,
            json!({"error": "Setup already completed"}),
        );
        apply_security_headers(&mut res);
        return res;
    }
    if path.starts_with("/setup") {
        return redirect_response(&base_prefixed(&b.static_config.base_path, "/"));
    }
    if b.read_only
        && ((!matches!(method, Method::GET | Method::HEAD)
            && !matches!(
                path.as_str(),
                "/api/chat/ui-state" | "/api/system/frontend-logs"
            ))
            || path.starts_with("/ws/voice/")
            || path == "/api/webhooks/twilio/stream")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if path == "/api/auth/logout" && method == Method::POST {
        b.sessions.lock().unwrap().remove(&aw_v2_cookie);
    }
    if let Some(user) = user {
        req.extensions_mut().insert(user);
    }
    let mut res = next.run(req).await;
    apply_security_headers(&mut res);
    apply_static_cache(&path, &mut res);
    res
}

async fn strip_base_path(
    State(base_path): State<String>,
    mut req: Request,
    next: Next,
) -> Response {
    if !base_path.is_empty() {
        let raw = req.uri().path().to_string();
        let stripped = if raw == base_path {
            "/".to_string()
        } else if let Some(rest) = raw.strip_prefix(&format!("{base_path}/")) {
            format!("/{rest}")
        } else {
            raw.clone()
        };
        if stripped != raw {
            let path_and_query = match req.uri().query() {
                Some(query) => format!("{stripped}?{query}"),
                None => stripped,
            };
            let mut parts = req.uri().clone().into_parts();
            parts.path_and_query = Some(
                axum::http::uri::PathAndQuery::from_maybe_shared(path_and_query)
                    .expect("valid stripped path"),
            );
            *req.uri_mut() = axum::http::Uri::from_parts(parts).expect("valid stripped uri");
        }
    }
    next.run(req).await
}

async fn file(root: PathBuf, rel: &str) -> Result<Response, StatusCode> {
    let missing = StatusCode::NOT_FOUND;
    let root = tokio::fs::canonicalize(root).await.map_err(|_| missing)?;
    let path = tokio::fs::canonicalize(root.join(rel))
        .await
        .map_err(|_| missing)?;
    if !path.starts_with(root) || !path.is_file() {
        return Err(missing);
    }
    let bytes = tokio::fs::read(&path).await.map_err(|_| missing)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    Ok(([(header::CONTENT_TYPE, mime.as_ref())], Body::from(bytes)).into_response())
}

pub(crate) fn percent_decode_path(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn lexical_normalize(path: &std::path::Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => out.push("/"),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    out
}

fn resolve_path(path: &std::path::Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

fn media_with_charset(media: &str) -> String {
    if media.starts_with("text/") && !media.to_ascii_lowercase().contains("charset=") {
        format!("{media}; charset=utf-8")
    } else {
        media.to_string()
    }
}

fn versioned_mime(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "js" | "mjs" => "application/javascript",
        "css" => "text/css",
        "html" => "text/html",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" => "image/jpeg",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    }
}

fn static_mime(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

fn response_with_bytes(bytes: Vec<u8>, media: &str, cache: Option<&'static str>) -> Response {
    let content_type = HeaderValue::from_str(&media_with_charset(media))
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let mut res = Response::new(Body::from(bytes));
    res.headers_mut().insert(header::CONTENT_TYPE, content_type);
    if let Some(cache) = cache {
        res.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    }
    res
}

fn render_page(config: &StaticConfig, rel: &str, cache: &'static str) -> Response {
    let path = config.dir.join(rel);
    match fs::read_to_string(&path) {
        Ok(raw) => {
            let html = raw
                .replace("__AW_VERSION__", &config.version)
                .replace("__AW_BASE__", &config.base_path);
            let mut res = Html(html).into_response();
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
            res
        }
        Err(_) => json_error(StatusCode::NOT_FOUND, json!({"detail": "Not Found"})),
    }
}

async fn index_page(State(a): State<Shared>) -> Response {
    // `dist/` is the bundled UI that `scripts/build-web.mjs` writes for a release.
    let page = ["dist/index.html", "index.html"]
        .into_iter()
        .find(|page| a.static_config.dir.join(page).is_file())
        .unwrap_or("index.html");
    render_page(&a.static_config, page, "no-store")
}

/// The service worker must be served above everything it controls, and must always be
/// asked for again: a browser that kept an old one would never see an update.
async fn service_worker(State(a): State<Shared>) -> Response {
    let mut res = render_page(&a.static_config, "dist/sw.js", "no-cache");
    if res.status() == StatusCode::OK {
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/javascript"),
        );
    }
    res
}

async fn setup_page(State(a): State<Shared>) -> Response {
    render_page(&a.static_config, "setup/index.html", "no-store")
}

async fn workspace_page(State(a): State<Shared>) -> Response {
    render_page(&a.static_config, "workspace/index.html", "no-store")
}

async fn workspace_pixel_page(State(a): State<Shared>, req: Request) -> Response {
    let params = raw_query_params(req.uri().query());
    if !params.contains_key("mock") {
        return redirect_response(&base_prefixed(
            &a.static_config.base_path,
            "/workspace/?renderer=pixel",
        ));
    }
    render_page(&a.static_config, "workspace/pixel/index.html", "no-store")
}

async fn battle_page(State(a): State<Shared>, req: Request) -> Response {
    let params = raw_query_params(req.uri().query());
    if !params.contains_key("demo") && !params.contains_key("mock") {
        return redirect_response(&base_prefixed(
            &a.static_config.base_path,
            "/workspace/?view=battle",
        ));
    }
    render_page(&a.static_config, "battle/index.html", "no-store")
}

async fn versioned_static(
    State(a): State<Shared>,
    Path((version, rel)): Path<(String, String)>,
) -> Response {
    if rel.split('/').any(|part| part == "..") {
        return json_error(StatusCode::BAD_REQUEST, json!({"detail": "Invalid path"}));
    }
    let path = a.static_config.dir.join(&rel);
    if !path.is_file() {
        return json_error(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}));
    }
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_error(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}));
        }
    };
    // A page from before an update may still ask for the old version by name; what it gets
    // is the new file, which must not be remembered under the old name.
    let cache = if version == a.static_config.version {
        crate::web_cache::IMMUTABLE
    } else {
        "no-store"
    };
    response_with_bytes(bytes, versioned_mime(&path), Some(cache))
}

async fn pixel_scene(State(a): State<Shared>) -> Response {
    let path = a.root.join("workspace_pixel/scene.json");
    if !path.is_file() {
        return json_error(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}));
    }
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Invalid workspace scene"}),
            );
        }
    };
    let payload: Value = match serde_json::from_str(&text) {
        Ok(payload) => payload,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Invalid workspace scene"}),
            );
        }
    };
    if !payload.is_object() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail": "Invalid workspace scene"}),
        );
    }
    let mut res = Json(payload).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn pixel_asset(State(a): State<Shared>, Path(rel): Path<String>) -> Response {
    let assets_root = resolve_path(&a.root.join("workspace_pixel/assets"));
    let candidate = resolve_path(&assets_root.join(&rel));
    if !candidate.starts_with(&assets_root) {
        return json_error(
            StatusCode::BAD_REQUEST,
            json!({"detail": "Invalid asset path"}),
        );
    }
    if !candidate.is_file() {
        return json_error(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}));
    }
    let bytes = match tokio::fs::read(&candidate).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_error(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}));
        }
    };
    response_with_bytes(bytes, static_mime(&candidate), Some("no-store"))
}

async fn startup_status(State(a): State<Shared>) -> Response {
    let mut res = Json(a.startup.snapshot()).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn fallback(State(a): State<Shared>, req: Request) -> Result<Response, StatusCode> {
    let path = req.uri().path();
    if req.method() != Method::GET && req.method() != Method::HEAD {
        let mut res = json_error(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"detail": "Method Not Allowed"}),
        );
        res.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return Ok(res);
    }
    if let Some(api) = path.strip_prefix("/api/") {
        let v = match api {
            "dm" => json!([]),
            "system/available-models" => {
                let config =
                    crate::rt::config::load_config(Some(a.root.as_path())).unwrap_or_default();
                let env = a.cli.as_deref().unwrap_or(&crate::rt::cli_env::PROCESS_CLI);
                let params = raw_query_params(req.uri().query());
                let refresh = match crate::rt::internal_api::validation::query_bool_result(
                    params.get("refresh").map(String::as_str),
                    "refresh",
                ) {
                    Ok(value) => value,
                    Err(errors) => {
                        return Ok((
                            StatusCode::UNPROCESSABLE_ENTITY,
                            Json(crate::rt::internal_api::validation::validation_body(errors)),
                        )
                            .into_response());
                    }
                };
                crate::rt::model_discovery::available_models_payload(&a.root, &config, env, refresh)
            }
            "system/available-tools" => {
                let config = crate::rt::config::load_config(Some(a.root.as_path())).ok();
                let mut tools: Vec<&str> = vec![
                    "aws_collector",
                    "call_human",
                    "discord",
                    "enclave",
                    "github",
                    "gmail",
                    "google_calendar",
                    "google_sheets",
                    "google_tasks",
                    "image_gen",
                    "local_llm",
                    "meeting",
                    "notion",
                    "transcribe",
                    "web_search",
                    "x_search",
                ];
                if config
                    .as_ref()
                    .is_none_or(|c| c.external_messaging.slack.enabled)
                {
                    tools.push("slack");
                }
                if config
                    .as_ref()
                    .is_none_or(|c| c.external_messaging.chatwork.enabled)
                {
                    tools.push("chatwork");
                }
                tools.sort_unstable();
                json!({"tools": tools})
            }
            "system/connections" => {
                crate::runtime_control::disk_system_connections(&a.root, a.events.client_count())
            }
            "system/status" => crate::runtime_control::disk_system_status(&a.root).await,
            // v1 serves the health paths without auth and without touching disk ("they expose
            // nothing", server/app.py _HEALTH_PATHS). The runtime counts stay on the private
            // unix socket (`aw health`).
            "system/health" => json!({"status":"ok"}),
            _ => {
                return Ok(json_error(
                    StatusCode::NOT_FOUND,
                    json!({"detail": "Not Found"}),
                ));
            }
        };
        return Ok(Json(v).into_response());
    }
    let decoded = percent_decode_path(path);
    let rel = decoded.trim_start_matches('/');
    let root = match tokio::fs::canonicalize(&a.static_config.dir).await {
        Ok(root) => root,
        Err(_) => {
            return Ok(json_error(
                StatusCode::NOT_FOUND,
                json!({"detail": "Not Found"}),
            ));
        }
    };
    let candidate = match tokio::fs::canonicalize(root.join(rel)).await {
        Ok(candidate) => candidate,
        Err(_) => {
            return Ok(json_error(
                StatusCode::NOT_FOUND,
                json!({"detail": "Not Found"}),
            ));
        }
    };
    if !candidate.starts_with(&root) || !candidate.is_file() {
        return Ok(json_error(
            StatusCode::NOT_FOUND,
            json!({"detail": "Not Found"}),
        ));
    }
    let bytes = match tokio::fs::read(&candidate).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return Ok(json_error(
                StatusCode::NOT_FOUND,
                json!({"detail": "Not Found"}),
            ));
        }
    };
    Ok(response_with_bytes(bytes, static_mime(&candidate), None))
}

fn asset_value(
    path: &std::path::Path,
    filename: &str,
    base_url: &str,
    versioned: bool,
) -> Option<Value> {
    let meta = fs::metadata(path).ok()?;
    let url = if versioned {
        let secs = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        format!("{base_url}/{filename}?v={secs}")
    } else {
        format!("{base_url}/{filename}")
    };
    Some(json!({
        "filename": filename,
        "url": url,
        "size": meta.len(),
    }))
}

/// v1 `GET /api/animas/{name}/assets` (`server/routes/assets.py` `list_assets`).
async fn assets(
    State(a): State<Shared>,
    Path(name): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if has_encoded_slash(&[&name]) {
        return Err(api::fail(StatusCode::NOT_FOUND, "Not Found"));
    }
    let anima_dir = a.root.join("animas").join(&name);
    let listing = tokio::task::spawn_blocking(move || -> std::io::Result<Option<Vec<Value>>> {
        if !anima_dir.exists() {
            return Ok(None);
        }
        let assets_dir = anima_dir.join("assets");
        if !assets_dir.exists() {
            return Ok(Some(Vec::new()));
        }
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&assets_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let meta = std::fs::metadata(&path)?;
            entries.push((entry.file_name().to_string_lossy().into_owned(), meta.len()));
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(Some(
            entries
                .into_iter()
                .map(|(name, size)| json!({"name": name, "size": size}))
                .collect(),
        ))
    })
    .await;
    match listing {
        Ok(Ok(Some(v))) => Ok(Json(json!({"assets": v}))),
        Ok(Ok(None)) => Err(api::not_found(&name)),
        Ok(Err(_)) | Err(_) => Err(api::fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
        )),
    }
}

async fn metadata(
    State(a): State<Shared>,
    Path(name): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let anima_dir = a.root.join("animas").join(&name);
    if !anima_dir.exists() {
        return Err(api::not_found(&name));
    }
    let assets_dir = anima_dir.join("assets");
    let base_url = format!("/api/animas/{name}/assets");
    let display_mode = crate::rt::config::load_config(a.root.join("config.json"))
        .ok()
        .and_then(|config| {
            config
                .extra
                .get("image_gen")
                .and_then(|v| v.get("image_style"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|mode| !mode.is_empty())
        .unwrap_or_else(|| "anime".to_owned());
    let mut result = json!({
        "name": name,
        "assets": {},
        "assets_realistic": {},
        "animations": {},
        "colors": null,
        "display_mode": display_mode,
    });
    if assets_dir.exists() {
        for (key, filename) in [
            ("avatar_fullbody", "avatar_fullbody.png"),
            ("avatar_bustup", "avatar_bustup.png"),
            ("avatar_icon", "icon.png"),
            ("avatar_chibi", "avatar_chibi.png"),
            ("model_chibi", "avatar_chibi.glb"),
            ("model_rigged", "avatar_chibi_rigged.glb"),
        ] {
            let path = assets_dir.join(filename);
            if path.exists()
                && let Some(v) = asset_value(&path, filename, &base_url, true)
            {
                result["assets"][key] = v;
            }
        }
        for (key, filename) in [
            ("avatar_fullbody_realistic", "avatar_fullbody_realistic.png"),
            ("avatar_bustup_realistic", "avatar_bustup_realistic.png"),
            ("avatar_icon_realistic", "icon_realistic.png"),
        ] {
            let path = assets_dir.join(filename);
            if path.exists()
                && let Some(v) = asset_value(&path, filename, &base_url, true)
            {
                result["assets_realistic"][key] = v;
            }
        }
        let icon_png = assets_dir.join("icon.png");
        let icon_realistic = assets_dir.join("icon_realistic.png");
        if icon_png.is_file()
            && result["assets_realistic"]
                .get("avatar_icon_realistic")
                .is_none()
            && let Some(v) = asset_value(&icon_png, "icon.png", &base_url, false)
        {
            result["assets_realistic"]["avatar_icon_realistic"] = v;
        }
        if icon_realistic.is_file()
            && result["assets"].get("avatar_icon").is_none()
            && let Some(v) = asset_value(&icon_realistic, "icon_realistic.png", &base_url, false)
        {
            result["assets"]["avatar_icon"] = v;
        }
        let mut expressions = serde_json::Map::new();
        let mut realistic_expressions = serde_json::Map::new();
        for emotion in [
            "embarrassed",
            "laugh",
            "smile",
            "surprised",
            "thinking",
            "troubled",
        ] {
            let filename = format!("avatar_bustup_{emotion}.png");
            let path = assets_dir.join(&filename);
            if path.exists()
                && let Some(v) = asset_value(&path, &filename, &base_url, true)
            {
                expressions.insert(emotion.to_owned(), v);
            }
            let filename = format!("avatar_bustup_{emotion}_realistic.png");
            let path = assets_dir.join(&filename);
            if path.exists()
                && let Some(v) = asset_value(&path, &filename, &base_url, true)
            {
                realistic_expressions.insert(emotion.to_owned(), v);
            }
        }
        result["expressions"] = Value::Object(expressions);
        result["expressions_realistic"] = Value::Object(realistic_expressions);
        let mut files: Vec<PathBuf> = fs::read_dir(&assets_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        files.sort();
        for path in files {
            let Some(filename) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !path.is_file() || !filename.starts_with("anim_") || !filename.ends_with(".glb") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(anim_name) = stem.strip_prefix("anim_") else {
                continue;
            };
            if let Some(v) = asset_value(&path, filename, &base_url, true) {
                result["animations"][anim_name] = v;
            }
        }
    }
    let identity_path = anima_dir.join("IDENTITY.md");
    if identity_path.exists()
        && let Ok(text) = fs::read_to_string(&identity_path)
        && let Ok(re) = regex::Regex::new(
            r"(?:イメージカラー|image[_ ]?color|カラー)\s*[:：]\s*.*?(#[0-9A-Fa-f]{6})",
        )
        && let Some(hex) = re.captures(&text).and_then(|caps| caps.get(1))
    {
        result["colors"] = json!({"image_color": hex.as_str()});
    }
    Ok(Json(result))
}

#[derive(Deserialize, Default)]
struct FaceQuery {
    size: Option<String>,
    style: Option<String>,
}

async fn face(
    State(a): State<Shared>,
    Path((name, emotion)): Path<(String, String)>,
    Query(q): Query<FaceQuery>,
) -> Result<Response, (StatusCode, Json<Value>)> {
    const VALID_EMOTIONS: [&str; 7] = [
        "neutral",
        "smile",
        "laugh",
        "troubled",
        "surprised",
        "thinking",
        "embarrassed",
    ];
    if !VALID_EMOTIONS.contains(&emotion.as_str()) {
        return Err(api::bad("Invalid emotion"));
    }
    let size = q.size.as_deref().unwrap_or("S");
    if !matches!(size, "S" | "M") {
        return Err(api::bad("Invalid size; expected S or M"));
    }
    let style = q.style.as_deref().unwrap_or("anime");
    if !matches!(style, "anime" | "realistic") {
        return Err(api::bad("Invalid style; expected anime or realistic"));
    }
    let path = std::path::Path::new(&name);
    if name.is_empty()
        || name == "."
        || name == ".."
        || path.file_name().and_then(|s| s.to_str()) != Some(name.as_str())
    {
        return Err(api::bad("Invalid anima name"));
    }
    let animas_dir = a.root.join("animas");
    let anima_dir = animas_dir.join(&name);
    let resolved = anima_dir
        .canonicalize()
        .unwrap_or_else(|_| anima_dir.clone());
    let animas_resolved = animas_dir
        .canonicalize()
        .unwrap_or_else(|_| animas_dir.clone());
    if !resolved.starts_with(&animas_resolved) {
        return Err(api::bad("Invalid anima path"));
    }
    if !resolved.is_dir() {
        return Err(api::not_found(&name));
    }
    let assets_dir = resolved.join("assets");
    let source = web_faces::face_source(&assets_dir, &emotion, style)
        .ok_or_else(|| api::fail(StatusCode::NOT_FOUND, "Face asset not found"))?;
    let thumb_path = web_faces::resolve_face_thumbnail(
        &source,
        &assets_dir,
        &emotion,
        style,
        size,
        !a.read_only,
    )
    .map_err(|_| {
        api::fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unable to create face image",
        )
    })?;
    let bytes = fs::read(&thumb_path).map_err(|_| {
        api::fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unable to create face image",
        )
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/webp"),
            (header::CACHE_CONTROL, "public, max-age=0, must-revalidate"),
        ],
        Body::from(bytes),
    )
        .into_response())
}

async fn asset(
    State(a): State<Shared>,
    Path((name, f)): Path<(String, String)>,
) -> Result<Response, StatusCode> {
    let p = a.people.get(&name).ok_or(StatusCode::NOT_FOUND)?;
    if f.starts_with('.')
        || f.contains('/')
        || !matches!(
            f.rsplit('.').next(),
            Some("png" | "jpg" | "webp" | "glb" | "gif")
        )
    {
        return Err(BAD);
    }
    let dir = p.dir.join("assets");
    let f = if dir.join(&f).is_file() {
        f
    } else if f.starts_with("icon") {
        "icon.png".into()
    } else {
        "avatar_bustup.png".into()
    };
    file(dir, &f).await
}
fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_query(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn raw_query_params(raw: Option<&str>) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for pair in raw.unwrap_or("").split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.insert(percent_decode_query(key), percent_decode_query(value));
    }
    params
}

async fn feed(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let params = raw_query_params(req.uri().query());
    let mut errors = Vec::new();
    let min_user_items = match crate::rt::internal_api::validation::query_int(
        params.get("min_user_items").map(String::as_str),
        "min_user_items",
        10,
        1,
        50,
    ) {
        Ok(value) => value,
        Err(mut items) => {
            errors.append(&mut items);
            10
        }
    };
    let strict_thread = match crate::rt::internal_api::validation::query_bool_result(
        params.get("strict_thread").map(String::as_str),
        "strict_thread",
    ) {
        Ok(value) => value,
        Err(mut items) => {
            errors.append(&mut items);
            false
        }
    };
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(crate::rt::internal_api::validation::validation_body(errors)),
        ));
    }
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return Err(api::bad("Invalid Anima name"));
    }
    let raw_thread = params
        .get("thread_id")
        .map(String::as_str)
        .unwrap_or("default");
    let trimmed_thread = raw_thread.trim();
    let thread_id = if trimmed_thread.is_empty() {
        "default"
    } else {
        trimmed_thread
    };
    if thread_id.chars().count() > 36
        || !thread_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(api::bad(format!(
            "Invalid thread_id: {}. Must be 1-36 alphanumeric, underscore, or hyphen characters.",
            crate::web_channels::py_repr(thread_id)
        )));
    }
    let now = (a.now)().with_timezone(&crate::rt::state::app_offset());
    let offset = *now.offset();
    let before = params.get("before").map(String::as_str);
    if let Some(before) = before
        && let Err(message) =
            crate::rt::prompt_inputs::fsutil::parse_python_datetime(before, offset)
    {
        return Err(api::bad(message));
    }
    let anima_dir = a.root.join("animas").join(&name);
    if !anima_dir.is_dir() {
        return Err(api::not_found(&name));
    }
    let reader =
        crate::rt::prompt_inputs::activity::ActivityReader::with_data_dir(&anima_dir, &a.root, now);
    let feed = reader.conversation_feed(thread_id, before, min_user_items as usize, strict_thread);
    Ok(Json(feed))
}
fn default_chat_ui_state() -> serde_json::Map<String, Value> {
    let mut state = serde_json::Map::new();
    state.insert("version".to_string(), json!(1));
    state.insert("active_anima".to_string(), Value::Null);
    state.insert("anima_tabs".to_string(), json!([]));
    state.insert("thread_state".to_string(), json!({}));
    state
}

async fn chat_ui_username(
    a: &App,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
) -> Result<String, (StatusCode, Json<Value>)> {
    if let Some(axum::extract::Extension(user)) = user
        && !user.username.is_empty()
    {
        return Ok(user.username);
    }
    let config = load_auth_timeout(a.root.clone()).await.map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "internal error"})),
        )
    })?;
    if let Some(owner) = config.owner
        && !owner.username.is_empty()
    {
        return Ok(owner.username);
    }
    Err((
        StatusCode::UNAUTHORIZED,
        Json(json!({"detail": "Not authenticated"})),
    ))
}

async fn prefs(
    State(a): State<Shared>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let username = chat_ui_username(&a, user).await?;
    let path = a
        .root
        .join("shared/users")
        .join(&username)
        .join("chat_ui_state.json");
    let mut merged = default_chat_ui_state();
    if let Ok(text) = fs::read_to_string(&path)
        && let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&text)
    {
        for (key, value) in data {
            merged.insert(key, value);
        }
    }
    Ok(Json(json!({"state": Value::Object(merged)})))
}
async fn save(
    State(a): State<Shared>,
    user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
    Json(v): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let username = chat_ui_username(&a, user).await?;
    let Some(body) = v.as_object() else {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [{
                "type": "model_attributes_type",
                "loc": ["body"],
                "msg": "Input should be a valid dictionary or object to extract fields from"
            }]})),
        ));
    };
    let mut merged = default_chat_ui_state();
    match body.get("state") {
        None => {}
        Some(Value::Object(data)) => {
            for (key, value) in data {
                merged.insert(key.clone(), value.clone());
            }
        }
        Some(_) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": [{
                    "type": "dict_type",
                    "loc": ["body", "state"],
                    "msg": "Input should be a valid dictionary"
                }]})),
            ));
        }
    }
    merged.insert("version".to_string(), json!(1));
    // The read-only preview shares production's DATA: it answers as v1 but writes nothing.
    if a.read_only {
        return Ok(Json(json!({"status": "ok"})));
    }
    let path = a
        .root
        .join("shared/users")
        .join(&username)
        .join("chat_ui_state.json");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": "internal error"})),
            )
        })?;
    }
    let opts = crate::rt::state::JsonWriteOptions {
        indent: Some(2),
        trailing_newline: false,
        ..Default::default()
    };
    match crate::rt::state::atomic_write_json_opts(&path, &Value::Object(merged), &opts) {
        Ok(()) => Ok(Json(json!({"status": "ok"}))),
        Err(_) => Ok(Json(json!({"status": "error"}))),
    }
}
pub async fn chat(
    State(a): State<Shared>,
    Path(name): Path<String>,
    Json(v): Json<Value>,
) -> Result<Response, StatusCode> {
    let p = a.current(&name)?;
    if !p.enabled {
        return Err(StatusCode::FORBIDDEN);
    }
    if v["model"]
        .as_str()
        .is_some_and(|m| !m.is_empty() && m != p.model)
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let id = v["request_id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let thread = v["thread_id"].as_str().unwrap_or("default");
    let mut message = v["message"].as_str().ok_or(BAD)?.to_owned();
    if !data::valid(thread) || !data::valid(&id) || message.len() > 64000 {
        return Err(BAD);
    }
    if ["files", "images"].iter().any(|k| {
        v.get(k)
            .is_some_and(|x| x.as_array().is_none_or(|arr| !arr.is_empty()))
    }) {
        let work = a.state.join("work").join(&name).join(thread);
        fs::create_dir_all(&work).map_err(|_| ERR)?;
        if work.canonicalize().map_err(|_| ERR)? != work {
            return Err(BAD);
        }
        policy::check_work(&p, &work).map_err(|_| StatusCode::FORBIDDEN)?;
        let note = attachments::prepare(&p, &work, &v).await?;
        message = note;
    }
    let input = Input {
        message,
        thread_id: thread.into(),
        request_id: Some(id.clone()),
    };
    let response = submit(State(a), Path((name, "chat".into())), Json(input));
    // Keep the SSE transport alive while the CLI is working.
    let stream = async_stream::stream! {
    yield Ok::<Frame,Infallible>(Frame::default().event("stream_start").data(json!({"response_id":id}).to_string()));
    match response.await{
    Ok(Json(r)) if r["status"]=="done"=>{
    yield Ok(Frame::default().event("text_delta").data(json!({"text":r["response"]}).to_string()));
    yield Ok(Frame::default().event("done").data(json!({"summary":r["response"],"emotion":"neutral","images":[],"files":[]}).to_string()));
    }
    _=>yield Ok(Frame::default().event("error").data(json!({"message":"実行結果を確認できません。イベント履歴で状態を確認してください。"}).to_string()))
    }
    };
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}
pub(crate) struct WsAuthContext {
    pub client_ip: Option<std::net::IpAddr>,
    pub origin: Option<String>,
    pub host: Option<String>,
    pub token: Option<String>,
}

/// Extract the fields `ws_auth` needs (peer IP after uvicorn's proxy rewrite,
/// origin, host and session cookie) for both `/ws` and `/ws/voice/{name}`.
pub(crate) fn ws_auth_context(parts: &axum::http::request::Parts) -> WsAuthContext {
    let peer_ip = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect| connect.0.ip())
        .or_else(|| {
            parts
                .extensions
                .get::<axum::extract::connect_info::MockConnectInfo<SocketAddr>>()
                .map(|mock| mock.0.ip())
        });
    // Same uvicorn proxy-header rewrite as the HTTP auth guard.
    let forwarded_for: Vec<String> = parts
        .headers
        .get_all("x-forwarded-for")
        .iter()
        .map(|v| v.as_bytes().iter().map(|&b| b as char).collect())
        .collect();
    let client_ip = crate::auth::uvicorn_client_host(peer_ip, &forwarded_for)
        .and_then(|host| host.parse::<std::net::IpAddr>().ok());
    let origin = header_str(&parts.headers, header::ORIGIN).map(str::to_string);
    let host = header_str(&parts.headers, header::HOST).map(str::to_string);
    let token = cookie_value(&parts.headers, "session_token");
    WsAuthContext {
        client_ip,
        origin,
        host,
        token,
    }
}

pub(crate) async fn ws_auth(
    root: PathBuf,
    read_only: bool,
    client_ip: Option<std::net::IpAddr>,
    origin: Option<String>,
    host: Option<String>,
    token: Option<String>,
) -> Result<(), (u16, &'static str)> {
    let config = match load_auth_timeout(root.clone()).await {
        Ok(config) => config,
        Err(AuthFailure::Timeout) => return Err((1013, "Try again later")),
        Err(AuthFailure::Failure) => return Err((4001, "Unauthorized")),
    };
    if config.auth_mode == "local_trust" {
        return Ok(());
    }
    let safe_localhost = config.trust_localhost
        && crate::auth::is_safe_localhost_request(client_ip, origin.as_deref(), host.as_deref());
    if safe_localhost {
        return Ok(());
    }
    let Some(token) = token.filter(|v| !v.is_empty()) else {
        return Err((4001, "Unauthorized"));
    };
    match session_username_timeout(root, config, token, read_only).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err((4001, "Unauthorized")),
        Err(AuthFailure::Timeout) => Err((1013, "Try again later")),
        Err(AuthFailure::Failure) => Err((4001, "Unauthorized")),
    }
}

async fn ws(State(a): State<Shared>, req: Request) -> Response {
    let (mut parts, _body) = req.into_parts();
    let upgrade: WebSocketUpgrade = match <WebSocketUpgrade as axum::extract::FromRequestParts<
        Shared,
    >>::from_request_parts(&mut parts, &a)
    .await
    {
        Ok(upgrade) => upgrade,
        Err(rejection) => return axum::response::IntoResponse::into_response(rejection),
    };
    let auth = ws_auth_context(&parts);
    if let Err((code, reason)) = ws_auth(
        a.root.clone(),
        a.read_only,
        auth.client_ip,
        auth.origin,
        auth.host,
        auth.token,
    )
    .await
    {
        // v1 raises before accept; TestClient observes a close frame with these
        // codes/reasons while raw uvicorn returns HTTP 403. Accepting then closing
        // preserves the v1 client-visible codes for Rust websocket clients.
        return upgrade.on_upgrade(move |mut socket| async move {
            let _ = socket
                .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                    code,
                    reason: reason.into(),
                })))
                .await;
        });
    }
    let (client_id, rx) = a.events.connect();
    let upgrade = upgrade.max_message_size(16 << 20).max_frame_size(16 << 20);
    upgrade.on_upgrade(move |socket| async move {
        ws_session(a, socket, client_id, rx).await;
    })
}

async fn ws_session(
    a: Shared,
    mut socket: axum::extract::ws::WebSocket,
    client_id: u64,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    let mut protocol_ping = tokio::time::interval(crate::web_events::WS_PING_INTERVAL);
    protocol_ping.tick().await;
    let mut pong_deadline = Box::pin(tokio::time::sleep(crate::web_events::WS_PING_TIMEOUT));
    pong_deadline
        .as_mut()
        .reset(tokio::time::Instant::now() + std::time::Duration::from_secs(3600));
    let mut awaiting_pong = false;
    loop {
        tokio::select! {
            frame = rx.recv() => {
                let Some(frame) = frame else { break };
                if socket.send(Message::Text(frame.into())).await.is_err() {
                    break;
                }
            }
            msg = socket.recv() => {
                match msg {
                    None => break,
                    Some(Err(_)) => break,
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(Message::Text(text))) => {
                        a.events.handle_client_message(client_id, &text);
                    }
                    Some(Ok(Message::Pong(_))) => {
                        awaiting_pong = false;
                        pong_deadline.as_mut().reset(
                            tokio::time::Instant::now()
                                + std::time::Duration::from_secs(3600),
                        );
                    }
                    Some(Ok(_)) => {}
                }
            }
            _ = protocol_ping.tick() => {
                if awaiting_pong {
                    let _ = socket.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code: 1011,
                        reason: "ping timeout".into(),
                    }))).await;
                    break;
                }
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
                awaiting_pong = true;
                pong_deadline.as_mut().reset(
                    tokio::time::Instant::now() + crate::web_events::WS_PING_TIMEOUT,
                );
            }
            _ = &mut pong_deadline, if awaiting_pong => {
                let _ = socket.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                    code: 1011,
                    reason: "ping timeout".into(),
                }))).await;
                break;
            }
        }
    }
    a.events.disconnect(client_id);
}

pub fn routers(a: Shared, port: u16, private: Router) -> (Router, Router) {
    routers_with(a, port, private, None)
}

/// `lifecycle` replaces the preview's lifecycle, interrupt/trigger and state routes (runtime
/// mode passes `runtime_control::router`), inside the same auth guard and session store.
pub fn routers_with(
    a: Shared,
    port: u16,
    private: Router,
    lifecycle: Option<Router<Shared>>,
) -> (Router, Router) {
    let lifecycle = lifecycle.unwrap_or_else(|| {
        control::routes()
            .merge(control::lifecycle_routes())
            .merge(admin::enable_routes())
            .merge(admin::state_routes())
    });
    let b = Browser {
        host: format!("127.0.0.1:{port}"),
        root: a.root.clone(),
        internal_auth: a.internal_auth.clone(),
        tickets: Default::default(),
        sessions: Default::default(),
        setup_complete: a.setup.flag(),
        read_only: a.read_only,
        static_config: a.static_config.clone(),
        locale: rt::config::load_config(a.root.join("config.json"))
            .map(|config| config.locale)
            .unwrap_or_else(|_| "ja".to_string()),
    };
    let session = b.clone();
    let private = private.route(
        "/api/web/ticket",
        post(move || async move { Json(json!({"url":session.mint()})) }),
    );
    let browser = Router::new()
        .route(
            "/v2-marked.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../vendor/marked/marked.min.js"),
                )
            }),
        )
        .route("/api/animas/{name}/conversation/history", get(history))
        .route(
            "/api/animas/{name}/chat",
            post(crate::web_chat::blocking_chat)
                .layer(axum::extract::DefaultBodyLimit::max(100 << 20)),
        )
        .route("/api/animas/{name}/greet", post(crate::web_chat::greet))
        .route(
            "/api/animas/{name}/chat/compact",
            post(crate::web_chat::chat_compact),
        )
        .route(
            "/api/animas/{name}/chat/rewind",
            post(crate::web_chat::chat_rewind),
        )
        .route(
            "/api/animas/{name}/chat/stream",
            post(crate::web_chat::chat_stream)
                .layer(axum::extract::DefaultBodyLimit::max(100 << 20)),
        )
        .route(
            "/api/animas/{name}/chat/steer",
            post(crate::web_chat::chat_steer)
                .layer(axum::extract::DefaultBodyLimit::max(100 << 20)),
        )
        .route("/api/animas/{name}/assets", get(assets))
        .route("/api/animas/{name}/assets/metadata", get(metadata))
        .route("/api/animas/{name}/assets/{file}", get(asset))
        .route("/api/chat/ui-state", get(prefs).put(save))
        .route("/api/animas/{name}/conversation/feed", get(feed))
        .route(
            "/api/animas/{name}/conversation",
            get(crate::web_memory::get_conversation),
        )
        .route("/api/animas/{name}/sessions", get(sessions))
        .route(
            "/api/animas/{name}/conversation/bg",
            get(conversation_background),
        )
        .route(
            "/api/animas/{name}/conversation/tool-calls",
            get(conversation_tool_calls),
        )
        .route(
            "/api/animas/{name}/sessions/{session_id}",
            get(session_detail),
        )
        .route("/api/animas/{name}/transcripts/{date}", get(transcript))
        .route(
            "/api/animas/{name}/memory/graph",
            get(crate::web_memory::memory_graph),
        )
        .route(
            "/api/animas/{name}/episodes",
            get(crate::web_memory::list_episodes),
        )
        .route(
            "/api/animas/{name}/episodes/calendar",
            get(crate::web_memory::episode_calendar),
        )
        .route(
            "/api/animas/{name}/episodes/{date}",
            get(crate::web_memory::get_episode),
        )
        .route(
            "/api/animas/{name}/knowledge",
            get(crate::web_memory::list_knowledge),
        )
        .route(
            "/api/animas/{name}/knowledge/{topic}",
            get(crate::web_memory::get_knowledge),
        )
        .route(
            "/api/animas/{name}/procedures",
            get(crate::web_memory::list_procedures),
        )
        .route(
            "/api/animas/{name}/procedures/{proc}",
            get(crate::web_memory::get_procedure),
        )
        .route("/api/activity/running-tasks", get(activity_running_tasks))
        .route("/api/notifications/awaiting", get(notifications_awaiting))
        .route("/api/activity/recent", get(activity_recent))
        .route("/api/activity/group", get(activity_group))
        .route("/api/shared/users", get(shared_users))
        .route(
            "/api/animas/{name}/stream/active",
            get(crate::web_chat::get_active_stream),
        )
        .route(
            "/api/animas/{name}/stream/{response_id}/progress",
            get(crate::web_chat::get_stream_progress),
        )
        .route("/api/animas/{name}/assets/face/{emotion}", get(face))
        .route("/ws", get(ws))
        .route("/health", get(health))
        .route("/startup-status", get(startup_status))
        .route("/api/workspace/pixel/scene", get(pixel_scene))
        .route("/api/workspace/pixel/assets/{*path}", get(pixel_asset))
        .route("/", get(index_page))
        .route("/setup", get(setup_page))
        .route("/setup/", get(setup_page))
        .route("/workspace", get(workspace_page))
        .route("/workspace/", get(workspace_page))
        .route("/workspace/pixel", get(workspace_pixel_page))
        .route("/workspace/pixel/", get(workspace_pixel_page))
        .route("/battle", get(battle_page))
        .route("/battle/", get(battle_page))
        .route("/_v/{version}/{*path}", get(versioned_static))
        .route("/sw.js", get(service_worker))
        .merge(crate::api::routes())
        .merge(crate::web_system::routes())
        .merge(web_channels::routes())
        .merge(voice::routes())
        .merge(attachments::routes())
        .merge(crate::web_linked_files::routes())
        .merge(views::routes())
        .merge(web_taskboard::routes())
        .merge(admin::routes())
        .merge(crate::web_skills::routes())
        .merge(crate::web_animas_extra::routes())
        .merge(crate::web_goals::routes())
        .merge(crate::web_sesschat::routes())
        .merge(crate::web_logs::routes())
        .merge(settings::routes())
        .merge(crate::web_setup::routes())
        .merge(crate::web_assets_extra::routes())
        .merge(crate::web_assets_generate::routes())
        .merge(web_vault::routes())
        .merge(crate::hub_bridge::routes(
            std::env::var("AW_V2_HUB_UPSTREAM").ok(),
        ))
        .merge(lifecycle)
        .fallback(fallback)
        .with_state(a.clone());
    let browser = browser.layer(middleware::from_fn_with_state(b, guard));
    let base_path = a.static_config.base_path.clone();
    let browser = Router::new()
        .fallback_service(browser)
        .layer(middleware::from_fn_with_state(base_path, strip_base_path))
        .layer(middleware::from_fn(crate::web_cache::conditional_json))
        .layer(crate::web_cache::compression());
    (browser, private)
}

fn web_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}
fn sorted_files(dir: &std::path::Path, ext: &str) -> Vec<std::path::PathBuf> {
    let mut files: Vec<std::path::PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_file() && path.extension().and_then(|s| s.to_str()) == Some(ext)
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    files
}
fn activity_py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn activity_py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        // Python `str()` of a list or dict is its repr; these sidecar fields are strings in
        // practice, and the shared Python formatting helper is follow-up work (see notes).
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}

/// Python `str(value or "")`.
fn activity_py_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(value) if activity_py_truthy(value) => activity_py_str(value),
        _ => String::new(),
    }
}

fn busy_activities(sidecar: &serde_json::Map<String, Value>) -> Vec<Value> {
    const BUSY_PROCESS_KINDS: &[(&str, &str)] = &[
        ("heartbeat", "heartbeat"),
        ("cron", "cron"),
        ("cron_command", "cron"),
    ];
    let lanes: Vec<String> = sidecar
        .get("lanes")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let process_kinds: Vec<String> = sidecar
        .get("processes")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_object)
                .map(|process| activity_py_or_empty(process.get("kind")))
                .collect()
        })
        .unwrap_or_default();
    let lane_started_at = sidecar
        .get("lane_started_at")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let fallback_started = activity_py_or_empty(sidecar.get("busy_since"));

    let mut kinds: Vec<(String, String)> = Vec::new();
    for lane in &lanes {
        if lane == "chat" || lane.starts_with("conversation:") {
            kinds.push(("chat".to_string(), lane.clone()));
        } else if lane == "inbox" {
            kinds.push(("inbox".to_string(), lane.clone()));
        } else if lane == "background" {
            let mapped: Vec<String> = process_kinds
                .iter()
                .filter_map(|kind| {
                    BUSY_PROCESS_KINDS
                        .iter()
                        .find(|(from, _)| *from == kind.as_str())
                        .map(|(_, to)| (*to).to_string())
                })
                .collect();
            if !mapped.is_empty() {
                for kind in mapped {
                    kinds.push((kind, lane.clone()));
                }
            } else if !lanes
                .iter()
                .any(|item| item.starts_with("background-worker:"))
                && !process_kinds.iter().any(|kind| kind == "task")
            {
                kinds.push(("background".to_string(), lane.clone()));
            }
        }
    }

    let mut activities = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (kind, lane) in kinds {
        if !seen.insert(kind.clone()) {
            continue;
        }
        let started_at = match lane_started_at.get(&lane) {
            Some(value) if activity_py_truthy(value) => activity_py_str(value),
            _ => fallback_started.clone(),
        };
        activities.push(json!({"kind": kind, "started_at": started_at}));
    }
    activities
}

fn collect_running_background_tasks(
    root: &std::path::Path,
    anima_names: &[String],
) -> anyhow::Result<Vec<Value>> {
    let animas_dir = root.join("animas");
    let sidecar_dir = root.join("run").join("animas");
    let mut result = Vec::new();
    for name in anima_names {
        let mut tasks: Vec<Value> = Vec::new();
        let mut activities: Vec<Value> = Vec::new();
        let sidecar_path = sidecar_dir.join(format!("{name}.busy.json"));
        let parsed_sidecar: Option<serde_json::Map<String, Value>> =
            fs::read_to_string(&sidecar_path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| value.as_object().cloned());
        if let Some(sidecar) = parsed_sidecar
            && sidecar.get("is_busy") != Some(&Value::Bool(false))
        {
            let task_queue =
                crate::rt::board::queue::TaskQueueManager::new(animas_dir.join(name), true)?;
            let started_at = activity_py_or_empty(sidecar.get("busy_since"));
            let mut workers_by_slot: std::collections::BTreeMap<i64, Value> =
                std::collections::BTreeMap::new();
            if let Some(lanes) = sidecar.get("lanes").and_then(Value::as_array) {
                for lane in lanes.iter().filter_map(Value::as_str) {
                    if !lane.starts_with("background-worker:") {
                        continue;
                    }
                    let mut parts = lane.splitn(3, ':');
                    let prefix = parts.next().unwrap_or("");
                    let Some(slot_raw) = parts.next() else {
                        continue;
                    };
                    let Some(task_id) = parts.next() else {
                        continue;
                    };
                    if prefix != "background-worker" || task_id.is_empty() {
                        continue;
                    }
                    let Ok(slot_id) = slot_raw.trim().parse::<i64>() else {
                        continue;
                    };
                    let title = match task_queue.get_task_by_id(task_id)? {
                        Some(entry) => entry.summary,
                        None => task_id.to_string(),
                    };
                    workers_by_slot.insert(
                        slot_id,
                        json!({
                            "slot_id": slot_id,
                            "task_id": task_id,
                            "title": title,
                            "started_at": started_at,
                        }),
                    );
                }
            }
            tasks = workers_by_slot.into_values().collect();
            activities = busy_activities(&sidecar);
        }
        result.push(json!({
            "name": name,
            "tasks": tasks,
            "activities": activities,
        }));
    }
    Ok(result)
}

/// v1 `server/routes/sessions.py` 655-761: call_human notifications of the last 24 hours that
/// still wait for a reply, per anima. v1 caches per activity-log signature; the answer is the
/// same as reading afresh, which this does.
async fn notifications_awaiting(
    State(a): State<Shared>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let root = a.root.clone();
    let now_fn = a.now;
    let now = now_fn().with_timezone(&crate::rt::state::app_offset());
    let response = tokio::task::spawn_blocking(move || awaiting_notifications(&root, now))
        .await
        .map_err(|_| internal_error())?;
    Ok(Json(response))
}

fn awaiting_notifications(
    root: &std::path::Path,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Value {
    use crate::rt::prompt_inputs::activity::ActivityReader;
    let animas_dir = crate::rt::paths::animas_dir_in(root);
    // v1 lists every directory under animas/ (enabled or not) that does not start with ".".
    let mut names: Vec<String> = std::fs::read_dir(&animas_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_dir())
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .filter(|name| !name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    let since =
        crate::rt::system::external_tasks::python_isoformat(&(now - chrono::Duration::hours(24)));
    let types: Vec<String> = ["human_notify", "human_reply", "message_received"]
        .iter()
        .map(|t| t.to_string())
        .collect();
    let mut counts = serde_json::Map::new();
    let mut found = serde_json::Map::new();
    for name in names {
        let reader = ActivityReader::with_data_dir(&animas_dir.join(&name), root, now);
        let entries: Vec<_> = reader
            .recent(2, 5000, Some(&types), None)
            .into_iter()
            // Only chat-channel messages appear in the chat view; inbox traffic is not an answer.
            .filter(|entry| entry.r#type != "message_received" || entry.channel == "chat")
            .collect();
        let rows: Vec<Value> = reader
            .entries_to_messages(&entries)
            .into_iter()
            .filter(|message| {
                message.get("type").and_then(Value::as_str) == Some("human_notify")
                    && message
                        .get("needs_reply")
                        .map(|value| crate::web_channels::py_truthy(Some(value)))
                        .unwrap_or(true)
                    && !crate::web_channels::py_truthy(message.get("replied"))
            })
            .map(|message| {
                // v1 `str(message.get(key) or "")`.
                let text = |key: &str| match message.get(key) {
                    Some(value) if crate::web_channels::py_truthy(Some(value)) => {
                        crate::web_channels::py_str(value)
                    }
                    _ => String::new(),
                };
                let content = text("content");
                let preview: String = content
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(80)
                    .collect();
                json!({
                    "ts": text("ts"),
                    "subject": text("subject").chars().take(80).collect::<String>(),
                    "preview": preview,
                })
            })
            // v1 compares the ISO strings, not the times.
            .filter(|row| row["ts"].as_str().unwrap_or("") >= since.as_str())
            .collect();
        if !rows.is_empty() {
            counts.insert(name.clone(), json!(rows.len()));
            found.insert(name, Value::Array(rows));
        }
    }
    json!({"animas": counts, "items": found})
}

async fn activity_running_tasks(
    State(a): State<Shared>,
    req: Request,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let params = raw_query_params(req.uri().query());
    let anima = params.get("anima").cloned();
    let root = a.root.clone();
    let rows = tokio::task::spawn_blocking(move || {
        let anima_names = crate::rt::paths::enabled_anima_names_in(&root);
        let target_names = match anima.as_deref() {
            Some(name) if !name.is_empty() && anima_names.iter().any(|item| item == name) => {
                vec![name.to_string()]
            }
            _ => anima_names,
        };
        collect_running_background_tasks(&root, &target_names)
    })
    .await
    .map_err(|_| internal_error())?
    .map_err(|_| internal_error())?;
    let total: usize = rows
        .iter()
        .filter_map(|item| item.get("tasks").and_then(Value::as_array))
        .map(Vec::len)
        .sum();
    Ok(Json(json!({"animas": rows, "total": total})))
}

pub(crate) fn internal_error() -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": "internal error"})),
    )
}

fn missing_required_query(
    params: &HashMap<String, String>,
    fields: &[&str],
) -> Option<(StatusCode, Json<Value>)> {
    let mut errors = Vec::new();
    for field in fields {
        if params.contains_key(*field) {
            continue;
        }
        let body = crate::rt::internal_api::validation::query_missing(field).body;
        if let Some(items) = body.get("detail").and_then(Value::as_array) {
            errors.extend(items.iter().cloned());
        }
    }
    if errors.is_empty() {
        None
    } else {
        Some((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(crate::rt::internal_api::validation::validation_body(errors)),
        ))
    }
}

/// Starlette matches routes on the percent-decoded path, so a `%2F` inside a v1 path
/// parameter makes the route not match (404 `Not Found`). axum decodes the parameter after
/// matching; refuse the same values so `..%2F` cannot leave the anima's directories.
pub(crate) fn has_encoded_slash(params: &[&str]) -> bool {
    params.iter().any(|param| param.contains('/'))
}

pub(crate) fn route_not_found() -> (StatusCode, Json<Value>) {
    (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"})))
}

pub(crate) fn validated_thread_id(raw: &str) -> Result<String, (StatusCode, Json<Value>)> {
    let trimmed = raw.trim();
    let thread_id = if trimmed.is_empty() {
        "default"
    } else {
        trimmed
    };
    if thread_id.chars().count() > 36
        || !thread_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(api::bad(format!(
            "Invalid thread_id: {}. Must be 1-36 alphanumeric, underscore, or hyphen characters.",
            crate::web_channels::py_repr(thread_id)
        )));
    }
    Ok(thread_id.to_string())
}

async fn conversation_background(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let params = raw_query_params(req.uri().query());
    let mut errors = Vec::new();
    if let Some((_, Json(body))) = missing_required_query(&params, &["from_ts", "to_ts"])
        && let Some(items) = body.get("detail").and_then(Value::as_array)
    {
        errors.extend(items.iter().cloned());
    }
    let strict_thread = match crate::rt::internal_api::validation::query_bool_result(
        params.get("strict_thread").map(String::as_str),
        "strict_thread",
    ) {
        Ok(value) => value,
        Err(mut items) => {
            errors.append(&mut items);
            false
        }
    };
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(crate::rt::internal_api::validation::validation_body(errors)),
        ));
    }
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return Err(api::bad("Invalid Anima name"));
    }
    let raw_thread = params
        .get("thread_id")
        .map(String::as_str)
        .unwrap_or("default");
    let thread_id = validated_thread_id(raw_thread)?;
    let from_ts = params.get("from_ts").cloned().unwrap_or_default();
    let to_ts = params.get("to_ts").cloned().unwrap_or_default();
    let offset = crate::rt::state::app_offset();
    let (from_time, from_aware) =
        match crate::rt::prompt_inputs::fsutil::parse_python_datetime_with_awareness(
            &from_ts, offset,
        ) {
            Ok(value) => value,
            Err(message) => return Err(api::bad(message)),
        };
    let (to_time, to_aware) =
        match crate::rt::prompt_inputs::fsutil::parse_python_datetime_with_awareness(&to_ts, offset)
        {
            Ok(value) => value,
            Err(message) => return Err(api::bad(message)),
        };
    if from_aware != to_aware {
        return Err(api::bad(
            "can't compare offset-naive and offset-aware datetimes",
        ));
    }
    if from_time > to_time {
        return Err(api::bad("from_ts must be before or equal to to_ts"));
    }
    let anima_dir = a.root.join("animas").join(&name);
    if !anima_dir.is_dir() {
        return Err(api::not_found(&name));
    }
    let root = a.root.clone();
    let now_fn = a.now;
    let response = tokio::task::spawn_blocking(move || {
        let now = now_fn().with_timezone(&crate::rt::state::app_offset());
        let reader = crate::rt::prompt_inputs::activity::ActivityReader::with_data_dir(
            &anima_dir, &root, now,
        );
        reader.conversation_background(&thread_id, &from_ts, &to_ts, strict_thread)
    })
    .await
    .map_err(|_| internal_error())?;
    Ok(Json(response))
}

async fn conversation_tool_calls(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: Request,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let params = raw_query_params(req.uri().query());
    if let Some(error) = missing_required_query(&params, &["message_ts"]) {
        return Err(error);
    }
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return Err(api::bad("Invalid Anima name"));
    }
    let raw_thread = params
        .get("thread_id")
        .map(String::as_str)
        .unwrap_or("default");
    let thread_id = validated_thread_id(raw_thread)?;
    let anima_dir = a.root.join("animas").join(&name);
    if !anima_dir.is_dir() {
        return Err(api::not_found(&name));
    }
    let message_ts = params.get("message_ts").cloned().unwrap_or_default();
    let strict_thread = thread_id != "default";
    let root = a.root.clone();
    let now_fn = a.now;
    let tool_calls = tokio::task::spawn_blocking(move || {
        let now = now_fn().with_timezone(&crate::rt::state::app_offset());
        let reader = crate::rt::prompt_inputs::activity::ActivityReader::with_data_dir(
            &anima_dir, &root, now,
        );
        let mut calls = reader.conversation_tool_calls(&message_ts, &thread_id, strict_thread);
        if calls.as_ref().is_none_or(|calls| calls.is_empty())
            && thread_id != "default"
            && thread_id != "inbox"
        {
            calls = reader.thread_file_tool_calls(&thread_id, &message_ts);
        }
        calls.filter(|calls| !calls.is_empty())
    })
    .await
    .map_err(|_| internal_error())?;
    match tool_calls {
        Some(calls) => Ok(Json(json!({"tool_calls": calls}))),
        None => Err(api::fail(StatusCode::NOT_FOUND, "Tool calls not found")),
    }
}

async fn session_detail(
    State(a): State<Shared>,
    Path((name, session_id)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if has_encoded_slash(&[&name, &session_id]) {
        return Err(route_not_found());
    }
    let root = a.root.clone();
    let outcome = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, Value)> {
        let anima_dir = root.join("animas").join(&name);
        if !anima_dir.exists() {
            return Err((
                StatusCode::NOT_FOUND,
                json!({"detail": format!("Anima not found: {name}")}),
            ));
        }
        let stm = crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
            &anima_dir, "chat", "default",
        );
        let archive_dir = stm.archive_dir();
        let json_path = archive_dir.join(format!("{session_id}.json"));
        let md_path = archive_dir.join(format!("{session_id}.md"));
        if !json_path.exists() {
            return Err((
                StatusCode::NOT_FOUND,
                json!({"detail": "Session not found"}),
            ));
        }
        let text = fs::read_to_string(&json_path).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Session data corrupted"}),
            )
        })?;
        let data: Value = serde_json::from_str(&text).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Session data corrupted"}),
            )
        })?;
        let markdown = if md_path.exists() {
            fs::read_to_string(&md_path).unwrap_or_default()
        } else {
            String::new()
        };
        Ok(json!({
            "anima": name,
            "session_id": session_id,
            "data": data,
            "markdown": markdown,
        }))
    })
    .await
    .map_err(|_| internal_error())?;
    match outcome {
        Ok(value) => Ok(Json(value)),
        Err((code, body)) => Err((code, Json(body))),
    }
}

async fn transcript(
    State(a): State<Shared>,
    Path((name, date)): Path<(String, String)>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if has_encoded_slash(&[&name, &date]) {
        return Err(route_not_found());
    }
    let root = a.root.clone();
    let outcome = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, Value)> {
        let anima_dir = root.join("animas").join(&name);
        if !anima_dir.exists() {
            return Err((
                StatusCode::NOT_FOUND,
                json!({"detail": format!("Anima not found: {name}")}),
            ));
        }
        let model_config =
            crate::rt::config::load_model_config_in(&root, &anima_dir).map_err(|_| {
                let (code, Json(body)) = internal_error();
                (code, body)
            })?;
        let helper: crate::rt::memory::conversation::HelperLlm =
            Arc::new(|_| Box::pin(async { Ok::<String, anyhow::Error>(String::new()) }));
        let conv = crate::rt::memory::conversation::memory::ConversationMemory::new(
            &anima_dir,
            model_config,
            "default",
            helper,
        );
        let mut turns = conv.load_transcript(&date);
        crate::rt::chat_rewinds::retain_visible_transcript_entries(&anima_dir, &mut turns);
        Ok(json!({
            "anima": name,
            "date": date,
            "has_summary": false,
            "compressed_summary": "",
            "compressed_turn_count": 0,
            "turns": turns,
        }))
    })
    .await
    .map_err(|_| internal_error())?;
    match outcome {
        Ok(value) => Ok(Json(value)),
        Err((code, body)) => Err((code, Json(body))),
    }
}

async fn activity_group(
    State(a): State<Shared>,
    req: Request,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let params = raw_query_params(req.uri().query());
    if let Some(error) = missing_required_query(&params, &["anima", "id"]) {
        return Err(error);
    }
    let anima = params.get("anima").cloned().unwrap_or_default();
    let group_id = params.get("id").cloned().unwrap_or_default();
    let root = a.root.clone();
    let now_fn = a.now;
    let outcome = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, Value)> {
        let anima_names = crate::rt::paths::enabled_anima_names_in(&root);
        if !anima_names.iter().any(|name| name == &anima) {
            return Err((
                StatusCode::NOT_FOUND,
                json!({"error": format!("Anima not found: {anima}")}),
            ));
        }
        let anima_dir = root.join("animas").join(&anima);
        let offset = crate::rt::state::app_offset();
        let clock = Arc::new(move || now_fn().with_timezone(&offset));
        let logger = crate::rt::activity::ActivityLogger::with_clock_arc(&anima_dir, clock);
        match logger.find_group_by_id(&group_id, 24) {
            Some(group) => Ok(json!({"group": group})),
            None => Err((
                StatusCode::NOT_FOUND,
                json!({"error": "Activity group not found"}),
            )),
        }
    })
    .await
    .map_err(|_| internal_error())?;
    match outcome {
        Ok(value) => Ok(Json(value)),
        Err((status, body)) => Err((status, Json(body))),
    }
}

fn page_slice<T>(items: &[T], offset: i64, limit: i64) -> &[T] {
    let start = usize::try_from(offset.max(0)).unwrap_or(usize::MAX);
    if start >= items.len() {
        return &[];
    }
    let take = usize::try_from(limit.max(0)).unwrap_or(usize::MAX);
    let end = start.saturating_add(take).min(items.len());
    &items[start..end]
}

async fn activity_recent(
    State(a): State<Shared>,
    req: Request,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    use crate::rt::internal_api::validation::{query_bool_result, query_int, validation_body};
    let params = raw_query_params(req.uri().query());
    let mut errors = Vec::new();
    let mut parse_int = |field: &str, default: i64| match query_int(
        params.get(field).map(String::as_str),
        field,
        default,
        i64::MIN,
        i64::MAX,
    ) {
        Ok(value) => value,
        Err(mut items) => {
            errors.append(&mut items);
            default
        }
    };
    let hours = parse_int("hours", 48);
    let offset = parse_int("offset", 0);
    let limit = parse_int("limit", 200);
    let group_limit = parse_int("group_limit", 50);
    let group_offset = parse_int("group_offset", 0);
    let mut parse_bool =
        |field: &str| match query_bool_result(params.get(field).map(String::as_str), field) {
            Ok(value) => value,
            Err(mut items) => {
                errors.append(&mut items);
                false
            }
        };
    let grouped = parse_bool("grouped");
    let semantic = parse_bool("semantic");
    if !errors.is_empty() {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(validation_body(errors)),
        ));
    }

    let types: Option<Vec<String>> = params
        .get("event_type")
        .filter(|text| !text.is_empty())
        .map(|text| {
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        });
    let types = types.filter(|items| !items.is_empty());
    let group_types: Option<std::collections::HashSet<String>> = params
        .get("group_type")
        .filter(|text| !text.is_empty())
        .map(|text| {
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect::<std::collections::HashSet<_>>()
        });
    let group_types = group_types.filter(|items| !items.is_empty());

    let replay = params.get("replay").map(String::as_str) == Some("true");
    if semantic && !grouped {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "semantic replay requires grouped=true"})),
        ));
    }
    if semantic && !replay {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "semantic replay requires replay=true"})),
        ));
    }

    let limit = if replay {
        limit.clamp(1, 50_000)
    } else {
        limit.clamp(1, 500)
    };
    let offset = offset.max(0);
    let group_limit = group_limit.clamp(1, 200);
    let group_offset = group_offset.max(0);
    let per_anima_limit = if replay {
        0
    } else if grouped {
        group_offset
            .saturating_add(group_limit)
            .saturating_mul(40)
            .max(500)
    } else {
        offset.saturating_add(limit)
    };
    let anima = params.get("anima").cloned();
    let root = a.root.clone();
    let now_fn = a.now;
    let value = tokio::task::spawn_blocking(move || {
        let anima_names = crate::rt::paths::enabled_anima_names_in(&root);
        let target_names = match anima.as_deref() {
            Some(name) if !name.is_empty() && anima_names.iter().any(|item| item == name) => {
                vec![name.to_string()]
            }
            _ => anima_names,
        };
        let animas_dir = root.join("animas");
        let offset_fixed = crate::rt::state::app_offset();
        let mut all_entries: Vec<crate::rt::activity::ActivityEntry> = Vec::new();
        let mut any_capped = false;
        for name in target_names {
            let anima_dir = animas_dir.join(&name);
            if !anima_dir.exists() {
                continue;
            }
            let clock = Arc::new(move || now_fn().with_timezone(&offset_fixed));
            let logger = crate::rt::activity::ActivityLogger::with_clock_arc(&anima_dir, clock);
            let page = logger.recent_page(
                2,
                Some(hours as f64),
                per_anima_limit,
                0,
                types.as_deref(),
                None,
            );
            if page.has_more {
                any_capped = true;
            }
            for mut entry in page.entries {
                entry.anima_name = name.clone();
                all_entries.push(entry);
            }
        }
        all_entries.sort_by(|a, b| b.ts.cmp(&a.ts));
        if grouped {
            let total_events = all_entries.len();
            let chrono: Vec<_> = all_entries.into_iter().rev().collect();
            let mut all_groups_chrono =
                crate::rt::activity::group_by_trigger(&chrono);
            if let Some(group_types) = &group_types {
                all_groups_chrono.retain(|group| {
                    group
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|group_type| group_types.contains(group_type))
                });
            }
            let total_groups = all_groups_chrono.len();
            if semantic {
                let mut semantic_events =
                    crate::rt::activity::build_semantic_replay_events(&all_groups_chrono);
                semantic_events.sort_by(|a, b| {
                    let ats = a.get("ts").and_then(Value::as_str).unwrap_or("");
                    let bts = b.get("ts").and_then(Value::as_str).unwrap_or("");
                    bts.cmp(ats)
                });
                let total_semantic_events = semantic_events.len();
                let page_events = page_slice(&semantic_events, offset, limit).to_vec();
                json!({
                    "events": page_events,
                    "total": total_semantic_events,
                    "total_groups": total_groups,
                    "raw_total": total_events,
                    "offset": offset,
                    "limit": limit,
                    "has_more": (offset.saturating_add(limit) < total_semantic_events as i64) || any_capped,
                })
            } else {
                all_groups_chrono.reverse();
                let page_groups =
                    page_slice(&all_groups_chrono, group_offset, group_limit).to_vec();
                json!({
                    "groups": page_groups,
                    "total_groups": total_groups,
                    "total_events": total_events,
                    "group_offset": group_offset,
                    "group_limit": group_limit,
                    "has_more": (group_offset.saturating_add(group_limit) < total_groups as i64) || any_capped,
                })
            }
        } else {
            let total = all_entries.len();
            let page_entries = page_slice(&all_entries, offset, limit);
            let events: Vec<Value> = page_entries
                .iter()
                .map(|entry| Value::Object(entry.to_api_dict("")))
                .collect();
            json!({
                "events": events,
                "total": total,
                "offset": offset,
                "limit": limit,
                "has_more": (offset.saturating_add(limit) < total as i64) || any_capped,
            })
        }
    })
    .await
    .map_err(|_| internal_error())?;
    Ok(Json(value))
}

async fn shared_users(State(a): State<Shared>) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let root = a.root.clone();
    let users = tokio::task::spawn_blocking(move || {
        let users_dir = root.join("shared").join("users");
        if !users_dir.is_dir() {
            return json!([]);
        }
        let mut names: Vec<String> = fs::read_dir(&users_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_dir())
                    .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        json!(names)
    })
    .await
    .map_err(|_| internal_error())?;
    Ok(Json(users))
}

async fn sessions(
    State(a): State<Shared>,
    Path(name): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let anima_dir = a.root.join("animas").join(&name);
    if !anima_dir.exists() {
        return Err(api::not_found(&name));
    }
    let model_config = crate::rt::config::load_model_config_in(&a.root, &anima_dir)
        .map_err(|_| api::fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))?;
    let helper: crate::rt::memory::conversation::HelperLlm =
        Arc::new(|_| Box::pin(async { Ok::<String, anyhow::Error>(String::new()) }));
    let conv = crate::rt::memory::conversation::memory::ConversationMemory::new(
        &anima_dir,
        model_config,
        "default",
        helper,
    );
    let conv_state = conv.load();
    let active_conv = if conv_state.turns.is_empty() && conv_state.compressed_summary.is_empty() {
        Value::Null
    } else {
        json!({
            "exists": true,
            "turn_count": conv_state.turns.len(),
            "total_turn_count": conv_state.total_turn_count(),
            "last_timestamp": conv_state.turns.last().map(|t| t.timestamp.clone()).unwrap_or_default(),
            "first_timestamp": conv_state.turns.first().map(|t| t.timestamp.clone()).unwrap_or_default(),
            "has_summary": !conv_state.compressed_summary.is_empty(),
        })
    };
    let mut threads = Vec::new();
    let conv_dir = anima_dir.join("state").join("conversations");
    if conv_dir.is_dir() {
        for path in sorted_files(&conv_dir, "json") {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(data) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let turns = data
                .get("turns")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let compressed_turn_count = data
                .get("compressed_turn_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            threads.push(json!({
                "thread_id": path.file_stem().and_then(|s| s.to_str()).unwrap_or(""),
                "turn_count": turns.len(),
                "total_turn_count": turns.len() as i64 + compressed_turn_count,
                "last_timestamp": turns.last().and_then(|t| t.get("timestamp")).and_then(Value::as_str).unwrap_or(""),
                "has_summary": web_truthy(data.get("compressed_summary")),
            }));
        }
    }
    let stm =
        crate::rt::engine::litellm::shortterm::ShortTermMemory::new(&anima_dir, "chat", "default");
    let archive_dir = stm.archive_dir();
    let mut archived_sessions = Vec::new();
    if archive_dir.exists() {
        for path in sorted_files(&archive_dir, "json") {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(data) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let preview: String = data
                .get("original_prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(200)
                .collect();
            archived_sessions.push(json!({
                "id": stem,
                "timestamp": data.get("timestamp").cloned().unwrap_or_else(|| json!(stem)),
                "trigger": data.get("trigger").cloned().unwrap_or_else(|| json!("")),
                "turn_count": data.get("turn_count").cloned().unwrap_or_else(|| json!(0)),
                "context_usage_ratio": data.get("context_usage_ratio").cloned().unwrap_or_else(|| json!(0)),
                "original_prompt_preview": preview,
                "has_markdown": archive_dir.join(format!("{stem}.md")).exists(),
            }));
        }
    }
    let mut episodes = Vec::new();
    let episodes_dir = anima_dir.join("episodes");
    for path in
        crate::rt::prompt::readers::host_readable_glob_md(&episodes_dir, &anima_dir, &a.root, true)
    {
        let date = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let unresolved = episodes_dir.join(format!("{date}.md"));
        let preview: String = if unresolved.exists() {
            fs::read_to_string(&unresolved)
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect()
        } else {
            String::new()
        };
        episodes.push(json!({"date": date, "preview": preview}));
    }
    let mut transcripts = Vec::new();
    let transcripts_dir = anima_dir.join("transcripts");
    if transcripts_dir.is_dir() {
        for path in sorted_files(&transcripts_dir, "jsonl") {
            let date = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let count = fs::read_to_string(&path)
                .unwrap_or_default()
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            transcripts.push(json!({"date": date, "message_count": count}));
        }
    }
    Ok(Json(json!({
        "anima": name,
        "active_conversation": active_conv,
        "threads": threads,
        "archived_sessions": archived_sessions,
        "episodes": episodes,
        "transcripts": transcripts,
    })))
}
pub async fn active(State(a): State<Shared>, Path(name): Path<String>) -> Api {
    let active: bool = a
        .db
        .lock()
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE name=? AND kind='chat' AND status='running')",
            [name],
            |r| r.get(0),
        )
        .unwrap_or(false);
    Ok(Json(json!({"active":active})))
}

#[cfg(test)]
mod chat_ui_state_tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::Extension;
    use axum::http::{Method, Request, header};
    use std::fs;
    use tower::ServiceExt;

    fn frozen_now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00+09:00")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    fn test_app(root: &std::path::Path, read_only: bool) -> Shared {
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        Arc::new(App {
            c1b: Default::default(),
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(root)),
            voice: Default::default(),
            root: root.to_path_buf(),
            state,
            people: Default::default(),
            db: Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
            auto: Vec::new(),
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: frozen_now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            media_proxy: Default::default(),
            system: Default::default(),
        })
    }

    fn auth_fixture() -> &'static str {
        r#"{
  "auth_mode": "local_trust",
  "trust_localhost": true,
  "owner": {
    "username": "owner",
    "display_name": "Owner User",
    "bio": "bio",
    "password_hash": null,
    "role": "owner",
    "created_at": "2026-12-01T00:00:00+09:00"
  },
  "users": [],
  "token_version": 1,
  "sessions": {},
  "secret_key": "golden-web-api-secret"
}"#
    }

    #[tokio::test]
    async fn chat_ui_state_matches_v1_paths_and_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        let app = test_app(&root, false);

        let err = prefs(State(app.clone()), None).await.unwrap_err();
        assert_eq!(err.0, StatusCode::UNAUTHORIZED);
        assert_eq!(err.1.0, json!({"detail": "Not authenticated"}));

        fs::write(root.join("auth.json"), auth_fixture()).unwrap();
        let Json(body) = prefs(State(app.clone()), None).await.unwrap();
        assert_eq!(
            body,
            json!({"state": {
                "version": 1,
                "active_anima": null,
                "anima_tabs": [],
                "thread_state": {}
            }})
        );

        let owner_dir = root.join("shared/users/owner");
        fs::create_dir_all(&owner_dir).unwrap();
        let owner_file = owner_dir.join("chat_ui_state.json");
        fs::write(
            &owner_file,
            r#"{"version":1,"active_anima":"alice","anima_tabs":["alice","bob"],"thread_state":{"alice":"thread-a"}}"#,
        )
        .unwrap();
        let Json(body) = prefs(State(app.clone()), None).await.unwrap();
        assert_eq!(
            body,
            json!({"state": {
                "version": 1,
                "active_anima": "alice",
                "anima_tabs": ["alice", "bob"],
                "thread_state": {"alice": "thread-a"}
            }})
        );

        let alice_user = Extension(crate::auth::RequestUser {
            username: "alice".to_string(),
            display_name: "Alice".to_string(),
            bio: String::new(),
            role: "viewer".to_string(),
            has_password: false,
            auth_via: "session".to_string(),
        });
        let Json(body) = prefs(State(app.clone()), Some(alice_user.clone()))
            .await
            .unwrap();
        assert_eq!(
            body,
            json!({"state": {
                "version": 1,
                "active_anima": null,
                "anima_tabs": [],
                "thread_state": {}
            }})
        );

        let Json(body) = save(
            State(app.clone()),
            Some(alice_user),
            Json(json!({"state": {"active_anima": "bob", "extra": 2}})),
        )
        .await
        .unwrap();
        assert_eq!(body, json!({"status": "ok"}));
        let alice_file = root.join("shared/users/alice/chat_ui_state.json");
        let text = fs::read_to_string(&alice_file).unwrap();
        assert!(!text.ends_with('\n'));
        assert!(text.contains("\n  \"version\": 1,\n"));
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({
                "version": 1,
                "active_anima": "bob",
                "anima_tabs": [],
                "thread_state": {},
                "extra": 2
            })
        );

        let Json(body) = save(
            State(app.clone()),
            None,
            Json(json!({"state": {"version": 9, "extra": 3}})),
        )
        .await
        .unwrap();
        assert_eq!(body, json!({"status": "ok"}));
        let text = fs::read_to_string(&owner_file).unwrap();
        let saved: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(saved["version"], 1);
        assert_eq!(
            saved,
            json!({
                "version": 1,
                "active_anima": null,
                "anima_tabs": [],
                "thread_state": {},
                "extra": 3
            })
        );

        let err = save(State(app.clone()), None, Json(json!({"state": []})))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::UNPROCESSABLE_ENTITY);

        fs::remove_file(&owner_file).unwrap();
        fs::create_dir(&owner_file).unwrap();
        let Json(body) = prefs(State(app.clone()), None).await.unwrap();
        assert_eq!(body["state"]["active_anima"], Value::Null);
        let Json(body) = save(
            State(app.clone()),
            None,
            Json(json!({"state": {"active_anima": "alice"}})),
        )
        .await
        .unwrap();
        assert_eq!(body, json!({"status": "error"}));
    }

    #[tokio::test]
    async fn preview_read_only_refuses_log_level_post_and_answers_chat_and_logs_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        fs::create_dir_all(&root).unwrap();
        let seed =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web/seed/data");
        fs::copy(seed.join("auth.json"), root.join("auth.json")).unwrap();
        fs::copy(seed.join("config.json"), root.join("config.json")).unwrap();
        let app = test_app(&root, true);
        let (browser, _private) = routers(app, 18500, Router::new());

        async fn send(browser: &Router, method: Method, uri: &str, body: &str) -> Response {
            let content_type = if method == Method::PUT {
                "application/json"
            } else {
                "text/plain"
            };
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, "127.0.0.1:18500")
                .header(header::ORIGIN, "http://127.0.0.1:18500")
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(body.to_string()))
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(std::net::SocketAddr::new(
                    std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                    50000,
                )));
            browser.clone().oneshot(req).await.unwrap()
        }

        let resp = send(
            &browser,
            Method::POST,
            "/api/system/log-level",
            r#"{"level":"DEBUG"}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let resp = send(&browser, Method::GET, "/api/system/log-level", "").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"level": "INFO"})
        );

        let resp = send(
            &browser,
            Method::PUT,
            "/api/chat/ui-state",
            r#"{"state":{"active_anima":"bob"}}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"status": "ok"})
        );
        // The preview shares production's DATA and writes nothing there.
        assert!(!root.join("shared/users").exists());

        let resp = send(
            &browser,
            Method::POST,
            "/api/system/frontend-logs",
            r#"[{"level":"info","msg":"preview"}]"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"ok": true, "count": 1})
        );
        assert!(!root.join("logs").exists());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use rusqlite::Connection;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    fn test_app(root: &Path, read_only: bool) -> Shared {
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        Arc::new(App {
            c1b: Default::default(),
            system: Default::default(),
            voice: Default::default(),
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(root)),
            root: root.to_path_buf(),
            state,
            people: Default::default(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: chrono::Utc::now,
            static_config: StaticConfig::default(),
            startup: Default::default(),
            media_proxy: Default::default(),
        })
    }

    fn write_setup_config(root: &Path) {
        let mut config = crate::rt::config::Config::default().to_value();
        config["setup_complete"] = json!(true);
        fs::write(
            root.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    fn request(method: Method, uri: &str) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:18500")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000))));
        request
    }

    async fn call(app: &Shared, method: Method, uri: &str) -> (u16, Value) {
        let (browser, _private) = routers(app.clone(), 18500, Router::new());
        let response = browser.oneshot(request(method, uri)).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn data_with_alice() -> (tempfile::TempDir, PathBuf, Shared) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("animas/alice")).unwrap();
        write_setup_config(&root);
        let app = test_app(&root, false);
        (temp, root, app)
    }

    #[tokio::test]
    async fn assets_returns_empty_list_when_assets_dir_missing() {
        let (_temp, _root, app) = data_with_alice();
        let (status, body) = call(&app, Method::GET, "/api/animas/alice/assets").await;
        assert_eq!(status, 200);
        assert_eq!(body, json!({"assets": []}));
    }

    #[tokio::test]
    async fn assets_returns_files_only_sorted_with_sizes() {
        let (_temp, root, app) = data_with_alice();
        let assets_dir = root.join("animas/alice/assets");
        fs::create_dir_all(assets_dir.join("nested")).unwrap();
        fs::write(assets_dir.join("b.txt"), b"bb").unwrap();
        fs::write(assets_dir.join("a.png"), b"a").unwrap();
        fs::write(assets_dir.join("nested/c.txt"), b"ccc").unwrap();
        let (status, body) = call(&app, Method::GET, "/api/animas/alice/assets").await;
        assert_eq!(status, 200);
        assert_eq!(
            body,
            json!({"assets": [
                {"name": "a.png", "size": 1},
                {"name": "b.txt", "size": 2}
            ]})
        );
    }

    #[tokio::test]
    async fn assets_missing_anima_returns_404() {
        let (_temp, _root, app) = data_with_alice();
        let (status, body) = call(&app, Method::GET, "/api/animas/ghost/assets").await;
        assert_eq!(status, 404);
        assert_eq!(body, json!({"detail": "Anima not found: ghost"}));
    }

    #[tokio::test]
    async fn assets_encoded_slash_returns_404() {
        let (_temp, _root, app) = data_with_alice();
        let (status, body) = call(&app, Method::GET, "/api/animas/a%2Fb/assets").await;
        assert_eq!(status, 404);
        assert_eq!(body, json!({"detail": "Not Found"}));
    }

    #[tokio::test]
    async fn assets_read_error_returns_500() {
        let (_temp, root, app) = data_with_alice();
        fs::write(root.join("animas/alice/assets"), b"not a directory").unwrap();
        let (status, body) = call(&app, Method::GET, "/api/animas/alice/assets").await;
        assert_eq!(status, 500);
        assert_eq!(body, json!({"detail": "internal error"}));
    }
}
