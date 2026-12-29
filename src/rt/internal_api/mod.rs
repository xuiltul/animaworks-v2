//! v1 internal task/notification routes on the Rust full runtime.
//!
//! Seven `/api/internal/*` endpoints use per-caller internal auth and exact
//! v1 response/error shapes. The router is mounted only on the runtime server
//! (never on read-only preview servers); callers bind it to localhost.
use crate::rt::activity::Clock;
use crate::rt::assets::t;
use crate::rt::config::{config_path, load_config};
use crate::rt::internal_auth::{self, Caller, InternalAuth, Verdict, descendants_of};
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

mod board;
mod call_human;
mod company;
mod create;
mod goals;
mod interactions;
mod messages;
mod notify;
mod settings;
mod tasks;
mod timeline;
pub(crate) mod validation;
mod voice_meeting;

pub use call_human::CallHumanKeys;
pub use validation::ApiError;
pub(crate) use validation::parse_model_request;

/// Hook invoked when a route wakes or notifies an Anima lane.
pub type WakeHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Hook invoked when a route asks a running Anima to reload its config.
pub type ReloadHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Hook invoked with the exact v1 `body.model_dump()` payload for Web UI
/// notification broadcasts (`POST /api/internal/notify-web`).
pub type NotifyHook = Arc<dyn Fn(Value) + Send + Sync>;

/// Produces a fresh 16-character Board post id (`/api/internal/post-channel`).
pub type PostIdHook = Arc<dyn Fn() -> String + Send + Sync>;

/// Shared state for the internal API router.
#[derive(Clone)]
pub struct InternalApiState {
    pub data_dir: PathBuf,
    pub auth: InternalAuth,
    pub auth_mode: String,
    /// Process role snapshot taken at server startup. Routes pass this to the
    /// root-owned settings writers instead of reading `ANIMAWORKS_PROCESS_ROLE`
    /// from the process environment.
    pub process_role: String,
    pub wake: WakeHook,
    pub reload: ReloadHook,
    pub notify: NotifyHook,
    pub call_human_keys: Arc<std::sync::Mutex<CallHumanKeys>>,
    /// Injectable clock used by routes that persist timestamps; the runtime
    /// server wires it to `crate::rt::state::now_local`.
    pub clock: Clock,
    /// Injectable Board post-id generator; the runtime server wires it to a
    /// random 16-hex UUID slice (same shape as v1 `uuid.uuid4().hex[:16]`).
    pub new_post_id: PostIdHook,
    /// The server process environment, as v1's routes see `os.environ` (the Board writer
    /// resolves Slack tokens, endpoints and `ANIMAWORKS_DISABLE_EXTERNAL_SYNC` from it). The
    /// runtime server passes a snapshot taken at startup; tests pass an explicit map.
    pub env: Arc<std::collections::BTreeMap<String, String>>,
    /// The runtime WebSocket hub, when the runtime server mounts this router. Read-only
    /// preview servers never mount the internal API, so this is `None` in tests and previews.
    pub events: Option<crate::web_events::EventHub>,
}

impl InternalApiState {
    /// Wake an Anima lane through the server-wired hook.
    pub(crate) fn wake(&self, anima: &str, reason: &str) {
        (self.wake)(anima, reason);
    }

    pub(crate) fn now(&self) -> chrono::DateTime<chrono::FixedOffset> {
        (self.clock)()
    }

    pub(crate) fn board_runtime(&self) -> crate::rt::comms::channels::BoardRuntime {
        let runtime = crate::rt::comms::channels::BoardRuntime::new(
            self.data_dir.clone(),
            (*self.env).clone(),
            self.now(),
        );
        match &self.events {
            Some(events) => runtime.with_events(events.clone()),
            None => runtime,
        }
    }

    pub(crate) fn ensure_self(&self, caller: Option<&Caller>, claimed: &str) -> Option<ApiError> {
        match caller {
            None | Some(Caller::Operator) => None,
            Some(Caller::Anima(name)) => {
                if !claimed.is_empty() && claimed == name {
                    return None;
                }
                if self.auth_mode == "log" {
                    return None;
                }
                Some(identity_mismatch(name, claimed))
            }
        }
    }

    pub(crate) fn ensure_self_or_descendant(
        &self,
        caller: Option<&Caller>,
        claimed: &str,
    ) -> Option<ApiError> {
        let Some(Caller::Anima(name)) = caller else {
            return None;
        };
        if claimed.is_empty() || claimed == name {
            return self.ensure_self(caller, claimed);
        }
        if self.auth_mode == "log" {
            return None;
        }
        let descendants = load_config(config_path(Some(self.data_dir.as_path())))
            .ok()
            .map(|config| descendants_of(&config, name))
            .unwrap_or_default();
        if descendants.contains(claimed) {
            None
        } else {
            Some(subordinate_denied(name, claimed))
        }
    }

    /// v1 `is_direct_subordinate` auth check in `delegate-task`.
    pub(crate) fn ensure_direct_subordinate(
        &self,
        caller: Option<&Caller>,
        delegator: &str,
        target: &str,
    ) -> Option<ApiError> {
        let Some(Caller::Anima(name)) = caller else {
            return None;
        };
        let direct = load_config(config_path(Some(self.data_dir.as_path())))
            .ok()
            .and_then(|config| {
                config.animas.get(target).map(|target_cfg| {
                    target != delegator && target_cfg.supervisor.as_deref() == Some(delegator)
                })
            })
            .unwrap_or(false);
        if direct || self.auth_mode == "log" {
            None
        } else {
            Some(subordinate_denied(name, target))
        }
    }
}

