// Only the credential's loopback endpoint is used. No v1 vault access.
use crate::data::Profile;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, fs, io::Write, path::Path, time::Duration};
#[derive(Deserialize)]
struct Endpoints {
    credentials: HashMap<String, Endpoint>,
}
#[derive(Deserialize)]
struct Endpoint {
    base_url: Option<String>,
}
fn endpoint(p: &Profile, kind: &str) -> Result<(reqwest::Url, bool)> {
    let explicit = std::env::var("AW_V2_OPENAI_BASE").ok();
    let configured = explicit.is_none();
    let base = if let Some(url) = explicit {
        url
    } else {
        let root = p
            .dir
            .parent()
            .and_then(Path::parent)
            .context("missing data root")?;
        let endpoints: Endpoints =
            serde_json::from_reader(fs::File::open(root.join("config.json"))?)?;
        let id = if matches!(kind, "heartbeat" | "cron") {
            p.background_credential.as_ref().or(p.credential.as_ref())
        } else {
            p.credential.as_ref()
        }
        .context("missing credential")?;
        endpoints
            .credentials
            .get(id)
            .and_then(|v| v.base_url.clone())
            .context("missing endpoint")?
    };
    let url = reqwest::Url::parse(&format!("{}/chat/completions", base.trim_end_matches('/')))?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "invalid endpoint"
    );
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    ensure!(
        local || (!configured && url.scheme() == "https"),
        "use a loopback endpoint or explicit HTTPS URL"
    );
    Ok((url, !configured))
}
fn tool(work: &Path, call: &Value) -> Result<String> {
    let f = &call["function"];
    let args: Value = serde_json::from_str(f["arguments"].as_str().context("arguments")?)?;
    let name = args["name"].as_str().context("filename")?;
    let attachment = name.strip_prefix("attachments/");
    let name = attachment.unwrap_or(name);
    if attachment.is_some() {
        ensure!(
            f["name"] == "read_file"
                && name.len() <= 255
                && !name.starts_with('.')
                && !name.is_empty()
                && !name.contains(['/', char::from(92)]),
            "invalid attachment"
        );
        let sub = work.join("attachments");
        ensure!(sub.canonicalize()? == sub, "invalid attachment directory");
    } else {
        ensure!(
            !name.starts_with('.')
                && !name.is_empty()
                && name.len() <= 100
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c)),
            "invalid file name"
        );
    }
    let path = if attachment.is_some() {
        work.join("attachments").join(name)
    } else {
        work.join(name)
    };
    match f["name"].as_str() {
        Some("create_file") => {
            let content = args["content"].as_str().context("missing content")?;
            ensure!(content.len() <= 64000, "size limit");
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            Ok("created".into())
        }
        Some("read_file") => {
            use std::io::{Read, Seek, SeekFrom};
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let mut input = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            let meta = input.metadata()?;
            ensure!(meta.is_file() && meta.nlink() == 1, "invalid input");
            let offset = args
                .get("offset")
                .map(|v| v.as_u64().context("invalid offset"))
                .transpose()?
                .unwrap_or(0);
            ensure!(offset <= meta.len(), "offset beyond end");
            input.seek(SeekFrom::Start(offset))?;
            let mut bytes = Vec::new();
            input.take(64001).read_to_end(&mut bytes)?;
            let more = bytes.len() > 64000;
            bytes.truncate(64000);
            let text = match std::str::from_utf8(&bytes) {
                Ok(text) => text,
                Err(e) if more && e.error_len().is_none() => {
                    std::str::from_utf8(&bytes[..e.valid_up_to()])?
                }
                Err(e) => return Err(e.into()),
            };
            ensure!(!text.contains('\0'), "binary file");
            if more {
                Ok(format!(
                    "{text}\n[read_file next byte offset {}]",
                    offset + text.len() as u64
                ))
            } else {
                Ok(text.to_owned())
            }
        }
        _ => bail!("unknown tool"),
    }
}
pub async fn complete(
    p: &Profile,
    kind: &str,
    work: &Path,
    model: &str,
    prompt: &str,
) -> Result<(String, usize)> {
    let (url, explicit) = endpoint(p, kind)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .build()?;
    let mut messages = vec![json!({"role":"user","content":prompt})];
    let mut tools = json!([
    {"type":"function","function":{"name":"create_file","description":"Create one new text file in this working directory. Existing files cannot be overwritten.","parameters":{"type":"object","properties":{"name":{"type":"string"},"content":{"type":"string"}},"required":["name","content"],"additionalProperties":false}}},
    {"type":"function","function":{"name":"read_file","description":"Read up to 64000 bytes of a UTF-8 file in this working directory. Continue with the byte offset returned at the end.","parameters":{"type":"object","properties":{"name":{"type":"string"},"offset":{"type":"integer","minimum":0}},"required":["name"],"additionalProperties":false}}}
    ]);
    if kind == "recheck" {
        tools.as_array_mut().unwrap().remove(0);
    }
    let mode = crate::agent::mode_for(kind);
    if let Some(m) = &mode {
        for d in crate::agent::tools(m) {
            tools.as_array_mut().unwrap().push(json!({"type":"function","function":{"name":d["name"],"description":d["description"],"parameters":d["inputSchema"]}}));
        }
    }
    if kind == "meeting" {
        tools = json!([]);
    }
    let mut actions = 0;
    for _ in 0..6 {
        let mut req = client
            .post(url.clone())
            .json(&json!({"model":model,"messages":messages,"tools":tools,"stream":false}));
        if explicit && let Ok(key) = std::env::var("AW_V2_OPENAI_KEY") {
            req = req.bearer_auth(key)
        }
        let mut response = req.send().await?.error_for_status()?;
        let mut body = vec![];
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                body.len() + chunk.len() < 8 * 1024 * 1024,
                "response too large"
            );
            body.extend_from_slice(&chunk);
        }
        let v: Value = serde_json::from_slice(&body)?;
        let choice = &v["choices"][0];
        let msg = &choice["message"];
        if choice["finish_reason"] == "tool_calls" {
            ensure!(kind != "meeting", "meeting tools disabled");
            let calls = msg["tool_calls"].as_array().context("bad calls")?;
            ensure!(!calls.is_empty() && calls.len() <= 8, "invalid tool count");
            messages.push(msg.clone());
            for call in calls {
                crate::policy::check_work(p, work)?;
                let name = call["function"]["name"].as_str().unwrap_or_default();
                ensure!(
                    kind != "recheck" || name != "create_file",
                    "read-only recheck"
                );
                let response = if let Some(mode) = &mode
                    && !matches!(name, "read_file" | "create_file")
                {
                    let args: Value = serde_json::from_str(
                        call["function"]["arguments"]
                            .as_str()
                            .context("arguments")?,
                    )?;
                    crate::agent::call(&p.dir, mode, name, &args).map(|r| r.to_string())
                } else {
                    tool(work, call)
                };
                let result = match response {
                    Ok(s) => {
                        actions += 1;
                        s
                    }
                    Err(_) => "Tool rejected or file unavailable".to_string(),
                };
                messages.push(json!({"role":"tool","tool_call_id":call["id"],"content":result}));
            }
            continue;
        }
        ensure!(choice["finish_reason"] == "stop", "incomplete completion");
        let reply = msg["content"].as_str().context("missing text")?.trim();
        ensure!(!reply.is_empty(), "empty completion");
        return Ok((reply.into(), actions));
    }
    bail!("tool limit")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn files_are_new_and_local() -> Result<()> {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir)?;
        let call = |name: &str| json!({"function":{"name":"create_file","arguments":json!({"name":name,"content":"ok"}).to_string()}});
        assert!(tool(&dir, &call("../escape")).is_err());
        tool(&dir, &call("note.txt"))?;
        assert!(tool(&dir, &call("note.txt")).is_err());
        fs::write(dir.join("note.txt"), "文".repeat(21334))?;
        let read = |offset: u64| json!({"function":{"name":"read_file","arguments":json!({"name":"note.txt","offset":offset}).to_string()}});
        assert!(tool(&dir, &read(0))?.ends_with("offset 63999]"));
        assert_eq!(tool(&dir, &read(63999))?, "文");
        assert!(tool(&dir, &read(64003)).is_err());
        fs::remove_file(dir.join("note.txt"))?;

        fs::remove_dir(dir)?;
        Ok(())
    }
}
