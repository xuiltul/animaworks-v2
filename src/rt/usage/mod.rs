//! Token usage logging, aggregation, budget status, and budget notifications.
//!
//! Ports v1 `core/usage/token_usage.py`, `core/usage/token_budget.py`, and the
//! token-usage / budget-notification parts of `core/platform/state_writer.py`.

pub mod token_budget;
pub mod token_usage;
pub mod web;
