//! The owner socket mints a single-use, single-profile browser grant.
//! Meeting participants never receive an owner session or a tool-enabled chat.
use super::*;
use axum::{
    extract::Request,
    http::{Method, header},
    response::{IntoResponse, Response},
};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
#[derive(Clone)]
struct Grant {
    name: String,
    at: Instant,
}
#[derive(Default)]
struct Inner {
    tickets: BTreeMap<String, Grant>,
    sessions: BTreeMap<String, Grant>,
    live: BTreeMap<String, mpsc::Sender<Action>>,
}
#[derive(Default, Clone)]
pub struct Meetings(Arc<Mutex<Inner>>);
pub struct Action {
    pub msg: Value,
    pub reply: oneshot::Sender<Value>,
}
#[derive(Clone)]
pub struct Access {
    pub id: String,
    pub end: Instant,
}

pub fn allowed(a: &Shared, name: &str, action: &str) -> Result<(), StatusCode> {
    let p = a.current(name)?;
    if !p.enabled
        || control::paused(a, name)
        || policy::external(&p, "meeting", action, true).is_err()
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}
impl Meetings {
    pub fn private(&self, a: Shared, router: Router) -> Router {
        let b = self.clone();
        let issuer = a.clone();
        let issue = move |Path(name): Path<String>| async move {
            allowed(&issuer, &name, "join")?;
            if !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            {
                return Err(StatusCode::FORBIDDEN);
            }
            let id = Uuid::new_v4().simple().to_string();
            let mut l = b.0.lock().unwrap();
            l.tickets.retain(|_, v| v.at.elapsed().as_secs() < 60);
            l.tickets.insert(
                id.clone(),
                Grant {
                    name,
                    at: Instant::now(),
                },
            );
            Ok::<_, StatusCode>((
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({"ticket":id})),
            ))
        };
        let mut router = router.route("/api/meeting/{name}/ticket", post(issue));
        for kind in ["meeting-board", "meeting-chat", "meeting-leave"] {
            let b = self.clone();
            let state = a.clone();
            router = router.route(
                &format!("/api/internal/voice/{kind}"),
                post(move |Json(data): Json<Value>| async move {
                    allowed(
                        &state,
                        data["anima"].as_str().ok_or(BAD)?,
                        kind.trim_start_matches("meeting-"),
                    )?;
                    b.action(kind, data).await
                }),
            );
        }
        router
    }
    async fn action(&self, kind: &str, data: Value) -> Api {
        if read_only() {
            return Err(StatusCode::FORBIDDEN);
        }
        let name = data["anima"].as_str().ok_or(BAD)?;
        let mut msg = json!({"type":kind.replace('-',"_"),"id":Uuid::new_v4().to_string()});
        if kind != "meeting-leave" {
            let text = data["text"].as_str().ok_or(BAD)?;
            if text.len() > 65536 {
                return Err(BAD);
            }
            msg["text"] = json!(text);
        }
        let tx = self
            .0
            .lock()
            .unwrap()
            .live
            .get(name)
            .cloned()
            .ok_or(StatusCode::CONFLICT)?;
        let (reply, rx) = oneshot::channel();
        tx.try_send(Action { msg, reply })
            .map_err(|_| StatusCode::CONFLICT)?;
        let result = tokio::time::timeout(Duration::from_secs(30), rx)
            .await
            .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
            .map_err(|_| StatusCode::CONFLICT)?;
        let key = match kind {
            "meeting-board" => "ok",
            "meeting-chat" => "posted",
            _ => "leaving",
        };
        if result[key] != true {
            return Err(StatusCode::CONFLICT);
        }
        Ok(Json(result))
    }
    pub fn login(&self, req: &Request) -> Response {
        let ticket = req
            .headers()
            .get("x-aw-meeting")
            .and_then(|s| s.to_str().ok())
            .unwrap_or_default();
        let mut l = self.0.lock().unwrap();
        let Some(mut grant) = l
            .tickets
            .remove(ticket)
            .filter(|g| g.at.elapsed().as_secs() < 60)
        else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        let id = Uuid::new_v4().simple().to_string();
        grant.at = Instant::now();
        l.sessions.retain(|_, g| g.at.elapsed().as_secs() < 3600);
        l.sessions.insert(id.clone(), grant);
        (
            [(
                header::SET_COOKIE,
                format!("aw_meeting={id}; Path=/; HttpOnly; SameSite=Strict; Max-Age=3600"),
            )],
            StatusCode::NO_CONTENT,
        )
            .into_response()
    }
    pub fn authorize(&self, req: &mut Request, id: &str) -> Result<(), StatusCode> {
        let l = self.0.lock().unwrap();
        let g = l
            .sessions
            .get(id)
            .filter(|g| g.at.elapsed().as_secs() < 3600)
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let name = &g.name;
        let path = req.uri().path();
        let voice = path == format!("/ws/voice/{name}")
            && req.headers().contains_key(header::UPGRADE)
            && req
                .uri()
                .query()
                .is_some_and(|q| q.split('&').any(|s| s == "mode=meeting"));
        let static_file = path.ends_with(".js")
            && ["/meeting/", "/shared/", "/modules/", "/pages/chat/"]
                .iter()
                .any(|p| path.starts_with(p))
            && !path.contains("..")
            && !path.contains('%')
            && !path.contains('\\');
        if req.method() != Method::GET
            || !(voice
                || static_file
                || matches!(
                    path,
                    "/meeting.html" | "/styles/voice.css" | "/meeting-board.html" | "/v2-marked.js"
                )
                || path == format!("/api/voice/meeting-profile/{name}")
                || path.starts_with(&format!("/api/animas/{name}/assets/"))
                    && !path.contains('%')
                    && !path.contains(".."))
        {
            return Err(StatusCode::FORBIDDEN);
        }
        req.extensions_mut().insert(Access {
            id: id.to_owned(),
            end: g.at + Duration::from_secs(3600),
        });
        Ok(())
    }
    pub fn join(&self, name: &str, access: &Access) -> Result<mpsc::Receiver<Action>, StatusCode> {
        let mut l = self.0.lock().unwrap();
        if access.end <= Instant::now() || l.sessions.get(&access.id).is_none_or(|g| g.name != name)
        {
            return Err(StatusCode::FORBIDDEN);
        }
        if l.live.get(name).is_some_and(|s| !s.is_closed()) {
            return Err(StatusCode::CONFLICT);
        }
        let (tx, rx) = mpsc::channel(1);
        l.live.insert(name.to_owned(), tx);
        Ok(rx)
    }
    pub fn revoke(&self, access: &Access) {
        self.0.lock().unwrap().sessions.remove(&access.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    #[test]
    fn scope_and_expiry() {
        let b = Meetings::default();
        let name = "alpha".to_string();
        let id = "fixture";
        let seed = |age| {
            b.0.lock().unwrap().sessions.insert(
                id.into(),
                Grant {
                    name: name.clone(),
                    at: Instant::now() - Duration::from_secs(age),
                },
            );
        };
        seed(0);
        let check = |path: &str, method: &str| {
            let mut r = Request::builder()
                .uri(path)
                .method(method)
                .body(Body::empty())
                .unwrap();
            b.authorize(&mut r, id)
        };
        assert!(check("/api/voice/meeting-profile/alpha", "GET").is_ok());
        for path in [
            "/api/voice/meeting-profile/beta",
            "/api/animas",
            "/api/auth/me",
            "/api/internal/voice/meeting-chat",
            "/ws/voice/alpha",
            "/meeting/../admin.js",
            "/meeting/%2e%2e/api.js",
        ] {
            assert_eq!(check(path, "GET"), Err(StatusCode::FORBIDDEN));
        }
        assert_eq!(check("/meeting.html", "POST"), Err(StatusCode::FORBIDDEN));
        let access = Access {
            id: id.into(),
            end: Instant::now() + Duration::from_secs(60),
        };
        let rx = b.join(&name, &access).unwrap();
        assert!(b.join(&name, &access).is_err());
        drop(rx);
        b.revoke(&access);
        assert!(b.join(&name, &access).is_err());
        seed(3601);
        assert_eq!(check("/meeting.html", "GET"), Err(StatusCode::UNAUTHORIZED));
    }
}
