// An operator can replace a legacy command without rewriting cron.md or
// changing the dispatch key shared by the two schedulers.
use crate::{
    commands,
    data::{Job, Profile},
};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    process::Command,
};

pub(crate) fn private(path: &Path, max: u64) -> Result<Vec<u8>> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file()
            && m.mode() & 0o077 == 0
            && m.uid() == unsafe { libc::geteuid() }
            && m.len() <= max,
        "invalid native file"
    );
    let mut bytes = vec![];
    f.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= max, "oversized native file");
    Ok(bytes)
}

struct Route {
    tool: String,
    pin: String,
    apply: bool,
    github_read: bool,
    refs: Vec<(String, String)>,
}
fn key_allowed(tool: &str, key: &str) -> bool {
    match key {
        "GH_TOKEN" => matches!(tool, "events" | "reviews" | "apply-watch" | "release"),
        "AMP_KEY" | "AMP_SECRET" => tool == "amplitude",
        "AW_V2_USAGE_TOKEN" | "AW_V2_USAGE_HEADERS" => {
            matches!(tool, "amplitude" | "backend" | "usage" | "monthly")
        }
        "AW_V2_EDGE_HOST" | "AW_V2_EDGE_CLIENT" | "AW_V2_EDGE_SECRET" => {
            matches!(tool, "forum" | "patrol" | "backend" | "usage" | "amplitude")
        }
        "AW_V2_FLOW_TOKEN" => tool == "patrol",
        "AW_V2_FLOW_HEADERS" => tool == "patrol",
        "AW_V2_FORUM_TOKEN" => tool == "forum",
        "AW_V2_RELEASE_SECRET" => tool == "release",
        "BRAVE_API_KEY" => tool == "crawl",
        "BEEPER_ACCESS_TOKEN" => tool == "beeper",
        "AW_V2_ZOOM_ACCESS" => tool == "zoom-notes",
        "AW_V2_SLACK_TOKEN" => tool == "temperature",
        "AW_V2_GOOGLE_CLIENT_ID" | "AW_V2_GOOGLE_CLIENT_SECRET" => {
            matches!(tool, "sheet" | "mail-sheet" | "monthly" | "gmail-watch")
        }
        "AW_V2_SHEETS_TOKEN" | "AW_V2_SHEETS_TOKEN_REFRESH" | "AW_V2_SHEETS_TOKEN_OAUTH" => {
            matches!(tool, "sheet" | "mail-sheet" | "monthly")
        }
        "AW_V2_CHATWORK_OWNER" | "AW_V2_CHATWORK_SELF" => tool == "chat-combined",
        "AW_V2_CHATWORK_TOKEN" => {
            matches!(
                tool,
                "tracker" | "chat-receive" | "newer" | "gmail-watch" | "temperature"
            )
        }
        _ => {
            matches!(tool, "mail-sheet" | "gmail-watch")
                && key.strip_prefix("AW_V2_GMAIL_").is_some_and(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                })
        }
    }
}
fn resolve(dir: &Path, id: &str) -> Result<Option<Route>> {
    let allow = dir.join("native.allow");
    let file = dir.join("native").join(format!("{id}.json"));
    let mut selected = None;
    if allow.try_exists()? {
        ensure!(allow.canonicalize()? == allow, "unsafe native list");
        let list = String::from_utf8(private(&allow, 1 << 20)?)?;
        for line in list.lines().filter(|s| !s.trim().is_empty()) {
            let (digest, pin) = line.split_once(' ').context("invalid native approval")?;
            ensure!(
                [digest, pin]
                    .iter()
                    .all(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit())),
                "invalid native approval"
            );
            if digest == id {
                ensure!(
                    selected.replace(pin.to_owned()).is_none(),
                    "duplicate approval"
                )
            }
        }
    }
    let Some(pin) = selected else {
        ensure!(
            !dir.join("native-only").try_exists()? && !file.is_symlink() && !file.try_exists()?,
            "missing native approval"
        );
        return Ok(None);
    };
    ensure!(file.canonicalize()? == file, "unsafe native job");
    let bytes = private(&file, 1 << 20)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == pin,
        "native job changed"
    );
    let v: serde_json::Value = serde_json::from_slice(&bytes)?;
    ensure!(
        v["digest"] == id
            && v["config"].is_object()
            && v["config"].get("fixture").is_none()
            && v["config"].get("as_of").is_none()
            && v["args"]
                .as_array()
                .is_some_and(|a| a.iter().all(|x| x.is_string())),
        "invalid native job"
    );
    let tool = v["tool"].as_str().context("tool")?;
    ensure!(crate::data::valid(tool), "invalid tool name");
    let apply = v["args"].as_array().unwrap().iter().any(|a| a == "--apply");
    let mut refs = vec![];
    if let Some(map) = v.get("refs") {
        for (k, x) in map.as_object().context("expected reference map")? {
            let r = x.as_str().context("reference")?;
            ensure!(
                key_allowed(tool, k)
                    && r.split('/').count() == 2
                    && r.split('/').all(|s| !s.is_empty()
                        && s != "."
                        && s != ".."
                        && !s.chars().any(char::is_control)),
                "invalid job reference"
            );
            refs.push((k.clone(), r.to_string()))
        }
    }
    Ok(Some(Route {
        pin,
        tool: tool.into(),
        github_read: matches!(
            tool,
            "comments"
                | "reviews"
                | "promises"
                | "releases"
                | "release"
                | "events"
                | "handoff"
                | "inbox"
                | "apply-watch"
        ) || (tool == "flow" && v["args"][0] != "slots"),
        apply,
        refs,
    }))
}

