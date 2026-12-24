//! Codex engine entry point. Runs `codex exec --json -` (and
//! `codex exec resume <thread_id> ...` for resumable chat sessions), writes the
//! per-anima `CODEX_HOME` setup, streams events, and classifies failures.
//! v1 reference: `core/execution/engines/codex/{setup.py,events.py,executor.py}`.
use super::codex_config::{self, Setup};
use super::codex_env;
use super::codex_events::EventParser;
use super::process;
use super::{Event, EventSink, RunOutcome, RunRequest};
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

const FIRST_EVENT_TIMEOUT: Duration = Duration::from_secs(15);
const RESUME_PROMPT_BYTES_LIMIT: usize = 50_000;

pub async fn run(req: &RunRequest, sink: &mut dyn EventSink) -> Result<RunOutcome> {
    let _ = req.mode;
    let settings = codex_config::resolve_model_settings(req)?;
    let executable = codex_env::find_codex_executable(req)
        .context("Codex CLI executable not available for exec fallback")?;
    let persist_thread = codex_env::is_persistent_codex_session(&req.trigger);

    let mut stored_thread = if persist_thread {
        if req.resume {
            codex_env::read_stored_thread(req)
        } else {
            None
        }
    } else {
        codex_env::clear_stored_thread(req)?;
        None
    };
    if stored_thread.is_some() && req.system_prompt.len() > RESUME_PROMPT_BYTES_LIMIT {
        stored_thread = None;
    }

    let home = codex_env::effective_home(req);
    let setup = codex_config::write_setup(req, &settings, Some(&executable), &home)?;
    let env = codex_env::build_env(req, Some(&executable))?;

    if let Some(thread_id) = stored_thread {
        let args = build_args(req, &setup, Some(&thread_id));
        let cwd = setup
            .task_cwd
            .clone()
            .unwrap_or_else(|| req.anima_dir.clone());
        let attempt = run_attempt(req, &executable, &args, &cwd, &env, Some(sink), true).await?;
        let Attempt {
            mut outcome,
            events,
            meaningful,
            emitted_count,
            ..
        } = attempt;
        let interrupted = outcome.stop_kind.as_deref() == Some("interrupted");
        if meaningful || interrupted {
            if outcome.session_id.is_none() {
                outcome.session_id = Some(thread_id.clone());
            }
            if emitted_count < events.len() {
                emit_all(sink, &events[emitted_count..]);
            }
            if outcome.failure.is_none()
                && persist_thread
                && let Some(tid) = outcome.session_id.as_deref()
                && !tid.is_empty()
            {
                codex_env::write_stored_thread(req, tid)?;
            }
            return Ok(outcome);
        }
        // Resume produced no text or tool activity (timeout, empty stream, or
        // failure): clear the stale thread and start fresh.
        codex_env::clear_stored_thread(req)?;
    }

    let args = build_args(req, &setup, None);
    let cwd = setup
        .task_cwd
        .clone()
        .unwrap_or_else(|| req.anima_dir.clone());
    let attempt = run_attempt(
        req,
        &executable,
        &args,
        &cwd,
        &env,
        Some(sink),
        false,
    )
    .await?;
    let outcome = attempt.outcome;
    if outcome.failure.is_none()
        && persist_thread
        && let Some(tid) = outcome.session_id.as_deref()
        && !tid.is_empty()
    {
        codex_env::write_stored_thread(req, tid)?;
    }
    Ok(outcome)
}

fn build_args(req: &RunRequest, setup: &Setup, resume_thread: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec!["exec".to_string()];
    if let Some(thread_id) = resume_thread {
        args.push("resume".to_string());
        args.push(thread_id.to_string());
    }
    let cwd = setup
        .task_cwd
        .clone()
        .unwrap_or_else(|| req.anima_dir.clone());
    args.push("-C".to_string());
    args.push(cwd.to_string_lossy().into_owned());
    if setup.task_cwd.is_none() {
        args.push("-c".to_string());
        args.push("project_doc_max_bytes=0".to_string());
    }
    args.push("--skip-git-repo-check".to_string());
    args.push("--dangerously-bypass-hook-trust".to_string());
    args.push("--json".to_string());
    args.push("-".to_string());
    args
}