fn identity_mismatch(caller: &str, claimed: &str) -> ApiError {
    let detail = t(
        "server.internal_identity_mismatch",
        &[("caller", caller), ("claimed", claimed)],
    );
    ApiError::detail(403, detail)
}

fn subordinate_denied(caller: &str, claimed: &str) -> ApiError {
    let detail = t(
        "server.internal_not_subordinate",
        &[("caller", caller), ("claimed", claimed)],
    );
    ApiError::detail(403, detail)
}

/// Caller identity attached to each request by the auth middleware.
#[derive(Clone, Debug)]
pub struct RequestCaller(pub Option<Caller>);

async fn authenticate(
    State(state): State<InternalApiState>,
    mut request: axum::extract::Request,
    next: Next,
) -> Response {
    let header = request
        .headers()
        .get(internal_auth::HEADER)
        .and_then(|value| value.to_str().ok());
    let caller = match internal_auth::require_caller(&state.auth, &state.auth_mode, header) {
        Verdict::Denied => {
            let path = request.uri().path();
            if matches!(
                path,
                "/api/internal/voice/meeting-chat"
                    | "/api/internal/voice/meeting-board"
                    | "/api/internal/voice/meeting-leave"
            ) {
                request.extensions_mut().insert(RequestCaller(None));
                return next.run(request).await;
            }
            let detail = t("server.internal_auth_required", &[]);
            return ApiError::detail(401, detail).into_response();
        }
        Verdict::Allowed(caller) => caller,
        Verdict::AllowedLogged => None,
    };
    request.extensions_mut().insert(RequestCaller(caller));
    next.run(request).await
}

/// Build the internal API router. Mount only on the runtime server, bound to
/// localhost; do not mount it in read-only preview servers.
pub fn router(state: InternalApiState) -> Router {
    Router::new()
        .route("/api/internal/tasks", get(tasks::internal_tasks))
        .route(
            "/api/internal/submit-tasks",
            post(tasks::internal_submit_tasks),
        )
        .route(
            "/api/internal/delegate-task",
            post(tasks::internal_delegate_task),
        )
        .route(
            "/api/internal/task-board-action",
            post(tasks::internal_task_board_action),
        )
        .route(
            "/api/internal/update-task",
            post(tasks::internal_update_task),
        )
        .route(
            "/api/internal/send-message",
            post(messages::internal_send_message),
        )
        .route(
            "/api/internal/message-sent",
            post(messages::internal_message_sent),
        )
        .route(
            "/api/internal/company/boundary",
            get(settings::internal_company_boundary),
        )
        .route(
            "/api/internal/company/assign",
            post(company::internal_company_assign),
        )
        .route(
            "/api/internal/company/split",
            post(company::internal_company_split),
        )
        .route(
            "/api/internal/anima/create",
            post(create::internal_anima_create),
        )
        .route(
            "/api/internal/animas/{target}/control",
            post(settings::internal_anima_control),
        )
        .route(
            "/api/internal/animas/{target}/prompt-settings",
            post(settings::internal_update_anima_prompt_setting),
        )
        .route(
            "/api/internal/workspace/grant",
            post(settings::internal_workspace_grant),
        )
        .route(
            "/api/internal/settings/anima-icon-template",
            post(settings::internal_persist_anima_icon_template),
        )
        .route(
            "/api/internal/post-channel",
            post(board::internal_post_channel),
        )
        .route(
            "/api/internal/notify-web",
            post(notify::internal_notify_web),
        )
        .route(
            "/api/internal/notification-mapping",
            post(notify::internal_notification_mapping),
        )
        .route(
            "/api/internal/call-human/confirm",
            post(notify::internal_call_human_confirm),
        )
        .route(
            "/api/internal/interaction/create",
            post(interactions::internal_interaction_create),
        )
        .route(
            "/api/internal/interaction/message-ts",
            post(interactions::internal_interaction_message_ts),
        )
        .route("/api/internal/timeline", get(timeline::internal_timeline))
        .route(
            "/api/internal/timeline/add",
            post(timeline::internal_timeline_add),
        )
        .route(
            "/api/internal/voice/meeting-chat",
            post(voice_meeting::internal_meeting_chat),
        )
        .route(
            "/api/internal/voice/meeting-board",
            post(voice_meeting::internal_meeting_board),
        )
        .route(
            "/api/internal/voice/meeting-leave",
            post(voice_meeting::internal_meeting_leave),
        )
        .route(
            "/api/internal/goals/report",
            post(goals::internal_goals_report),
        )
        .route(
            "/api/internal/goals/message",
            post(goals::internal_goals_message),
        )
        .layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .with_state(state)
}

pub(crate) fn host_response(
    result: Result<Value, crate::rt::mcp::tasks_host::HostError>,
) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            let status =
                StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (status, Json(error.body)).into_response()
        }
    }
}

pub(crate) fn json_string(map: &serde_json::Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}
