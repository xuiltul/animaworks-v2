//! Shared priming result container.
//! Ported from v1 `core/memory/priming/result.py`.

use crate::rt::prompt::tokens::estimate_tokens;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventContext {
    pub sender_profile: String,
    pub pending_tasks: String,
    pub recent_outbound: String,
    pub pending_human_notifications: String,
}

impl EventContext {
    /// Return true if no memories were primed.
    pub fn is_empty(&self) -> bool {
        self.sender_profile.is_empty()
            && self.pending_tasks.is_empty()
            && self.recent_outbound.is_empty()
            && self.pending_human_notifications.is_empty()
    }

    /// Estimate total character count.
    pub fn total_chars(&self) -> usize {
        self.sender_profile.chars().count()
            + self.pending_tasks.chars().count()
            + self.recent_outbound.chars().count()
            + self.pending_human_notifications.chars().count()
    }

    /// Estimate token count.
    pub fn estimated_tokens(&self) -> usize {
        let joined = format!(
            "{}{}{}{}",
            self.sender_profile,
            self.pending_tasks,
            self.recent_outbound,
            self.pending_human_notifications
        );
        estimate_tokens(&joined)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_counts() {
        let mut ctx = EventContext::default();
        assert!(ctx.is_empty());
        ctx.pending_tasks = "abcd".to_string();
        assert!(!ctx.is_empty());
        assert_eq!(ctx.total_chars(), 4);
        assert_eq!(ctx.estimated_tokens(), 1);
    }
}
