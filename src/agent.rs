//! Local stdio tools. Identity is fixed by the launching harness, never by a model argument.
use crate::{
    data::{self, Profile},
    policy,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path},
};

pub fn mode() -> Option<String> {
    std::env::var("AW_V2_AGENT_TOOLS")
        .ok()
        .filter(|s| matches!(s.as_str(), "read" | "managed"))
}
fn schema(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}
pub fn tools(mode: &str) -> Vec<Value> {
    let text = json!({"type":"string"});
    let flag = json!({"type":"boolean"});
    let mut tools = vec![
        schema(
            "list_tasks",
            "List your own unarchived tasks. Filter by status, id, waiting state or update time.",
            json!({"task_id":text,"task_ids":{"type":"array","items":text},"status":text,"waiting":flag,"waiting_ref":text,"updated_after":text,"detail":flag,"offset":{"type":"integer","minimum":0}}),
            &[],
        ),
        schema(
            "read_memory_file",
            "Read a page of your Markdown knowledge, procedures, episodes, skills or current state. Offset is a line number.",
            json!({"path":text,"offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1}}),
            &["path"],
        ),
    ];
    if mode == "managed" {
        tools.push(schema("update_task","Keep a pending task open, record progress, set an explicit wait or resume. Final acceptance is separate.",json!({"task_id":text,"status":{"enum":["pending"],"type":"string"},"summary":text,"scope_note":text,"resume":flag,"waiting_for":{"type":"object","properties":{"kind":text,"ref":text,"until":text,"pr":text},"required":["kind"],"additionalProperties":false}}),&["task_id","status","summary"]));
        tools.push(schema(
            "write_memory_file",
            "Create or append Markdown in knowledge, episodes or current state. Cannot overwrite.",
            json!({"path":text,"content":text,"mode":{"type":"string","enum":["create","append"]}}),
            &["path", "content", "mode"],
        ));
    }
    tools
}
fn text<'a>(a: &'a Value, k: &str) -> Result<&'a str> {
    a[k].as_str()
        .filter(|v| !v.trim().is_empty() && v.len() <= 64000)
        .context("invalid field")
}
fn board(root: &Path, write: bool) -> Result<Connection> {
    let file = root.join("shared/taskboard.sqlite3");
    ensure!(file.canonicalize()? == file, "board symlink");
    let db = Connection::open_with_flags(
        file,
        if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
    )?;
    db.busy_timeout(std::time::Duration::from_secs(3))?;
    Ok(db)
}
fn list(db: &Connection, owner: &str, a: &Value) -> Result<Value> {
    let ids = a["task_ids"].as_array();
    ensure!(
        ids.is_none_or(|v| !v.is_empty() && v.len() <= 50 && v.iter().all(Value::is_string)),
        "task ids"
    );
    let mut stmt=db.prepare("SELECT task_id,entry_json FROM tasks WHERE anima=? AND archived=0 ORDER BY json_extract(entry_json,'$.updated_at') DESC,task_id")?;
    let mut rows = stmt.query([owner])?;
    let mut out = vec![];
    let mut skipped = 0;
    let since = a["updated_after"]
        .as_str()
        .map(chrono::DateTime::parse_from_rfc3339)
        .transpose()?;
    let offset = a["offset"].as_u64().unwrap_or_default();
    let mut bytes = 0;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if a.get("task_id").is_some_and(|v| v != &id)
            || ids.is_some_and(|v| !v.contains(&json!(id)))
        {
            continue;
        }
        let entry: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let wait = &entry["meta"]["waiting_for"];
        if a.get("status").is_some_and(|v| v != &entry["status"])
            || a.get("waiting_ref").is_some_and(|v| v != &wait["ref"])
            || a["waiting"].as_bool().is_some_and(|b| b == wait.is_null())
        {
            continue;
        }
        if let Some(t) = since
            && chrono::DateTime::parse_from_rfc3339(text(&entry, "updated_at")?)? <= t
        {
            continue;
        }
        if skipped < offset {
            skipped += 1;
            continue;
        }
        let mut item = json!({"task_id":id,"status":entry["status"],"updated_at":entry["updated_at"],"summary":entry["summary"],"waiting_for":wait});
        if a["detail"] == true {
            for k in ["original_instruction", "source", "assignee", "relay_chain"] {
                item[k] = entry[k].clone()
            }
        }
        bytes += item.to_string().len();
        if out.len() == 50 || bytes > 64000 {
            ensure!(!out.is_empty(), "entry too large");
            return Ok(json!({"tasks":out,"next_offset":offset+out.len() as u64}));
        }
        out.push(item);
    }
    Ok(json!({"tasks":out,"next_offset":null}))
}
fn update(db: &mut Connection, owner: &str, a: &Value) -> Result<Value> {
    ensure!(a["status"] == "pending", "only pending");
    let id = text(a, "task_id")?;
    let summary = text(a, "summary")?;
    ensure!(summary.len() <= 4000, "summary");
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let raw:String=tx.query_row("SELECT entry_json FROM tasks WHERE anima=? AND task_id=? AND current_attempt IS NULL AND archived=0",params![owner,id],|r|r.get(0))?;
    let mut v: Value = serde_json::from_str(&raw)?;
    ensure!(
        v["status"] == "pending" && v["task_id"] == id,
        "not pending"
    );
    let stamp = chrono::Local::now().to_rfc3339();
    v["updated_at"] = json!(stamp);
    v["summary"] = json!(summary);
    if let Some(note) = a.get("scope_note") {
        v["meta"]["scope_note"] = note.clone()
    }
    let mut ready = None;
    if a["resume"] == true {
        ensure!(
            a.get("waiting_for").is_none() && v["meta"]["waiting_for"].is_object(),
            "invalid resume"
        );
        v["meta"]
            .as_object_mut()
            .context("metadata")?
            .remove("waiting_for");
        tx.execute(
            "DELETE FROM task_waits WHERE anima=? AND task_id=?",
            params![owner, id],
        )?;
        ready = Some(1);
    } else if let Some(wait) = a.get("waiting_for") {
        let kind = text(wait, "kind")?;
        ensure!(
            matches!(kind, "time" | "message" | "task" | "external"),
            "waiting kind"
        );
        if let Some(until) = wait["until"].as_str() {
            ensure!(
                chrono::DateTime::parse_from_rfc3339(until)? > chrono::Utc::now(),
                "past deadline"
            )
        }
        if kind == "time" {
            text(wait, "until")?;
        } else {
            text(wait, "ref")?;
        }
        tx.execute(
            "DELETE FROM task_waits WHERE anima=? AND task_id=?",
            params![owner, id],
        )?;
        let reference = wait["ref"].as_str();
        let external_job = kind == "external" && reference.is_some_and(|v| v.starts_with("job:"));
        if external_job {
            let key = &text(wait, "ref")?[4..];
            ensure!(
                key.len() == 32 && key.bytes().all(|v| v.is_ascii_hexdigit()),
                "job reference"
            );
            text(wait, "until")?;
        }
        if kind != "external" || external_job {
            let mut target = None;
            if kind == "task" {
                let other = text(wait, "ref")?;
                ensure!(
                    other != id
                        && tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM tasks WHERE anima=? AND task_id=?)",
                            params![owner, other],
                            |r| r.get::<_, bool>(0)
                        )?,
                    "invalid task reference"
                );
                target = Some(owner);
            }
            tx.execute("INSERT INTO task_waits(anima,task_id,kind,ref_anima,ref_task_id,until,created_at) VALUES(?,?,?,?,?,?,?)",params![owner,id,kind,target,reference,wait["until"].as_str(),stamp])?;
        }
        v["meta"]["waiting_for"] = wait.clone();
        ready = Some(0);
    }
    ensure!(tx.execute("UPDATE tasks SET entry_json=?1, ready=CASE WHEN ?2=1 AND input_json IS NULL THEN 0 ELSE COALESCE(?2,ready) END WHERE anima=?3 AND task_id=?4 AND current_attempt IS NULL",params![v.to_string(),ready,owner,id])?==1,"update lost");
    tx.commit()?;
    Ok(json!({"task_id":id,"status":"pending","updated_at":stamp}))
}
fn memory(p: &Profile, a: &Value, write: bool) -> Result<Value> {
    let relative = Path::new(text(a, "path")?);
    ensure!(
        relative
            .components()
            .all(|v| matches!(v, Component::Normal(_)))
            && relative.extension().is_some_and(|v| v == "md"),
        "invalid relative path"
    );
    let top = relative
        .iter()
        .next()
        .context("path")?
        .to_str()
        .context("invalid")?;
    ensure!(
        matches!(top, "knowledge" | "episodes")
            || relative == Path::new("state/current_state.md")
            || (!write && matches!(top, "procedures" | "skills")),
        "not memory"
    );
    let target = p.dir.join(relative);
    ensure!(
        target.parent().context("parent")?.canonicalize()? == target.parent().unwrap()
            && !target.is_symlink(),
        "memory symlink"
    );
    policy::file(p, &target, write)?;
    let mut opts = fs::OpenOptions::new();
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600);
    if write {
        let mode = text(a, "mode")?;
        ensure!(matches!(mode, "create" | "append"), "mode");
        let content = text(a, "content")?;
        let mut f = opts
            .create_new(mode == "create")
            .append(true)
            .open(target)?;
        f.try_lock()?;
        let m = f.metadata()?;
        use std::os::unix::fs::MetadataExt;
        ensure!(
            m.is_file()
                && m.nlink() == 1
                && m.uid() == unsafe { libc::geteuid() }
                && m.len() + content.len() as u64 <= 4000000,
            "invalid file"
        );
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        return Ok(json!({"bytes":content.len()}));
    }
    let f = opts.read(true).open(target)?;
    ensure!(f.metadata()?.is_file(), "regular file only");
    let offset = a["offset"].as_u64().unwrap_or(0) as usize;
    let limit = a["limit"].as_u64().unwrap_or(1000).clamp(1, 1000) as usize;
    let mut out = String::new();

    for (n, line) in std::io::BufReader::new(f.take(4000001))
        .lines()
        .skip(offset)
        .enumerate()
    {
        let line = line?;
        if n >= limit || out.len() + line.len() > 45000 {
            ensure!(n > 0, "oversized line");
            return Ok(json!({"content":out,"next_offset":offset+n}));
        }
        out.push_str(&line);
        out.push('\n');
    }
    Ok(json!({"content":out,"next_offset":null}))
}
pub fn call(dir: &Path, mode: &str, name: &str, a: &Value) -> Result<Value> {
    let owner = dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid owner")?;
    let root = dir.parent().and_then(Path::parent).context("root")?;
    ensure!(
        data::valid(owner) && dir.canonicalize()? == dir && root.join("animas").join(owner) == dir,
        "invalid profile"
    );
    let p = data::profiles(root)?
        .remove(owner)
        .context("missing profile")?;
    ensure!(p.enabled, "disabled");
    let def = tools(mode)
        .into_iter()
        .find(|v| v["name"] == name)
        .context("unknown tool")?;
    for (k, v) in a.as_object().context("arguments")? {
        let expected = &def["inputSchema"]["properties"][k]["type"];
        ensure!(
            expected
                == if v.is_string() {
                    "string"
                } else if v.is_boolean() {
                    "boolean"
                } else if v.is_u64() {
                    "integer"
                } else if v.is_object() {
                    "object"
                } else if v.is_array() {
                    "array"
                } else {
                    "invalid"
                },
            "invalid parameter"
        )
    }
    let write = matches!(name, "write_memory_file" | "update_task");
    if write {
        ensure!(
            mode == "managed" && !crate::legacy_live(root) && !crate::read_only(),
            "not writable"
        )
    }
    match name {
        "list_tasks" => list(&board(root, false)?, owner, a),
        "update_task" => update(&mut board(root, true)?, owner, a),
        "read_memory_file" | "write_memory_file" => memory(&p, a, write),
        _ => bail!("unknown operation"),
    }
}
fn request(dir: &Path, mode: &str, msg: &Value) -> Value {
    let id = &msg["id"];
    let result = match msg["method"].as_str() {
        Some("initialize") => {
            let protocol = msg["params"]["protocolVersion"]
                .as_str()
                .filter(|s| ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"].contains(s))
                .unwrap_or("2025-06-18");
            json!({"protocolVersion":protocol,"capabilities":{"tools":{}},"serverInfo":{"name":"aw","version":env!("CARGO_PKG_VERSION")}})
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools":tools(mode)}),
        Some("tools/call") => {
            let p = &msg["params"];
            let reply = call(
                dir,
                mode,
                p["name"].as_str().unwrap_or_default(),
                &p["arguments"],
            );
            let failed = reply.is_err();
            let content = reply.map(|v| v.to_string()).unwrap_or_else(|_| {
                "Rejected or unavailable. No completion confirmed.".to_string()
            });
            json!({"isError":failed,"content":[{"type":"text","text":content}]})
        }
        _ => {
            return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unknown method"}});
        }
    };
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
pub fn serve() -> Result<()> {
    let mut args = std::env::args().skip(2);
    let dir = args.next().context("profile")?;
    let mode = args.next().context("mode")?;
    ensure!(matches!(mode.as_str(), "read" | "managed"), "unknown mode");
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    loop {
        let mut line = String::new();
        let n = stdin.by_ref().take(262145).read_line(&mut line)?;
        if n == 0 {
            return Ok(());
        }
        ensure!(n <= 262144, "oversized request");
        let v: Value = serde_json::from_str(&line)?;
        if v.get("id").is_none() {
            continue;
        }
        writeln!(stdout, "{}", request(Path::new(&dir), &mode, &v))?;
        stdout.flush()?;
    }
}
pub fn configure(cmd: &mut tokio::process::Command, p: &Profile, codex: bool) -> Result<()> {
    let Some(mode) = mode() else { return Ok(()) };
    let exe = std::env::current_exe()?;
    let args = json!(["mcp", p.dir, mode]);
    if codex {
        cmd.args([
            "-c",
            &format!("mcp_servers.aw.command={}", json!(exe)),
            "-c",
            &format!("mcp_servers.aw.args={args}"),
        ]);
    } else {
        let config = json!({"mcpServers":{"aw":{"command":exe,"args":args}}});
        cmd.args([
            "--mcp-config",
            &config.to_string(),
            "--allowedTools",
            "mcp__aw",
        ]);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_identity_and_pending_only() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let d = root.join("animas/runner");
        fs::create_dir_all(d.join("knowledge"))?;
        fs::create_dir(root.join("shared"))?;
        fs::write(d.join("status.json"), r#"{"model":"test"}"#)?;
        fs::write(
            d.join("permissions.json"),
            r#"{"commands":{},"external_tools":{}}"#,
        )?;
        let db = Connection::open(root.join("shared/taskboard.sqlite3"))?;
        db.execute_batch(include_str!("../tests/fixtures/taskboard.sql"))?;
        for owner in ["runner", "other"] {
            db.execute(
                "INSERT INTO tasks(anima,task_id,entry_json) VALUES(?,?,?)",
                params![
                    owner,
                    "one",
                    json!({"task_id":"one","status":"pending","summary":owner,"meta":{"keep":42}})
                        .to_string()
                ],
            )?;
        }
        let get = || call(&d, "read", "list_tasks", &json!({}));
        assert_eq!(get()?["tasks"].as_array().unwrap().len(), 1);
        assert!(call(&d, "read", "list_tasks", &json!({"owner":"other"})).is_err());
        let args = json!({"task_id":"one","status":"pending","summary":"investigating","waiting_for":{"kind":"external","ref":"result"}});
        let put = || call(&d, "managed", "update_task", &args);
        assert!(call(&d, "read", "update_task", &args).is_err());
        assert!(
            call(
                &d,
                "managed",
                "update_task",
                &json!({"task_id":"one","status":"done","summary":"premature"})
            )
            .is_err()
        );
        put()?;
        assert_eq!(get()?["tasks"][0]["summary"], "investigating");
        db.execute_batch("UPDATE tasks SET current_attempt='active' WHERE anima='runner'")?;
        assert!(put().is_err());
        fs::write(root.join("server.pid"), std::process::id().to_string())?;
        assert!(
            call(
                &d,
                "managed",
                "write_memory_file",
                &json!({"path":"knowledge/n.md","content":"text","mode":"create"})
            )
            .is_err()
        );
        fs::remove_file(root.join("server.pid"))?;
        assert!(
            call(
                &d,
                "managed",
                "write_memory_file",
                &json!({"path":"knowledge/../status.json","content":"x","mode":"create"})
            )
            .is_err()
        );
        fs::write(d.join("knowledge/n.md"), "one\ntwo\n")?;
        assert_eq!(
            call(
                &d,
                "read",
                "read_memory_file",
                &json!({"path":"knowledge/n.md","limit":1})
            )?["next_offset"],
            1
        );
        let msg = request(&d, "read", &json!({"id":1,"method":"tools/list"}));
        assert_eq!(msg["result"]["tools"].as_array().unwrap().len(), 2);
        Ok(())
    }
}
