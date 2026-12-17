// Fixed, read-only operator actions. Never expose an owner's CLI to agent-generated tool calls.
use crate::{Api, BAD, ERR, Shared, policy};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde_json::{Value, json};
use std::time::Duration;

const GITHUB: &str = "https://api.github.com/repos/xuiltul/animaworks/issues";
const SLACK: &str = "https://slack.com/api/conversations.list";
const CHATWORK: &str = "https://api.chatwork.com/v2/me";
const DISCORD: &str = "https://discord.com/api/v10/users/@me/guilds";
const GOOGLE_CALENDAR: &str = "https://www.googleapis.com/calendar/v3/calendars/primary/events";
const GMAIL: &str = "https://gmail.googleapis.com/gmail/v1/users/me/messages";
const GOOGLE_TASKS: &str = "https://tasks.googleapis.com/tasks/v1/users/@me/lists";

#[derive(Clone, Copy)]
enum Auth {
    Bearer,
    Chatwork,
    DiscordBot,
}

#[derive(Clone, Copy)]
struct Spec {
    action: &'static str,
    env: &'static str,
    base: &'static str,
    auth: Auth,
}

fn spec(service: &str) -> Option<Spec> {
    Some(match service {
        "github" => Spec {
            action: "issues",
            env: "AW_V2_GITHUB_TOKEN",
            base: GITHUB,
            auth: Auth::Bearer,
        },
        "slack" => Spec {
            action: "channels",
            env: "AW_V2_SLACK_TOKEN",
            base: SLACK,
            auth: Auth::Bearer,
        },
        "chatwork" => Spec {
            action: "me",
            env: "AW_V2_CHATWORK_TOKEN",
            base: CHATWORK,
            auth: Auth::Chatwork,
        },
        "discord" => Spec {
            action: "guilds",
            env: "AW_V2_DISCORD_TOKEN",
            base: DISCORD,
            auth: Auth::DiscordBot,
        },
        "google_calendar" => Spec {
            action: "list",
            env: "AW_V2_GOOGLE_CALENDAR_TOKEN",
            base: GOOGLE_CALENDAR,
            auth: Auth::Bearer,
        },
        "gmail" => Spec {
            action: "unread",
            env: "AW_V2_GMAIL_TOKEN",
            base: GMAIL,
            auth: Auth::Bearer,
        },
        "google_tasks" => Spec {
            action: "tasklists",
            env: "AW_V2_GOOGLE_TASKS_TOKEN",
            base: GOOGLE_TASKS,
            auth: Auth::Bearer,
        },
        _ => return None,
    })
}

fn target(service: &str, base: &str) -> String {
    match service {
        "github" => format!("{base}?state=open&per_page=1"),
        "slack" => format!(
            "{base}?types=public_channel%2Cprivate_channel%2Cim%2Cmpim&exclude_archived=true&limit=1"
        ),
        "discord" => format!("{base}?limit=1"),
        "google_calendar" => {
            let now = chrono::Utc::now();
            let until = now + chrono::Duration::days(1);
            let time_min = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let time_max = until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            format!(
                "{base}?timeMin={time_min}&timeMax={time_max}&maxResults=1&singleEvents=true&orderBy=startTime"
            )
        }
        "gmail" => format!("{base}?q=is%3Aunread%20in%3Ainbox%20category%3Aprimary&maxResults=1"),
        "google_tasks" => format!("{base}?maxResults=1"),
        _ => base.to_string(),
    }
}

// Only the expected shape is inspected; response bodies and credentials are never returned.
fn shape(service: &str, value: &Value) -> bool {
    match service {
        "github" | "discord" => value.is_array(),
        "slack" => {
            value.is_object()
                && value.get("ok").and_then(Value::as_bool) == Some(true)
                && value.get("channels").is_some_and(Value::is_array)
        }
        "chatwork" => {
            value.is_object()
                && value
                    .get("account_id")
                    .is_some_and(|v| v.is_number() || v.is_string())
        }
        "google_calendar" => {
            value.is_object()
                && value.get("kind").is_none_or(|v| v == "calendar#events")
                && value.get("items").is_some_and(Value::is_array)
        }
        "gmail" => {
            value.is_object()
                && value.get("messages").is_none_or(Value::is_array)
                && (value.get("messages").is_some_and(Value::is_array)
                    || value
                        .get("resultSizeEstimate")
                        .is_some_and(Value::is_number))
        }
        "google_tasks" => {
            value.is_object()
                && (value.get("kind") == Some(&json!("tasks#taskLists"))
                    || value.get("items").is_some_and(Value::is_array))
                && value.get("items").is_none_or(Value::is_array)
        }
        _ => false,
    }
}