// A single operator-owned choice for adapters launched by an existing
// scheduler. Individual jobs cannot select another vault.
fn vault_name(dir: &Path, env: Option<String>) -> Result<String> {
    let vault = if let Some(v) = env {
        v
    } else {
        let file = dir.join("native.vault");
        ensure!(file.canonicalize()? == file, "unsafe vault path");
        String::from_utf8(private(&file, 256)?)?.trim().to_owned()
    };
    ensure!(crate::data::valid(&vault), "invalid vault");
    Ok(vault)
}

#[test]
fn vault_fallback_is_private_and_cannot_override_environment() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let d = dir.path().canonicalize()?;
    assert!(vault_name(&d, None).is_err());
    let p = d.join("native.vault");
    use std::os::unix::fs::PermissionsExt;
    fs::write(&p, "example\n")?;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
    assert_eq!(vault_name(&d, None)?, "example");
    fs::write(&p, "example/other")?;
    assert!(vault_name(&d, None).is_err());
    assert_eq!(vault_name(&d, Some("fixed".into()))?, "fixed");
    fs::write(&p, "example")?;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o644))?;
    assert!(vault_name(&d, None).is_err());
    Ok(())
}
pub fn command(root: &Path, p: &Profile, j: &Job) -> Result<Option<Command>> {
    let dir = root.join("run/cron-v2");
    let id = commands::digest(&p.name, j);
    let Some(Route {
        pin,
        tool,
        apply,
        github_read,
        refs,
    }) = resolve(&dir, &id)?
    else {
        return Ok(None);
    };
    crate::policy::command(p, &format!("aw-job {tool}"))?;
    let bin = std::env::current_exe()?.with_file_name("aw-job");
    let m = bin.symlink_metadata()?;
    ensure!(
        m.is_file()
            && m.mode() & 0o022 == 0
            && (m.uid() == 0 || m.uid() == unsafe { libc::geteuid() }),
        "unsafe tool executable"
    );
    if tool == "sheet" || (tool == "monthly" && apply) || tool == "mail-sheet" {
        crate::policy::external(p, "google_sheets", "read", false)?;
    }
    if tool == "monthly" && apply {
        crate::policy::external(p, "google_sheets", "add_tabs", true)?;
    }
    if tool == "release" && apply {
        crate::policy::command(p, "gh workflow run terraform-apply.yml")?;
        crate::policy::command(p, "gh workflow run one-click-release.yml")?;
    }
    if github_read {
        crate::policy::external(p, "github", "issues", false)?;
    }
    if matches!(
        tool.as_str(),
        "chat-combined" | "chat-watch" | "tracker" | "chat-receive" | "newer"
    ) {
        crate::policy::external(p, "chatwork", "messages", false)?;
    }
    if tool == "zoom-notes" {
        crate::policy::external(p, "zoom", "notes", false)?;
    }
    if tool == "temperature" && apply {
        crate::policy::external(p, "slack", "send", true)?;
        crate::policy::external(p, "chatwork", "send", true)?;
    }
    if matches!(tool.as_str(), "gmail-watch" | "mail-sheet") {
        crate::policy::external(p, "gmail", "unread", false)?;
        if tool == "mail-sheet" && apply {
            crate::policy::external(p, "google_sheets", "append", true)?;
        } else if apply {
            crate::policy::external(p, "chatwork", "send", true)?;
        }
    }
    let vault = if refs.is_empty() {
        String::new()
    } else {
        vault_name(&dir, std::env::var("AW_V2_VAULT").ok())?
    };
    let mut cmd = if refs.is_empty() {
        Command::new(&bin)
    } else {
        let home = std::env::var_os("HOME").context("home")?;
        let mut wrapper = Command::new(Path::new(&home).join(".local/bin/opsa"));
        wrapper.args(["run", "--"]).arg(&bin);
        wrapper
    };
    cmd.env_clear();
    for k in ["HOME", "PATH", "LANG", "TMPDIR", "USER"] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    for (key, r) in refs {
        cmd.env(key, format!("op://{vault}/{r}"));
    }
    cmd.arg("--bound")
        .arg(dir.join("native").join(format!("{id}.json")))
        .arg(pin);
    Ok(Some(cmd))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reference_scope() {
        assert!(key_allowed("events", "GH_TOKEN"));
        assert!(key_allowed("apply-watch", "GH_TOKEN"));
        assert!(!key_allowed("flow", "GH_TOKEN"));
        assert!(key_allowed("gmail-watch", "AW_V2_GMAIL_WORK"));
        assert!(!key_allowed("gmail-watch", "PATH"));
        assert!(key_allowed("gmail-watch", "AW_V2_GOOGLE_CLIENT_SECRET"));
        assert!(!key_allowed("gmail-watch", "AW_V2_SHEETS_TOKEN_REFRESH"));
        assert!(!key_allowed("temperature", "AW_V2_GOOGLE_CLIENT_SECRET"));

        assert!(!key_allowed("ledger", "AW_V2_CHATWORK_TOKEN"));
        assert!(!key_allowed("gmail-watch", "AW_V2_GMAIL_x="));
    }
    #[test]
    fn approval_is_bound_to_exact_job_and_config() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().canonicalize()?;
        let id = "a".repeat(64);
        let f = dir.join(format!("native/{id}.json"));
        assert!(resolve(&dir, &id)?.is_none());
        fs::create_dir(dir.join("native"))?;
        let data =
            serde_json::json!({"digest":id,"config":{},"tool":"freshness","args":[]}).to_string();
        let put = |path: &Path, text: &str| -> Result<()> {
            use std::io::Write;
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)?
                .write_all(text.as_bytes())?;
            Ok(())
        };
        put(&f, &data)?;
        assert!(resolve(&dir, &id).is_err());
        put(
            &dir.join("native.allow"),
            &format!("{id} {:x}", Sha256::digest(&data)),
        )?;
        assert_eq!(resolve(&dir, &id)?.unwrap().tool, "freshness");
        put(&f, "{}")?;
        assert!(resolve(&dir, &id).is_err());
        fs::remove_file(f)?;
        assert!(resolve(&dir, &id).is_err());
        put(&dir.join("native-only"), "")?;
        assert!(resolve(&dir, &"b".repeat(64)).is_err());
        Ok(())
    }
}
