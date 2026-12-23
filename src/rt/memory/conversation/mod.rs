//! Conversation memory port of v1 `core/memory/conversation/`.

pub mod compression;
pub mod finalize;
pub mod memory;
pub mod models;
pub mod prompt;
pub mod state_update;

#[cfg(test)]
mod golden_tests;

use anyhow::Result;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperCall {
    pub role: String,
    pub anima_dir: PathBuf,
    pub system: String,
    pub user: String,
    pub max_tokens: usize,
}

/// Injectable helper-model call used by compression and session summary.
pub type HelperLlm = Arc<dyn Fn(HelperCall) -> BoxFuture<'static, Result<String>> + Send + Sync>;
