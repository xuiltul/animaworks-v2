//! Opt-in local delivery only. No operator identity, HTTP, commands or cross-host routes.
use crate::data;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path};

fn field<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key]
        .as_str()
        .filter(|s| data::valid(s))
        .context("invalid delivery field")
}
pub fn deliver(root: &Path, from: &str, args: &Value) -> Result<Value> {
    let to = field(args, "to")?;
    let key = field(args, "request_id")?;
    let thread = field(args, "thread_id")?;
    let intent = field(args, "intent")?;
    ensure!(
        matches!(intent, "question" | "report") && from != to,
        "invalid internal route"
    );
    let body = args["content"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 8000)
        .context("invalid message")?;
    let profiles = data::profiles(root)?;
    for name in [from, to] {
        ensure!(
            profiles.get(name).is_some_and(|p| p.enabled),
            "inactive route"
        );
    }
    let allow = root.join("run/internal-v2.allow");
    ensure!(allow.canonicalize()? == allow, "unsafe policy");
    let routes = String::from_utf8(crate::native::private(&allow, 65536)?)?;
    let route = format!("{from} {to} {intent}");
    ensure!(
        routes.lines().any(|r| r == route),
        "internal route not approved"
    );
    let dir = root.join("shared/inbox").join(to);
    ensure!(dir.canonicalize()? == dir && dir.is_dir(), "invalid inbox");
    let processed = dir.join("processed");
    if processed.try_exists()? {
        ensure!(
            processed.canonicalize()? == processed && processed.is_dir(),
            "invalid archive"
        )
    }
    let id = format!("v2_{:x}", Sha256::digest(format!("{from}\0{to}\0{key}")));
    let file = format!("{id}.json");
    let event = json!({"id":id,"thread_id":thread,"from_person":from,"to_person":to,"source":"anima","type":"message","intent":intent,"content":body,"timestamp":chrono::Local::now().to_rfc3339()});
    // Serialize producers. The consumer hard-links into processed before removing the inbox entry.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".v2-delivery.lock"))?;
    lock.lock()?;
    for target in [dir.join(&file), processed.join(&file)] {
        if target.try_exists()? {
            let prev: Value = serde_json::from_slice(&crate::native::private(&target, 65536)?)?;
            for k in [
                "id",
                "thread_id",
                "from_person",
                "to_person",
                "source",
                "type",
                "intent",
                "content",
            ] {
                ensure!(
                    prev[k] == event[k],
                    "request id reused with different content"
                );
            }
            return Ok(json!({"id":id,"status":"already_recorded"}));
        }
    }
    let tmp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let mut out = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        out.write_all(&serde_json::to_vec(&event)?)?;
        out.sync_all()?;
        fs::hard_link(&tmp, dir.join(&file))?;
        fs::File::open(&dir)?.sync_all()?;
        Ok(())
    })();
    let _ = fs::remove_file(&tmp);
    result?;
    Ok(json!({"id":id,"status":"queued"}))
}

#[test]
fn route_requires_owner_approval_and_deduplicates_after_processing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    for name in ["alice", "bob"] {
        let dir = root.join("animas").join(name);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("status.json"), r#"{"model":"test"}"#)?;
    }
    let inbox = root.join("shared/inbox/bob");
    fs::create_dir_all(inbox.join("processed"))?;
    fs::create_dir(root.join("run"))?;
    let mut args = json!({"request_id":"once","thread_id":"thread","to":"bob","content":"synthetic","intent":"report"});
    assert!(deliver(&root, "alice", &args).is_err());
    let path = root.join("run/internal-v2.allow");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    writeln!(f, "alice bob report")?;
    let first = deliver(&root, "alice", &args)?;
    assert_eq!(first["status"], "queued");
    let file = format!("{}.json", first["id"].as_str().unwrap());
    fs::rename(inbox.join(&file), inbox.join("processed").join(&file))?;
    assert_eq!(
        deliver(&root, "alice", &args)?["status"],
        "already_recorded"
    );
    assert!(!inbox.join(&file).exists());
    args["content"] = json!("changed");
    assert!(deliver(&root, "alice", &args).is_err());
    args["intent"] = json!("question");
    assert!(deliver(&root, "alice", &args).is_err());
    Ok(())
}
