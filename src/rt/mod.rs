#![allow(dead_code)]
pub mod activity;
pub mod anima_create;
pub mod anima_delete;
pub mod anima_templates;
pub mod assets;
pub mod assets_worker;
pub mod board;
pub mod cli_env;
pub mod cli_tools;
pub mod comms;
pub mod chat_rewinds;
pub mod config;
pub mod engine;
pub mod gateways;
pub mod goals;
pub mod internal_api;
pub mod internal_auth;
pub mod llm;
pub mod locks;
pub mod mcp;
pub mod memory;
pub mod messenger;
pub mod model;
pub mod model_discovery;
pub mod org;
pub mod paths;
pub mod phone;
pub mod prompt;
pub mod prompt_inputs;
pub mod runtime;
pub mod settings_store;
pub mod skills;
pub mod slack;
pub mod state;
pub mod system;
pub mod timeline;
pub mod triggers;
pub mod usage;
pub mod vault;
pub mod vault_ops;
pub mod voice;

#[cfg(test)]
mod golden_tests;

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
