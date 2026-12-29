//! Rust `aw` MCP server and tool handlers (v1 `core/mcp/server.py`, `core/tooling/*`).
//! Tool modules expose `pub fn tools() -> Vec<(&'static str, ctx::Handler)>`.
pub mod admin;
pub mod comms;
pub mod ctx;
pub mod goals;
pub mod memory;
pub mod registry;
pub mod server;
pub mod surface;
pub mod tasks;
pub mod tasks_host;