enum Outcome {
    Done(u16),
    Failed(Option<u16>),
    Timeout,
    Unconnected,
}

async fn request(service: &str, token: &str) -> Outcome {
    let Some(s) = spec(service) else {
        return Outcome::Failed(None);
    };
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(_) => return Outcome::Failed(None),
    };
    let accept = if service == "github" {
        "application/vnd.github+json"
    } else {
        "application/json"
    };
    let mut req = client.get(target(service, s.base)).header("Accept", accept);
    req = match s.auth {
        Auth::Bearer => req.bearer_auth(token),
        Auth::Chatwork => req.header("X-ChatWorkToken", token),
        Auth::DiscordBot => req.header("Authorization", format!("Bot {token}")),
    };
    if service == "github" {
        req = req.header("User-Agent", "animaworks-v2");
    }
    let mut response = match req.send().await {
        Ok(r) => r,
        Err(e) if e.is_timeout() => return Outcome::Timeout,
        Err(_) => return Outcome::Failed(None),
    };
    let code = response.status().as_u16();
    if !response.status().is_success() {
        return Outcome::Failed(Some(code));
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(bytes)) if bytes.len() <= 2_000_000 - body.len() => {
                body.extend_from_slice(&bytes)
            }
            Ok(None) => break,
            Err(e) if e.is_timeout() => return Outcome::Timeout,
            _ => return Outcome::Failed(Some(code)),
        }
    }
    let value = match serde_json::from_slice::<Value>(&body) {
        Ok(v) => v,
        Err(_) => return Outcome::Failed(Some(code)),
    };
    if shape(service, &value) {
        Outcome::Done(code)
    } else {
        Outcome::Failed(Some(code))
    }
}

fn result(service: &str, action: &str, outcome: Outcome) -> Value {
    let (status, exit) = match outcome {
        Outcome::Done(code) => ("done", Some(code)),
        Outcome::Failed(code) => ("failed", code),
        Outcome::Timeout => ("timeout", None),
        Outcome::Unconnected => ("unconnected", None),
    };
    json!({
        "service": service,
        "action": action,
        "identity": "operator",
        "status": status,
        "exit": exit,
    })
}

pub async fn probe(State(a): State<Shared>, Path((name, service)): Path<(String, String)>) -> Api {
    let p = a.current(&name)?;
    let s = spec(&service).ok_or(BAD)?;
    let profile = p.clone();
    let svc = service.clone();
    if !p.enabled
        || tokio::task::spawn_blocking(move || policy::external(&profile, &svc, s.action, false))
            .await
            .map_err(|_| ERR)?
            .is_err()
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let Some(token) = std::env::var(s.env).ok().filter(|v| !v.trim().is_empty()) else {
        return Ok(Json(result(&service, s.action, Outcome::Unconnected)));
    };
    // Credentials are read at call time and never leave this function except in the request.
    let token = token.trim();
    let outcome = request(&service, token).await;
    Ok(Json(result(&service, s.action, outcome)))
}

