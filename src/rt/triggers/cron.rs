//! Port of v1 cron prompt assembly (`core/anima/heartbeat.py:512-608`,
//! `core/skills/cron_context.py`).

use super::heartbeat::background_parts;
use super::inbox::Env;
use crate::rt::assets::prompt;
use crate::rt::prompt_inputs::config::Config;
use crate::rt::prompt_inputs::skills::build_cron_skill_context;
use anyhow::{Result, anyhow};

/// Output from a command-type cron step, optionally followed by skill refs
/// configured on the cron task (`skills:` in cron.md).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// Raw stdout of the preceding command cron step.
    pub output: String,
    /// Cron skill references to resolve and attach.
    pub skills: Vec<String>,
}

impl CommandOutput {
    /// Build from raw stdout and skill references.
    pub fn new(output: impl Into<String>, skills: Vec<String>) -> Self {
        Self {
            output: output.into(),
            skills,
        }
    }

    /// Build from raw stdout with no skill references.
    pub fn from_output(output: impl Into<String>) -> Self {
        Self::new(output, Vec::new())
    }
}

/// Build the cron user prompt, consuming recovery/background notes like v1.
pub fn cron_prompt(
    env: &Env<'_>,
    task_name: &str,
    description: &str,
    command_output: Option<&str>,
    skills: &[String],
) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(header) = prompt(
        "cron_task",
        &[("task_name", task_name), ("description", description)],
    ) && !header.is_empty()
    {
        parts.push(header);
    }
    if let Some(output) = command_output
        && !output.is_empty()
        && let Some(fragment) = prompt("fragments/command_output", &[("output", output)])
        && !fragment.is_empty()
    {
        parts.push(fragment);
    }
    let config = Config::load(env.data_dir);
    if !skills.is_empty() {
        let rendered =
            build_cron_skill_context(env.anima_dir, env.data_dir, &env.now, &config, skills);
        if !rendered.is_empty() {
            parts.push(rendered);
        }
    }
    parts.extend(background_parts(env, &config, false));
    if parts.is_empty() {
        return Err(anyhow!("cron prompt is empty"));
    }
    Ok(parts.join("\n\n"))
}
