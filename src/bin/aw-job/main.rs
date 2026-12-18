// Owner-provided configuration stays outside the public source tree.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, NaiveDateTime, Utc};
use serde_json::{Value, json};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
mod amplitude;
mod apply_watch;
mod approvals;
mod artifact;
mod audit;
mod backend;
mod baseline;
mod chat_receive;
mod chat_watch;
mod cloud;
mod crawl;
mod devices;
mod digest;
mod drafts;
mod events;
mod evidence;
mod flow;
mod forum;
mod github;
mod google;
mod guard;
mod handoff;
mod host;
mod host_jobs;
mod inbox;
mod inventory;
mod local;
mod mail;
mod monthly;
mod notes;
mod release;
mod remote;
mod review_ttl;
mod reviews;
mod rotation;
mod security;
mod settlement;
mod simulator;
mod temperature;
mod tidy;
mod tracker;
mod usage;

fn field<'a>(cfg: &'a Value, key: &str) -> Result<&'a str> {
    cfg[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {key}"))
}
fn path(cfg: &Value, key: &str) -> Result<PathBuf> {
    let value = field(cfg, key)?;
    let p = if let Some(rel) = value.strip_prefix("~/") {
        PathBuf::from(std::env::var_os("HOME").context("HOME unset")?).join(rel)
    } else {
        PathBuf::from(value)
    };
    ensure!(p.is_absolute(), "expected absolute path for {key}");
    Ok(p)
}
fn atomic(p: &Path, bytes: &[u8]) -> Result<()> {
    publish(p, bytes, true)
}
fn publish(p: &Path, bytes: &[u8], overwrite: bool) -> Result<()> {
    let parent = p.parent().context("output parent")?;
    ensure!(!p.is_symlink(), "unexpected symlink");
    let tmp = parent.join(format!(".aw-{}", uuid::Uuid::new_v4()));
    let mut output = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        output.write_all(bytes)?;
        output.sync_all()?;
        if overwrite {
            fs::rename(&tmp, p)?;
        } else {
            fs::hard_link(&tmp, p)?;
            fs::remove_file(&tmp)?;
        }
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
fn jst() -> FixedOffset {
    FixedOffset::east_opt(9 * 3600).unwrap()
}
fn parse_time(raw: &str) -> Result<DateTime<FixedOffset>> {
    if let Ok(ts) = DateTime::parse_from_rfc3339(raw) {
        return Ok(ts);
    }
    let mut t = raw.to_string();
    if t.len() >= 16
        && t.as_bytes()
            .get(16)
            .is_none_or(|v| matches!(v, b'+' | b'-' | b'Z'))
        && t.is_char_boundary(16)
    {
        t.insert_str(16, ":00")
    }
    if let Ok(ts) = DateTime::parse_from_rfc3339(&t) {
        return Ok(ts);
    }
    NaiveDateTime::parse_from_str(&t, "%Y-%m-%dT%H:%M:%S")?
        .and_local_timezone(jst())
        .single()
        .context("invalid time")
}
fn now(cfg: &Value) -> Result<DateTime<FixedOffset>> {
    match cfg.get("as_of") {
        Some(v) => {
            parse_time(v.as_str().context("invalid as_of")?).map(|t| t.with_timezone(&jst()))
        }
        None => Ok(Utc::now().with_timezone(&jst())),
    }
}
type Tool = fn(&[String], &Value) -> Result<()>;
const TOOLS: &[(&str, Tool)] = &[
    ("baseline", baseline::run),
    ("artifact-evidence", artifact::run),
    ("cron-evidence", evidence::run),
    ("containment", approvals::watch),
    ("delegates", approvals::delegates),
    ("routine", host::routine),
    ("capacity", host::check_capacity),
    ("refill", host::refill),
    ("reviews", reviews::run),
    ("flow", flow::run),
    ("events", events::run),
    ("guard", guard::run),
    ("json-history", host_jobs::history),
    ("weekly-check", host_jobs::weekly),
    ("kernel-check", host_jobs::kernel),
    ("tmp-patrol", host_jobs::patrol),
    ("beeper", host_jobs::beeper),
    ("gmail-watch", mail::unread),
    ("mail-sheet", mail::append),
    ("zoom-notes", notes::run),
    ("temperature", temperature::run),
    ("settlement", settlement::run),
    ("log-counts", guard::counts),
    ("sim-idle", simulator::run),
    ("inbox", inbox::run),
    ("monthly", monthly::run),
    ("forum", forum::run),
    ("apply-watch", apply_watch::run),
    ("tidy", tidy::run),
    ("inventory", inventory::run),
    ("crawl", crawl::run),
    ("device-env", devices::run),
    ("usage", usage::run),
    ("release", release::run),
    ("securityhub", security::hub),
    ("inspector", security::inspector),
    ("audit-month", audit::monthly),
    ("handoff", handoff::run),
    ("amplitude", amplitude::run),
    ("backend", backend::run),
    ("chat-watch", chat_watch::run),
    ("chat-receive", chat_receive::run),
    ("chat-combined", chat_receive::combined),
    ("tracker", tracker::run),
    ("canary", cloud::canary),
    ("patrol", cloud::patrol),
    ("promises", github::promises),
    ("releases", github::releases),
    ("watch-report", audit::run),
    ("freshness", local::freshness),
    ("ledger", local::ledger),
    ("scratch", local::scratch),
    ("review-ttl", review_ttl::run),
    ("weekly", digest::weekly),
    ("comments", remote::comments),
    ("sheet", remote::sheet),
    ("newer", remote::newer),
    ("compose", remote::compose),
];
fn main() -> Result<()> {
    let mut argv = std::env::args().skip(1);
    let name = argv.next().context("aw-job list | TOOL CONFIG [ARG ...]")?;
    if name == "list" {
        for (name, _) in TOOLS {
            println!("{name}");
        }
        return Ok(());
    }
    let file = PathBuf::from(argv.next().context("configuration file required")?);
    let mut input = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&file)?;
    let m = input.metadata()?;
    ensure!(
        m.is_file()
            && m.len() <= 1_048_576
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0,
        "use private configuration (0600)"
    );
    use std::io::Read;
    let mut bytes = Vec::new();
    (&mut input).take(1_048_577).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1_048_576, "oversized configuration");
    let (name, args, config) = if name == "--bound" {
        use sha2::{Digest, Sha256};
        ensure!(
            argv.next() == Some(format!("{:x}", Sha256::digest(&bytes))) && argv.next().is_none(),
            "configuration changed"
        );
        #[derive(serde::Deserialize)]
        struct Binding {
            tool: String,
            config: Value,
            args: Vec<String>,
        }
        let v: Binding =
            serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid binding"))?;
        (v.tool, v.args, v.config)
    } else {
        (
            name,
            argv.collect(),
            serde_json::from_slice(&bytes).context("invalid job configuration")?,
        )
    };
    let (_, tool) = TOOLS
        .iter()
        .find(|(n, _)| *n == name)
        .context("unknown tool")?;
    ensure!(config.is_object(), "expected configuration object");
    tool(&args, &config)
}
