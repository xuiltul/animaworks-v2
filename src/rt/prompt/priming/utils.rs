//! Priming utilities: token-based truncation helpers.
//! Ported from v1 `core/memory/priming/utils.py`.

use crate::rt::prompt::tokens::{Keep, truncate_to_tokens};

/// Truncate text keeping the head (front), cutting from the tail.
pub fn truncate_head(text: &str, max_tokens: usize) -> String {
    truncate_to_tokens(text, max_tokens, Keep::Head)
}

/// Truncate text keeping the tail (end), cutting from the head.
pub fn truncate_tail(text: &str, max_tokens: usize) -> String {
    truncate_to_tokens(text, max_tokens, Keep::Tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_head_and_tail() {
        let text = "line1\nline2\nline3\n";
        assert_eq!(truncate_head(text, 3), "line1\n...");
        assert_eq!(truncate_tail(text, 3), "...line3\n");
    }
}
