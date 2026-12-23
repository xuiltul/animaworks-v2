//! The runtime supervisor (L5b).
//!
//! This part holds the guards that keep two schedulers off one DATA: v1's `server.pid` rule
//! ([`server_pid`]) and the per-anima runner lock ([`process_lock`]).

pub mod anima;
pub mod handle;
pub mod lane_loops;
pub mod process_lock;
pub mod scheduler_loop;
pub mod server_pid;