struct Attempt {
    outcome: RunOutcome,
    events: Vec<Event>,
    meaningful: bool,
    stream_started: bool,
    emitted_count: usize,
}

fn is_meaningful_event(event: &Event) -> bool {
    matches!(
        event,
        Event::Text(_)
            | Event::ToolUse { .. }
            | Event::ToolResult { .. }
            | Event::ToolDetail { .. }
    )
}

async fn run_attempt(
    req: &RunRequest,
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    mut sink: Option<&mut dyn EventSink>,
    buffer_until_meaningful: bool,
) -> Result<Attempt> {
    let mut spawned = process::spawn(
        program,
        args,
        cwd,
        env,
        Some(&req.user_prompt),
        req.idle_timeout,
    )
    .await?;
    let first_timeout = req.idle_timeout.min(FIRST_EVENT_TIMEOUT);
    let mut parser = EventParser::for_run(req);
    let mut events: Vec<Event> = Vec::new();
    let mut meaningful = false;
    let mut stream_started = false;
    let mut emitted_count = 0usize;
    let mut first_line = true;
    let pump = |events: &[Event],
                 emitted_count: &mut usize,
                 stream_started: &mut bool,
                 sink: &mut Option<&mut dyn EventSink>| {
        if *emitted_count >= events.len() {
            return;
        }
        if buffer_until_meaningful && !*stream_started {
            if !events[*emitted_count..].iter().any(is_meaningful_event) {
                return;
            }
            *stream_started = true;
        } else {
            *stream_started = true;
        }
        if let Some(s) = sink.as_deref_mut() {
            for event in &events[*emitted_count..] {
                s.event(event.clone());
            }
        }
        *emitted_count = events.len();
    };
    loop {
        let timeout = if first_line {
            first_timeout
        } else {
            req.idle_timeout
        };
        match spawned
            .next_line_wait(timeout, req.interrupt.as_deref())
            .await
        {
            process::LineWait::Line(line) => {
                first_line = false;
                if let Ok(payload) = serde_json::from_str::<Value>(&line) {
                    let mut fresh = Vec::new();
                    parser.feed(&payload, &mut fresh);
                    if !fresh.is_empty() {
                        for event in &fresh {
                            if is_meaningful_event(event) {
                                meaningful = true;
                            }
                        }
                        events.extend(fresh);
                        pump(
                            &events,
                            &mut emitted_count,
                            &mut stream_started,
                            &mut sink,
                        );
                    }
                }
            }
            process::LineWait::Eof => {
                let (code, stderr) = spawned.finish().await?;
                let outcome = parser.finish(code, &stderr, false);
                return Ok(Attempt {
                    outcome,
                    events,
                    meaningful,
                    stream_started,
                    emitted_count,
                });
            }
            process::LineWait::Timeout => {
                spawned.kill();
                let (code, stderr) = spawned.finish().await?;
                let outcome = parser.finish(code, &stderr, true);
                return Ok(Attempt {
                    outcome,
                    events,
                    meaningful,
                    stream_started,
                    emitted_count,
                });
            }
            process::LineWait::Interrupted => {
                spawned.interrupt();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                loop {
                    let remaining =
                        deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        spawned.kill();
                        break;
                    }
                    match spawned.next_line_wait(remaining, None).await {
                        process::LineWait::Line(line) => {
                            if let Ok(payload) = serde_json::from_str::<Value>(&line) {
                                let mut fresh = Vec::new();
                                parser.feed(&payload, &mut fresh);
                                if !fresh.is_empty() {
                                    for event in &fresh {
                                        if is_meaningful_event(event) {
                                            meaningful = true;
                                        }
                                    }
                                    events.extend(fresh);
                                    pump(
                                        &events,
                                        &mut emitted_count,
                                        &mut stream_started,
                                        &mut sink,
                                    );
                                }
                            }
                        }
                        process::LineWait::Eof => break,
                        process::LineWait::Timeout => {
                            spawned.kill();
                            break;
                        }
                        process::LineWait::Error(_) => {
                            spawned.kill();
                            break;
                        }
                        process::LineWait::Interrupted => {}
                    }
                }
                let _ = spawned.finish().await;
                let outcome = parser.finish_interrupted();
                return Ok(Attempt {
                    outcome,
                    events,
                    meaningful,
                    stream_started,
                    emitted_count,
                });
            }
            process::LineWait::Error(err) => {
                spawned.kill();
                let _ = spawned.finish().await;
                return Err(err.into());
            }
        }
    }
}

