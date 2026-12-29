//! Continuous mode goals: on-disk model, store and server API support.
pub mod model;
pub mod prompt;
pub mod runner;
pub mod store;

#[allow(unused_imports)]
pub use model::{
    Goal, GoalEdit, GoalError, GoalMessage, GoalReport, GoalStatus, Turn, TurnUsage, UsageDay,
    Wait, Wake,
};
#[allow(unused_imports)]
pub use store::{
    GoalStore, continuous_mode_config, file_fingerprint, is_top_level, is_valid_goal_id,
    is_valid_message_id, resolve_wake_path, top_level_owners, usage_today, wake_file_changed,
};

#[cfg(test)]
mod runner_tests;
#[cfg(test)]
mod tests;


/// Goal chat thread id for a goal.
pub fn goal_thread_id(goal_id: &str) -> String {
    format!("goal-{goal_id}")
}

/// Extract the goal id from a goal chat thread id (`goal-<id>`), if valid.
pub fn goal_id_from_thread(thread_id: &str) -> Option<&str> {
    let id = thread_id.strip_prefix("goal-")?;
    is_valid_goal_id(id).then_some(id)
}

/// Extract the goal id from a goal runtime trigger (`goal:<id>`).
pub fn goal_id_from_trigger(trigger: &str) -> Option<&str> {
    let id = trigger.strip_prefix("goal:")?;
    is_valid_goal_id(id).then_some(id)
}

/// One short reminder line per non-closed goal for inbox/heartbeat prompts. Empty when the
/// anima has no non-closed goals.
pub fn goal_reminder_lines(
    data_dir: &std::path::Path,
    anima: &str,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Vec<String> {
    if anima.trim().is_empty() {
        return Vec::new();
    }
    let store = GoalStore::new(data_dir, std::sync::Arc::new(move || now));
    let goals = match store.list(anima) {
        Ok(goals) => goals,
        Err(_) => return Vec::new(),
    };
    goals
        .into_iter()
        .filter(|goal| goal.status != GoalStatus::Closed)
        .map(|goal| {
            crate::rt::assets::t(
                "goal.reminder",
                &[
                    ("title", goal.title.as_str()),
                    ("status", goal.status.as_str()),
                ],
            )
        })
        .collect()
}
