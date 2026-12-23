//! Read-only v1 activity log reader (`core/activity/logger.py`).
//!
//! The implementation lives in `prompt_inputs::activity`; this module exposes
//! it alongside the trigger APIs.

#[allow(unused_imports)]
pub use crate::rt::prompt_inputs::activity::{
    ActivityEntry, ActivityReader, recent, resolve_type_filter,
};
