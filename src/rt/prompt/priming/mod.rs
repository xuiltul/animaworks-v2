//! Priming injection package (`core/memory/priming/*`).
pub mod channel_a;
pub mod channel_e;
pub mod constants;
pub mod engine;
pub mod format;
pub mod items;
pub mod outbound;
pub mod result;
pub mod utils;

#[cfg(test)]
mod golden_tests;

pub use format::format_priming_section;
pub use result::EventContext;

/// Collect event context for a runtime channel (handoff-compatible wrapper).
pub fn collect_event_context(
    anima_dir: &std::path::Path,
    sender_name: &str,
    channel: &str,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> anyhow::Result<EventContext> {
    engine::collect_event_context(anima_dir, sender_name, channel, now)
}

/// Collect and format priming for a runtime trigger.
///
/// Sender is `message:<name>` when present, otherwise `human`; the channel is
/// the runtime session type resolved from the trigger. Matches v1
/// `core/agent/priming.py:65-70` plus `format_priming_section`.
pub fn event_context(
    data_dir: &std::path::Path,
    anima_dir: &std::path::Path,
    trigger: &str,
    message: &str,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> anyhow::Result<String> {
    let _ = message;
    let sender = if trigger.starts_with("goal:") {
        "goal".to_string()
    } else {
        trigger
            .strip_prefix("message:")
            .unwrap_or("human")
            .to_string()
    };
    let channel = engine::resolve_runtime_session_type(trigger);
    let ctx = engine::collect_event_context_with_data_dir(
        data_dir, anima_dir, &sender, channel, None, now,
    );
    Ok(format_priming_section(&ctx, &sender))
}
