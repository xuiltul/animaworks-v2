//! M2 skill tools, curator lifecycle handlers, procedure promotion and
//! `review_initiative` (v1 `core/tooling/handler_skills.py`,
//! `core/tooling/skill_creator.py`, `core/tooling/skill_promotion_tool.py`,
//! `core/skills/curator.py`, `core/tooling/handler_heartbeat.py`).
use crate::rt::mcp::ctx::ToolCtx;
use serde_json::Value;

pub(crate) fn handle_create_skill(ctx: &mut ToolCtx, args: &Value) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::create_skill(ctx, args)
}

pub(crate) fn handle_promote_procedure_to_skill(
    ctx: &mut ToolCtx,
    args: &Value,
) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::promote_procedure_to_skill(ctx, args)
}

pub(crate) fn handle_archive_skill(ctx: &mut ToolCtx, args: &Value) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::curator_state_change(ctx, args, "archived")
}

pub(crate) fn handle_restore_skill(ctx: &mut ToolCtx, args: &Value) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::curator_state_change(ctx, args, "active")
}

pub(crate) fn handle_block_skill(ctx: &mut ToolCtx, args: &Value) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::curator_state_change(ctx, args, "blocked")
}

pub(crate) fn handle_unblock_skill(ctx: &mut ToolCtx, args: &Value) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::curator_state_change(ctx, args, "active")
}

pub(crate) fn handle_delete_skill(ctx: &mut ToolCtx, args: &Value) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::curator_state_change(ctx, args, "deleted")
}

pub(crate) fn handle_set_skill_lifecycle(
    ctx: &mut ToolCtx,
    args: &Value,
) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::set_skill_lifecycle(ctx, args)
}

pub(crate) fn handle_curate_skills(ctx: &mut ToolCtx, args: &Value) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::curate_skills(ctx, args)
}

pub(crate) fn handle_review_initiative(ctx: &mut ToolCtx, args: &Value) -> anyhow::Result<String> {
    crate::rt::mcp::memory::skills_impl::review_initiative(ctx, args)
}
