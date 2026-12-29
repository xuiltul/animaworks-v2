//! Session type helpers (v1 `core/execution/session/session_types.py:5-73`).

pub const SESSION_TYPE_CHAT: &str = "chat";
pub const SESSION_TYPE_HEARTBEAT: &str = "heartbeat";
pub const SESSION_TYPE_CRON: &str = "cron";
pub const SESSION_TYPE_TASK: &str = "task";
pub const SESSION_TYPE_INBOX: &str = "inbox";

const CHAT_TRIGGERS: &[&str] = &["", "manual", "chat", "bootstrap", "greet:user"];

/// Resolve the persistent state namespace for a runtime trigger.
pub fn resolve_runtime_session_type(trigger: &str) -> &'static str {
    if trigger.is_empty()
        || trigger.starts_with("chat")
        || trigger.starts_with("message")
        || trigger.starts_with("goal:") {
        return SESSION_TYPE_CHAT;
    }
    if trigger == "inbox" || trigger.starts_with("inbox:") {
        return SESSION_TYPE_INBOX;
    }
    if trigger == "heartbeat" || trigger.starts_with("heartbeat:") {
        return SESSION_TYPE_HEARTBEAT;
    }
    if trigger.starts_with("cron:") {
        return SESSION_TYPE_CRON;
    }
    if trigger.starts_with("task:") {
        return SESSION_TYPE_TASK;
    }
    if CHAT_TRIGGERS.contains(&trigger) {
        return SESSION_TYPE_CHAT;
    }
    SESSION_TYPE_TASK
}

/// Return true when a session type is the persistent human-chat namespace.
pub fn is_chat_session_type(session_type: &str) -> bool {
    session_type == SESSION_TYPE_CHAT
}

/// Return whether a resolved session namespace supports resume.
pub fn is_resumable_session_type(session_type: &str) -> bool {
    is_chat_session_type(session_type)
}

/// Return whether a runtime trigger resolves to a resumable namespace.
pub fn is_resumable_trigger(trigger: &str) -> bool {
    is_resumable_session_type(resolve_runtime_session_type(trigger))
}

/// Backward-compatible alias for [`is_resumable_trigger`].
pub fn trigger_uses_chat_session(trigger: &str) -> bool {
    is_resumable_trigger(trigger)
}

/// Return true when a trigger must start from a clean non-chat session.
pub fn is_clean_start_session(trigger: &str) -> bool {
    matches!(
        resolve_runtime_session_type(trigger),
        SESSION_TYPE_HEARTBEAT | SESSION_TYPE_CRON | SESSION_TYPE_TASK | SESSION_TYPE_INBOX
    )
}

/// Backward-compatible alias for [`is_resumable_trigger`].
pub fn is_persistent_codex_session(trigger: &str) -> bool {
    is_resumable_trigger(trigger)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_session_types() {
        for trigger in [
            "",
            "manual",
            "chat",
            "chat:thread",
            "message:x",
            "bootstrap",
            "greet:user",
        ] {
            assert_eq!(
                resolve_runtime_session_type(trigger),
                SESSION_TYPE_CHAT,
                "{trigger}"
            );
        }
        for trigger in ["inbox", "inbox:boss"] {
            assert_eq!(
                resolve_runtime_session_type(trigger),
                SESSION_TYPE_INBOX,
                "{trigger}"
            );
        }
        for trigger in ["heartbeat", "heartbeat:1"] {
            assert_eq!(
                resolve_runtime_session_type(trigger),
                SESSION_TYPE_HEARTBEAT,
                "{trigger}"
            );
        }
        assert_eq!(
            resolve_runtime_session_type("cron:daily"),
            SESSION_TYPE_CRON
        );
        assert_eq!(resolve_runtime_session_type("task:t1"), SESSION_TYPE_TASK);
        assert_eq!(resolve_runtime_session_type("unknown"), SESSION_TYPE_TASK);
    }

    #[test]
    fn flags() {
        assert!(is_chat_session_type("chat"));
        assert!(!is_chat_session_type("task"));
        assert!(is_resumable_session_type("chat"));
        assert!(!is_resumable_session_type("heartbeat"));
        assert!(is_resumable_trigger("chat"));
        assert!(!is_resumable_trigger("inbox:boss"));
        assert!(trigger_uses_chat_session("manual"));
        assert!(is_persistent_codex_session("greet:user"));
        assert!(is_clean_start_session("heartbeat"));
        assert!(is_clean_start_session("cron:x"));
        assert!(!is_clean_start_session("chat"));
    }
}
