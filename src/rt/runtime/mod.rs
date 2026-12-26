//! Runtime modules for the Rust AnimaWorks cycle: model selection, fallback and rate guard
//! (v1 `core/execution/*`, `core/config/model_config.py`), prompt logs and the streaming journal.

pub mod busy_probe;
pub mod chat;
pub mod chat_media;
pub mod command_cron;
pub mod cycle;
pub mod cycle_stream;
pub mod fallback;
pub(crate) mod idle_compaction;
pub mod journal;
pub mod lanes;
pub mod prompt_log;
pub mod rate_guard;
pub mod schedule;
pub(crate) mod session_hooks;
pub mod supervisor;

#[cfg(test)]
mod golden_tests;
#[cfg(test)]
mod session_hooks_tests;