fn emit_all(sink: &mut dyn EventSink, events: &[Event]) {
    for event in events {
        sink.event(event.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::{Failure, McpLaunch, Mode};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn fake_codex(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-codex");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn fixture(dir: &Path, executable: &Path) -> RunRequest {
        let data = dir.join("data");
        let anima_dir = data.join("animas").join("sora");
        let home = dir.join("home");
        fs::create_dir_all(&anima_dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(
            data.join("config.json"),
            r#"{"credentials":{"key":{"type":"api_key","api_key":"sk-test","base_url":"https://api.openai.com/v1"}}}"#,
        )
        .unwrap();
        fs::write(
            anima_dir.join("status.json"),
            r#"{"model":"codex/gpt-5","credential":"key","thinking_effort":"medium"}"#,
        )
        .unwrap();
        let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        RunRequest {
            effort_override: false,
            anima: "sora".into(),
            anima_dir,
            data_dir: data,
            mode: Mode::C,
            model: "codex/gpt-5".into(),
            credential: Some("key".into()),
            thinking_effort: Some("medium".into()),
            system_prompt: "system prompt".into(),
            user_prompt: "user prompt".into(),
            cwd: anima_dir_arg(dir, executable),
            trigger: "chat".into(),
            session_type: "chat".into(),
            thread_id: "default".into(),
            resume: false,
            streaming: false,
            worker_slot: None,
            // Give the fake CLI room to start on a loaded machine; timeout tests override this.
            idle_timeout: Duration::from_secs(30),
            prior_messages: Vec::new(),
            images: Vec::new(),
            deadline: None,
            interrupt: None,
            mcp: McpLaunch {
                command: PathBuf::from("/bin/mcp"),
                args: vec!["-m".into(), "server".into()],
                env: vec![
                    ("PATH".into(), path.clone()),
                    ("ANIMAWORKS_ANIMA_DIR".into(), "mcp-dir".into()),
                ],
            },
            env: vec![
                ("HOME".into(), home.to_string_lossy().into_owned()),
                ("PATH".into(), path),
                (
                    "ANIMAWORKS_CODEX_PATH".into(),
                    executable.to_string_lossy().into_owned(),
                ),
            ],
        }
    }

    fn anima_dir_arg(dir: &Path, _exe: &Path) -> PathBuf {
        dir.join("data").join("animas").join("sora")
    }

    #[tokio::test]
    async fn fake_cli_streams_events_and_writes_setup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("log.txt");
        let body = format!(
            r#"printf '%s\n' "$@" > {log}.args
cat > {log}.stdin
printf 'thread.started\n' > {log}.env
printf '%s\n' '{{"type":"thread.started","thread_id":"tid-xyz"}}'
printf '%s\n' '{{"type":"turn.started"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"c1","type":"command_execution","command":"echo hi","aggregated_output":"hi\n","exit_code":0}}}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"a1","type":"agent_message","text":"done"}}}}'
printf '%s\n' '{{"type":"turn.completed","usage":{{"input_tokens":5,"output_tokens":2}}}}'"#,
            log = log.to_string_lossy()
        );
        let exe = fake_codex(dir.path(), &body);
        let req = fixture(dir.path(), &exe);
        let mut events = Vec::new();
        let outcome = run(&req, &mut events).await?;
        assert_eq!(outcome.text, "done");
        assert_eq!(outcome.tool_calls, 1);
        assert_eq!(outcome.session_id.as_deref(), Some("tid-xyz"));
        assert_eq!((outcome.input_tokens, outcome.output_tokens), (5, 2));
        assert!(outcome.failure.is_none());
        assert_eq!(events[0], Event::Session("tid-xyz".into()));
        assert!(matches!(&events[1], Event::ToolUse { name, .. } if name == "echo hi"));
        assert!(
            matches!(&events[2], Event::ToolResult { output, is_error: false, .. } if output == "hi\n")
        );
        assert_eq!(events[3], Event::Text("done".into()));
        assert_eq!(
            events[4],
            Event::Usage {
                input_tokens: 5,
                output_tokens: 2,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }
        );
        assert_eq!(
            events[5],
            Event::UsageChunk {
                input_tokens: 5,
                output_tokens: 2,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }
        );
        assert_eq!(
            events
                .iter()
                .filter_map(crate::rt::runtime::cycle_stream::event_chunk)
                .find(|chunk| chunk["type"] == "usage")
                .unwrap()
                .to_string(),
            r#"{"type":"usage","usage":{"input_tokens":5,"output_tokens":2,"cache_read_tokens":0,"cache_write_tokens":0}}"#
        );
        assert_eq!(
            fs::read_to_string(format!("{}.stdin", log.to_string_lossy()))?,
            "user prompt"
        );
        let args = fs::read_to_string(format!("{}.args", log.to_string_lossy()))?;
        assert!(args.contains("exec\n-C\n"));
        assert!(args.contains("project_doc_max_bytes=0"));
        assert!(args.contains("--json\n-"));
        let codex_home = req.anima_dir.join(".codex_home");
        let config = fs::read_to_string(codex_home.join("config.toml"))?;
        assert!(config.contains("model = \"gpt-5\""));
        assert!(config.contains("model_reasoning_effort = \"medium\""));
        assert!(config.contains("model_instruction"));
        assert!(config.contains("sandbox_mode = \"danger-full-access\""));
        assert_eq!(
            fs::read_to_string(codex_home.join("instructions.md"))?,
            "system prompt"
        );
        assert!(codex_home.join("hooks.json").is_file());
        let stored = req.anima_dir.join("shortterm/chat/codex_thread_id.txt");
        assert_eq!(fs::read_to_string(stored)?, "tid-xyz");
        Ok(())
    }

    #[tokio::test]
    async fn resume_falls_back_to_fresh_and_classifies_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("calls.txt");
        let body = format!(
            r#"cat > /dev/null
printf '%s\n' "$*" >> {marker}
for a in "$@"; do
  if [ "$a" = "resume" ]; then
    printf '%s\n' '{{"type":"thread.started","thread_id":"old-tid"}}'
    printf '%s\n' '{{"type":"turn.failed","error":{{"message":"rate limit exceeded"}}}}'
    exit 1
  fi
done
printf '%s\n' '{{"type":"thread.started","thread_id":"new-tid"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"a1","type":"agent_message","text":"fresh"}}}}'"#,
            marker = marker.to_string_lossy()
        );
        let exe = fake_codex(dir.path(), &body);
        let mut req = fixture(dir.path(), &exe);
        let store = req.anima_dir.join("shortterm/chat/codex_thread_id.txt");
        fs::create_dir_all(store.parent().unwrap())?;
        fs::write(&store, "old-tid")?;
        req.resume = true;
        let mut events = Vec::new();
        let outcome = run(&req, &mut events).await?;
        assert_eq!(outcome.text, "fresh");
        assert_eq!(outcome.session_id.as_deref(), Some("new-tid"));
        assert_eq!(
            events,
            vec![
                Event::Session("new-tid".into()),
                Event::Text("fresh".into())
            ]
        );
        assert_eq!(fs::read_to_string(&store)?, "new-tid");
        let calls = fs::read_to_string(&marker)?;
        assert!(calls.lines().any(|l| l.contains("exec resume old-tid")));
        assert!(calls.lines().any(|l| l.starts_with("exec -C")));

        fs::write(marker, "")?;
        req.resume = false;
        fs::write(store, "unused")?;
        let body_fail = r#"cat > /dev/null
printf '%s\n' '{"type":"thread.started","thread_id":"t2"}'
printf '%s\n' '{"type":"turn.failed","error":{"message":"service is overloaded"}}'
exit 1"#;
        let exe2 = fake_codex(dir.path(), body_fail);
        // Use exec path in a separate temp dir for the failing fresh run.
        let dir2 = tempfile::tempdir()?;
        let req2 = fixture(dir2.path(), &exe2);
        let mut events2 = Vec::new();
        let outcome2 = run(&req2, &mut events2).await?;
        assert!(matches!(outcome2.failure, Some(Failure::Busy)));
        assert_eq!(outcome2.session_id.as_deref(), Some("t2"));
        Ok(())
    }

    #[tokio::test]
    async fn resume_timeout_clears_and_falls_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let body = r#"for a in "$@"; do
  if [ "$a" = "resume" ]; then
    exec sleep 60
  fi
done
cat > /dev/null
printf '%s\n' '{"type":"thread.started","thread_id":"new-tid"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"a","type":"agent_message","text":"ok"}}'"#;
        let exe = fake_codex(dir.path(), body);
        let mut req = fixture(dir.path(), &exe);
        // Both attempts share this timeout; 10 s lets the fresh attempt answer under load,
        // while the resumed attempt would stay alive for 60 s.
        req.idle_timeout = Duration::from_secs(10);
        req.resume = true;
        let store = req.anima_dir.join("shortterm/chat/codex_thread_id.txt");
        fs::create_dir_all(store.parent().unwrap())?;
        fs::write(&store, "stale")?;
        let mut events = Vec::new();
        let outcome = run(&req, &mut events).await?;
        assert_eq!(outcome.text, "ok");
        assert_eq!(outcome.session_id.as_deref(), Some("new-tid"));
        assert_eq!(events[0], Event::Session("new-tid".into()));
        Ok(())
    }

    #[tokio::test]
    async fn timeout_and_non_resumable_clear() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = fake_codex(dir.path(), "exec sleep 5");
        let mut req = fixture(dir.path(), &exe);
        req.idle_timeout = Duration::from_millis(200);
        req.trigger = "heartbeat".into();
        req.session_type = "heartbeat".into();
        let stale = req
            .anima_dir
            .join("shortterm/heartbeat/codex_thread_id.txt");
        fs::create_dir_all(stale.parent().unwrap())?;
        fs::write(&stale, "old")?;
        let mut events = Vec::new();
        let outcome = run(&req, &mut events).await?;
        assert!(matches!(outcome.failure, Some(Failure::Timeout)));
        assert!(!stale.exists());
        Ok(())
    }

    #[tokio::test]
    async fn successful_resume_buffers_events_and_preserves_thread() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("log.args");
        let body = format!(
            r#"printf '%s\n' "$*" >> {log}
printf '%s\n' '{{"type":"thread.started","thread_id":"resumed-tid"}}'
printf '%s\n' '{{"type":"turn.started"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"a","type":"agent_message","text":"resumed answer"}}}}'
printf '%s\n' '{{"type":"turn.completed","usage":{{"input_tokens":3,"output_tokens":4}}}}'"#,
            log = log.to_string_lossy()
        );
        let exe = fake_codex(dir.path(), &body);
        let mut req = fixture(dir.path(), &exe);
        req.resume = true;
        let stored = req.anima_dir.join("shortterm/chat/codex_thread_id.txt");
        fs::create_dir_all(stored.parent().unwrap())?;
        fs::write(&stored, "old-tid")?;
        let mut events = Vec::new();
        let outcome = run(&req, &mut events).await?;
        assert_eq!(outcome.text, "resumed answer");
        assert_eq!(outcome.session_id.as_deref(), Some("resumed-tid"));
        assert!(outcome.failure.is_none());
        assert_eq!(events[0], Event::Session("resumed-tid".into()));
        assert_eq!(events[1], Event::Text("resumed answer".into()));
        assert_eq!(
            events[2],
            Event::Usage {
                input_tokens: 3,
                output_tokens: 4,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }
        );
        assert_eq!(
            events[3],
            Event::UsageChunk {
                input_tokens: 3,
                output_tokens: 4,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }
        );
        assert_eq!(fs::read_to_string(&stored)?, "resumed-tid");
        let args = fs::read_to_string(&log)?;
        assert_eq!(args.lines().count(), 1);
        assert!(args.contains("resume"));
        assert!(args.contains("old-tid"));
        Ok(())
    }

    #[tokio::test]
    async fn resume_without_meaningful_events_falls_back_cleanly() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("log.args");
        let body = format!(
            r#"printf '%s\n' "$*" >> {log}
case " $* " in
  *" resume "*)
    printf '%s\n' '{{"type":"thread.started","thread_id":"old-tid"}}'
    printf '%s\n' '{{"type":"turn.started"}}'
    printf '%s\n' '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}'
    ;;
  *)
    printf '%s\n' '{{"type":"thread.started","thread_id":"new-tid"}}'
    printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"fresh answer"}}}}'
    ;;
