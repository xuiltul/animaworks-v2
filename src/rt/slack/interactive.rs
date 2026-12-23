//! Slack Block Kit interactive handlers (v1 `server/gateways/slack_interactive.py`).
//!
//! Handles `block_actions` button clicks (`aw_interact_<option>`) and
//! `view_submission` comment modals (`aw_interact_comment:<callback_id>`).

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::rt::assets::t;
use crate::rt::comms::interaction_store::{InteractionRouter, ResolveArgs};

use super::client::SlackClient;
use super::inbound::SlackInboundState;

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn user_identity(body: &Value) -> (String, String) {
    let user = body.get("user").cloned().unwrap_or(Value::Null);
    let user_id = str_field(&user, "id").to_string();
    let username = str_field(&user, "username");
    let name = str_field(&user, "name");
    let user_name = if !username.is_empty() {
        username.to_string()
    } else if !name.is_empty() {
        name.to_string()
    } else {
        user_id.clone()
    };
    (user_id, user_name)
}

/// v1 `_build_comment_modal`.
pub fn build_comment_modal(callback_id: &str) -> Value {
    json!({
        "type": "modal",
        "callback_id": format!("aw_interact_comment:{callback_id}"),
        "title": {"type": "plain_text", "text": t("interactive.comment_modal_title", &[])},
        "submit": {"type": "plain_text", "text": t("interactive.comment_modal_submit", &[])},
        "blocks": [
            {
                "type": "input",
                "block_id": "comment_input",
                "element": {
                    "type": "plain_text_input",
                    "action_id": "comment_text",
                    "multiline": true
                },
                "label": {"type": "plain_text", "text": t("interactive.comment_modal_label", &[])}
            }
        ]
    })
}

async fn post_ephemeral(client: &SlackClient, channel: &str, user: &str, text: &str) {
    if !channel.is_empty() && !user.is_empty() {
        let _ = client.chat_post_ephemeral(channel, user, text).await;
    }
}

/// v1 `_handle_interactive_action` (ack is sent by the Socket Mode client).
pub async fn handle_interactive_action(
    state: &SlackInboundState,
    router: &InteractionRouter,
    token: &str,
    body: &Value,
) -> Result<()> {
    let client = SlackClient::new(state, token);
    let actions = body
        .get("actions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(action) = actions.first() else {
        return Ok(());
    };
    let callback_id = str_field(action, "value").to_string();
    let action_id = str_field(action, "action_id");
    let Some(option) = action_id.strip_prefix("aw_interact_") else {
        return Ok(());
    };
    let option = option.to_string();

    let (user_id, user_name) = user_identity(body);
    let channel_id = body
        .get("channel")
        .map(|channel| str_field(channel, "id"))
        .unwrap_or("")
        .to_string();

    let lookup = router.lookup_verbose(&callback_id);
    let (req, status) = match lookup {
        Ok(value) => value,
        Err(_) => {
            post_ephemeral(
                &client,
                &channel_id,
                &user_id,
                &t("interactive.expired", &[]),
            )
            .await;
            return Ok(());
        }
    };
    let Some(req) = req else {
        let key = match status {
            crate::rt::comms::interaction_store::LookupStatus::Resolved => {
                "interactive.already_resolved"
            }
            crate::rt::comms::interaction_store::LookupStatus::Expired => "interactive.expired",
            _ => "interactive.not_found",
        };
        post_ephemeral(&client, &channel_id, &user_id, &t(key, &[])).await;
        return Ok(());
    };

    let allowed = req.allowed_users.get("slack").cloned().unwrap_or_default();
    if !allowed.is_empty() && !allowed.iter().any(|user| user == &user_id) {
        post_ephemeral(
            &client,
            &channel_id,
            &user_id,
            &t("interactive.unauthorized", &[]),
        )
        .await;
        return Ok(());
    }

    if option == "comment" {
        let trigger_id = str_field(body, "trigger_id");
        if trigger_id.is_empty() {
            return Ok(());
        }
        let _ = client
            .views_open(trigger_id, build_comment_modal(&callback_id))
            .await;
        return Ok(());
    }

    let message_ts = body
        .get("message")
        .map(|message| str_field(message, "ts"))
        .unwrap_or("")
        .to_string();
    let resolved = router.resolve(
        state,
        ResolveArgs {
            callback_id: callback_id.clone(),
            decision: option.clone(),
            actor: user_name.clone(),
            source: "slack".to_string(),
            comment: String::new(),
        },
    );
    match resolved {
        Err(_) => {
            post_ephemeral(
                &client,
                &channel_id,
                &user_id,
                &t("interactive.already_resolved", &[]),
            )
            .await;
            return Ok(());
        }
        Ok(None) => {
            post_ephemeral(
                &client,
                &channel_id,
                &user_id,
                &t("interactive.already_resolved", &[]),
            )
            .await;
            return Ok(());
        }
        Ok(Some(_)) => {}
    }

    let resolved_text = t(
        "interactive.resolved_by",
        &[("actor", &user_name), ("decision", &option)],
    );
    if !channel_id.is_empty() && !message_ts.is_empty() {
        let mut block = Map::new();
        block.insert("type".into(), Value::String("section".into()));
        let mut text_blob = Map::new();
        text_blob.insert("type".into(), Value::String("mrkdwn".into()));
        text_blob.insert("text".into(), Value::String(resolved_text.clone()));
        block.insert("text".into(), Value::Object(text_blob));
        let _ = client
            .chat_update(
                &channel_id,
                &message_ts,
                &resolved_text,
                Value::Array(vec![Value::Object(block)]),
            )
            .await;
    }
    Ok(())
}

/// v1 `_handle_comment_submission` (ack is sent by the Socket Mode client).
pub async fn handle_comment_submission(
    state: &SlackInboundState,
    router: &InteractionRouter,
    _token: &str,
    body: &Value,
) -> Result<()> {
    let view = body.get("view").cloned().unwrap_or(Value::Null);
    let raw_cb = str_field(&view, "callback_id");
    let Some(callback_id) = raw_cb.strip_prefix("aw_interact_comment:") else {
        return Ok(());
    };
    let callback_id = callback_id.to_string();
    let (_user_id, user_name) = user_identity(body);
    let comment_text = view
        .get("state")
        .and_then(|state| state.get("values"))
        .and_then(|values| values.get("comment_input"))
        .and_then(|input| input.get("comment_text"))
        .and_then(|element| element.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let _ = router.resolve(
        state,
        ResolveArgs {
            callback_id,
            decision: "comment".to_string(),
            actor: user_name,
            source: "slack".to_string(),
            comment: comment_text,
        },
    );
    Ok(())
}

/// Dispatch a Slack interactive payload (`block_actions` / `view_submission`).
pub async fn handle_interactive_payload(
    state: &SlackInboundState,
    router: &InteractionRouter,
    token: &str,
    payload: &Value,
) -> Result<()> {
    let payload_type = str_field(payload, "type");
    match payload_type {
        "block_actions" => handle_interactive_action(state, router, token, payload).await,
        "view_submission" => handle_comment_submission(state, router, token, payload).await,
        _ => {
            if payload.get("view").is_some() {
                handle_comment_submission(state, router, token, payload).await
            } else if payload.get("actions").is_some() {
                handle_interactive_action(state, router, token, payload).await
            } else {
                Ok(())
            }
        }
    }
}