// Public metadata and a deliberately anonymous GET. Never load a user identity.
pub async fn public(Path(service): Path<String>) -> Api {
    let (discovery, private, expected) = match service.as_str() {
        "discord" => (
            "https://discord.com/api/v10/gateway",
            "https://discord.com/api/v10/users/@me/guilds",
            "wss://gateway.discord.gg",
        ),
        "google_calendar" => (
            "https://www.googleapis.com/discovery/v1/apis/calendar/v3/rest",
            "https://www.googleapis.com/calendar/v3/users/me/calendarList",
            "calendar:v3",
        ),
        "google_tasks" => (
            "https://www.googleapis.com/discovery/v1/apis/tasks/v1/rest",
            "https://tasks.googleapis.com/tasks/v1/users/@me/lists",
            "tasks:v1",
        ),
        _ => return Err(BAD),
    };
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| ERR)?;
    let (meta, restricted) = tokio::join!(http.get(discovery).send(), http.get(private).send());
    let public_status = meta.as_ref().ok().map(|r| r.status().as_u16());
    let protected_status = restricted.ok().map(|r| r.status().as_u16());
    let valid = match meta {
        Ok(r) if r.status().is_success() => r
            .json::<serde_json::Value>()
            .await
            .is_ok_and(|v| v[if service == "discord" { "url" } else { "id" }] == expected),
        _ => false,
    };
    Ok(Json(
        json!({"service":service,"identity":"anonymous","public":public_status,"metadata_valid":valid,
        "protected":protected_status,"status":if valid&&protected_status==Some(401){"done"}else{"failed"}}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seven_services_have_distinct_fixed_specs() {
        let expected = [
            ("github", "issues", "AW_V2_GITHUB_TOKEN"),
            ("slack", "channels", "AW_V2_SLACK_TOKEN"),
            ("chatwork", "me", "AW_V2_CHATWORK_TOKEN"),
            ("discord", "guilds", "AW_V2_DISCORD_TOKEN"),
            ("google_calendar", "list", "AW_V2_GOOGLE_CALENDAR_TOKEN"),
            ("gmail", "unread", "AW_V2_GMAIL_TOKEN"),
            ("google_tasks", "tasklists", "AW_V2_GOOGLE_TASKS_TOKEN"),
        ];
        let mut envs = std::collections::HashSet::new();
        let mut bases = std::collections::HashSet::new();
        for (service, action, env) in expected {
            let s = spec(service).expect("known service");
            assert_eq!(
                (s.action, s.env, s.base.starts_with("https://")),
                (action, env, true)
            );
            assert!(envs.insert(s.env));
            assert!(bases.insert(s.base));
            let url = target(service, s.base);
            assert!(url.starts_with(s.base));
        }
        assert!(spec("other").is_none());
    }

    #[test]
    fn response_shapes_are_checked() {
        assert!(shape("github", &json!([])));
        assert!(!shape("github", &json!({})));
        assert!(shape("slack", &json!({"ok": true, "channels": []})));
        assert!(!shape("slack", &json!({"ok": false, "channels": []})));
        assert!(!shape("slack", &json!({"ok": true})));
        assert!(shape("chatwork", &json!({"account_id": 1})));
        assert!(!shape("chatwork", &json!({})));
        assert!(shape("discord", &json!([])));
        assert!(!shape("discord", &json!({"guilds": []})));
        assert!(shape(
            "google_calendar",
            &json!({"kind": "calendar#events", "items": []})
        ));
        assert!(!shape(
            "google_calendar",
            &json!({"kind": "calendar#events"})
        ));
        assert!(shape("gmail", &json!({"resultSizeEstimate": 0})));
        assert!(shape("gmail", &json!({"messages": []})));
        assert!(!shape("gmail", &json!({})));
        assert!(!shape("gmail", &json!({"messages": {}})));
        assert!(shape(
            "google_tasks",
            &json!({"kind": "tasks#taskLists", "items": []})
        ));
        assert!(shape("google_tasks", &json!({"items": []})));
        assert!(!shape("google_tasks", &json!({})));
        assert!(!shape("google_tasks", &json!({"items": {}})));
    }

    #[test]
    fn result_has_no_body_or_secret() {
        let v = result("github", "issues", Outcome::Done(200));
        assert_eq!(v["service"], "github");
        assert_eq!(v["action"], "issues");
        assert_eq!(v["identity"], "operator");
        assert_eq!(v["status"], "done");
        assert_eq!(v["exit"], 200);
        assert!(v.get("body").is_none());
        assert!(v.get("token").is_none());
        assert_eq!(
            result("slack", "channels", Outcome::Unconnected)["status"],
            "unconnected"
        );
        assert_eq!(
            result("slack", "channels", Outcome::Timeout)["status"],
            "timeout"
        );
    }
}