esac"#,
            log = log.to_string_lossy()
        );
        let exe = fake_codex(dir.path(), &body);
        let mut req = fixture(dir.path(), &exe);
        req.resume = true;
        let stored = req.anima_dir.join("shortterm/chat/codex_thread_id.txt");
        fs::create_dir_all(stored.parent().unwrap())?;
        fs::write(&stored, "old-tid")?;
        let mut events = Vec::new();
        let outcome = run(&req, &mut events).await?;
        assert_eq!(outcome.text, "fresh answer");
        assert_eq!(outcome.session_id.as_deref(), Some("new-tid"));
        assert_eq!(events[0], Event::Session("new-tid".into()));
        assert_eq!(events[1], Event::Text("fresh answer".into()));
        assert_eq!(fs::read_to_string(&stored)?, "new-tid");
        let args = fs::read_to_string(&log)?;
        assert_eq!(args.lines().count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn resume_meaningful_failure_does_not_fall_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("log.args");
        let body = format!(
            r#"printf '%s\n' "$*" >> {log}
printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"partial"}}}}'
exit 1"#,
            log = log.to_string_lossy()
        );
        let exe = fake_codex(dir.path(), &body);
        let mut req = fixture(dir.path(), &exe);
        req.resume = true;
        let stored = req.anima_dir.join("shortterm/chat/codex_thread_id.txt");
        fs::create_dir_all(stored.parent().unwrap())?;
        fs::write(&stored, "old-tid")?;
        let mut events = Vec::new();
        let outcome = run(&req, &mut events).await?;
        assert_eq!(outcome.text, "partial");
        assert!(outcome.failure.is_some());
        assert_eq!(outcome.session_id.as_deref(), Some("old-tid"));
        assert_eq!(events, vec![Event::Text("partial".into())]);
        assert_eq!(fs::read_to_string(&log)?.lines().count(), 1);
        assert_eq!(fs::read_to_string(&stored)?, "old-tid");
        Ok(())
    }

    #[tokio::test]
    async fn oversized_prompt_skips_resume_and_overwrites_thread() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("log.args");
        let body = format!(
            r#"printf '%s\n' "$*" >> {log}
printf '%s\n' '{{"type":"thread.started","thread_id":"new-tid"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"fresh"}}}}'"#,
            log = log.to_string_lossy()
        );
        let exe = fake_codex(dir.path(), &body);
        let mut req = fixture(dir.path(), &exe);
        req.resume = true;
        req.system_prompt = "x".repeat(50_001);
        let stored = req.anima_dir.join("shortterm/chat/codex_thread_id.txt");
        fs::create_dir_all(stored.parent().unwrap())?;
        fs::write(&stored, "old-tid")?;
        let mut events = Vec::new();
        let outcome = run(&req, &mut events).await?;
        assert_eq!(outcome.text, "fresh");
        assert_eq!(outcome.session_id.as_deref(), Some("new-tid"));
        assert_eq!(fs::read_to_string(&stored)?, "new-tid");
        let args = fs::read_to_string(&log)?;
        assert!(!args.contains("resume"));
        assert!(!args.contains("old-tid"));
        Ok(())
    }

    struct ProgressSink {
        events: Vec<Event>,
        notify: std::sync::Arc<tokio::sync::Notify>,
    }

    impl ProgressSink {
        fn new() -> Self {
            Self {
                events: Vec::new(),
                notify: std::sync::Arc::new(tokio::sync::Notify::new()),
            }
        }
    }

    impl EventSink for ProgressSink {
        fn event(&mut self, event: Event) {
            if matches!(
                event,
                Event::Text(_)
                    | Event::ToolUse { .. }
                    | Event::ToolResult { .. }
                    | Event::ToolDetail { .. }
            ) {
                self.notify.notify_one();
            }
            self.events.push(event);
        }
    }

    async fn wait_pid_gone(pid: i32) {
        for _ in 0..100 {
            // SAFETY: signal 0 only probes existence of the recorded child pid.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("process {pid} still alive after interrupt");
    }

    #[tokio::test]
    async fn interrupt_flag_returns_partial_text_without_leaving_children() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("child.pid");
        let body = format!(
            r#"sleep 30 &
echo $! > {child}
printf '%s\n' '{{"type":"thread.started","thread_id":"tid-interrupt"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"a1","type":"agent_message","text":"partial"}}}}'
exec sleep 30"#,
            child = child.to_string_lossy()
        );
        let exe = fake_codex(dir.path(), &body);
        let mut req = fixture(dir.path(), &exe);
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        req.interrupt = Some(flag.clone());
        let mut sink = ProgressSink::new();
        let notify = sink.notify.clone();
        let req_task = req.clone();
        let started = std::time::Instant::now();
        let task = tokio::spawn(async move {
            let outcome = run(&req_task, &mut sink).await;
            (outcome, sink)
        });
        notify.notified().await;
        assert!(!task.is_finished(), "interrupt must fire while the CLI is waiting");
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let (outcome, sink) = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("interrupt returns promptly")
            .expect("join");
        assert!(started.elapsed() < Duration::from_secs(5));
        let outcome = outcome?;
        assert_eq!(outcome.stop_kind.as_deref(), Some("interrupted"));
        assert_eq!(outcome.failure, None);
        assert_eq!(outcome.text, "partial");
        assert_eq!(outcome.session_id.as_deref(), Some("tid-interrupt"));
        assert!(sink.events.contains(&Event::Text("partial".into())));
        let stored = req.anima_dir.join("shortterm/chat/codex_thread_id.txt");
        assert_eq!(fs::read_to_string(&stored)?, "tid-interrupt");
        let pid: i32 = fs::read_to_string(&child)?
            .trim()
            .parse()
            .expect("child pid");
        wait_pid_gone(pid).await;
        Ok(())
    }

    #[tokio::test]
    async fn resume_streams_partial_text_before_run_finishes_and_keeps_thread() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("args.txt");
        let ready = dir.path().join("ready.txt");
        let body = format!(
            r#"printf '%s\n' "$*" >> {log}
printf '%s\n' '{{"type":"thread.started","thread_id":"old-tid"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"a1","type":"agent_message","text":"partial resume"}}}}'
printf 'ready\n' > {ready}
exec sleep 30"#,
            log = log.to_string_lossy(),
            ready = ready.to_string_lossy()
        );
        let exe = fake_codex(dir.path(), &body);
        let mut req = fixture(dir.path(), &exe);
        let stored = req.anima_dir.join("shortterm/chat/codex_thread_id.txt");
        fs::create_dir_all(stored.parent().unwrap())?;
        fs::write(&stored, "old-tid")?;
        req.resume = true;
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        req.interrupt = Some(flag.clone());
        let mut sink = ProgressSink::new();
        let notify = sink.notify.clone();
        let task = tokio::spawn(async move {
            let outcome = run(&req, &mut sink).await;
            (outcome, sink)
        });
        loop {
            if fs::metadata(&ready).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        notify.notified().await;
        assert!(!task.is_finished(), "assistant text must arrive before finish");
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let (outcome, _) = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("interrupt returns promptly")
            .expect("join");
        let outcome = outcome?;
        assert_eq!(outcome.stop_kind.as_deref(), Some("interrupted"));
        assert_eq!(outcome.failure, None);
        assert_eq!(outcome.text, "partial resume");
        assert_eq!(outcome.session_id.as_deref(), Some("old-tid"));
        assert_eq!(fs::read_to_string(&stored)?, "old-tid");
        let args = fs::read_to_string(&log)?;
        let lines: Vec<&str> = args.lines().collect();
        assert_eq!(lines.len(), 1, "interrupted resume must not fall back: {args}");
        assert!(lines[0].contains("exec resume old-tid"), "{args}");
        Ok(())
    }

}
