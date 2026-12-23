//! v1 system prompt builder port (`core/prompt/*`, `core/memory/priming/*`).
pub mod assembler;
pub mod build;
pub mod config;
pub mod context;
pub mod entry;
#[cfg(test)]
mod golden_c_tests;
#[cfg(test)]
mod golden_tests;
pub mod groups123;
pub mod groups456;
pub mod org;
pub mod priming;
pub mod readers;
pub mod session;
pub mod skills;
#[cfg(test)]
mod system_prompt_golden_tests;
pub mod tokens;
