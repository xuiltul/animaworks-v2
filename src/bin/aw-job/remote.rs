use super::*;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::{process::Stdio, time::Duration};
use tokio::process::Command;

pub(super) fn block<T>(task: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(task)
}
pub(super) async fn call(mut cmd: Command) -> Result<Value> {
    cmd.env_remove("AW_V2_RELEASE_SECRET");
    let out = tokio::time::timeout(
        Duration::from_secs(120),
        cmd.stdin(Stdio::null()).kill_on_drop(true).output(),
    )
    .await??;
    ensure!(out.status.success(), "provider command failed");
    Ok(serde_json::from_slice(&out.stdout)?)
}
pub(super) fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?)
}
pub(super) async fn fetch(req: reqwest::RequestBuilder) -> Result<Value> {
    Ok(serde_json::from_slice(&bytes(req).await?)?)
}
pub(super) async fn bytes(req: reqwest::RequestBuilder) -> Result<Vec<u8>> {
    let response = req
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("connection failed"))?;
    ensure!(
        response.status().is_success(),
        "provider HTTP {}",
        response.status().as_u16()
    );
    body(response).await
}
pub(super) async fn body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let mut body = vec![];
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("read failed"))?
    {
        ensure!(body.len() + chunk.len() <= 16 << 20, "response too large");
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
pub(super) fn fixture(cfg: &Value) -> Result<Option<Value>> {
    if cfg.get("fixture").is_none() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&fs::read(path(
        cfg, "fixture",
    )?)?)?))
}
pub fn comments(_: &[String], cfg: &Value) -> Result<()> {
    let cursor = fs::read_to_string(path(cfg, "cursor")?)?;
    let since = cursor
        .split_once("last_processed_comment_at:")
        .and_then(|x| x.1.split_whitespace().next())
        .context("cursor missing")?;
    parse_time(since)?;
    let repo = field(cfg, "repository")?;
    ensure!(
        regex::Regex::new(r"^[\w.-]+/[\w.-]+$")?.is_match(repo),
        "invalid repository"
    );
    let pages = if let Some(v) = fixture(cfg)? {
        v
    } else {
        let mut cmd = Command::new("gh");
        cmd.args([
            "api",
            "--paginate",
            "--slurp",
            &format!("repos/{repo}/issues/comments?since={since}&per_page=100"),
        ]);
        block(call(cmd))?
    };
    let author = field(cfg, "author")?;
    let phrase = field(cfg, "phrase")?;
    let prefix = field(cfg, "prefix")?;
    let mut rows = vec![];
    for page in pages.as_array().context("missing pages")? {
        for row in page.as_array().context("missing comments")? {
            if row["user"]["login"] == author
                && field(row, "updated_at")? > since
                && row["body"].as_str().unwrap_or("").contains(phrase)
            {
                rows.push((field(row, "created_at")?, field(row, "html_url")?))
            }
        }
    }
    rows.sort_by_key(|r| r.0);
    if rows.is_empty() {
        println!("{prefix}_NONE")
    }
    for (ts, url) in rows {
        println!("{prefix}_NEW {url} {ts}")
    }
    Ok(())
}

fn sheet_result(data: &Value, state: &Path) -> Result<String> {
    let values = data["values"].as_array().context("missing values")?;
    let projection = json!({"range":field(data,"range")?,"values":values});
    let hash = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec_pretty(&projection)?)
    );
    let hash = &hash[..16];
    let rows = values.len();
    let old = if state.try_exists()? {
        fs::read_to_string(state)?
    } else {
        String::new()
    };
    let old = old.trim();
    ensure!(
        old.is_empty() || old.len() == 16 && old.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid sheet state"
    );
    if hash == old {
        return Ok(format!(
            "CONTRACT_SHEET: unchanged (hash={hash} rows={rows})"
        ));
    }
    atomic(state, format!("{hash}\n").as_bytes())?;
    let prev = if old.is_empty() { "none" } else { old };
    Ok(format!(
        "CONTRACT_SHEET: changed (hash={prev}->{hash} rows={rows})"
    ))
}
pub fn sheet(_: &[String], cfg: &Value) -> Result<()> {
    let mut data = if let Some(v) = fixture(cfg)? {
        v
    } else {
        let mut url = reqwest::Url::parse("https://sheets.googleapis.com/v4/spreadsheets/")?;
        url.path_segments_mut().unwrap().pop_if_empty().extend([
            field(cfg, "sheet")?,
            "values",
            field(cfg, "range")?,
        ]);
        let key = block(google::token("AW_V2_SHEETS_TOKEN"))?;
        block(fetch(client()?.get(url).bearer_auth(key)))?
    };
    if data.is_object() && data.get("values").is_none() {
        data["values"] = json!([])
    }
    println!("{}", sheet_result(&data, &path(cfg, "state")?)?);
    Ok(())
}
pub(super) fn id(value: &Value) -> Result<String> {
    let raw = if let Some(s) = value.as_str() {
        s.to_string()
    } else {
        value.as_u64().context("expected numeric id")?.to_string()
    };
    raw.parse::<i64>()?;
    ensure!(
        raw.bytes().all(|b| b.is_ascii_digit()),
        "expected numeric id"
    );
    Ok(raw)
}
pub(super) fn chat_timestamp() -> String {
    Utc::now()
        .with_timezone(&jst())
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}
pub(super) fn cache_messages(
    db: &mut Connection,
    room: &str,
    rows: &Value,
    last: &str,
) -> Result<u64> {
    let tx = db.transaction()?;
    for row in rows.as_array().context("invalid messages")? {
        let ts = row["send_time"].as_i64().context("missing time")?;
        let date = DateTime::from_timestamp(ts, 0)
            .context("invalid time")?
            .with_timezone(&jst());
        tx.execute("INSERT OR REPLACE INTO messages(room_id,message_id,account_id,account_name,body,send_time,send_time_jst) VALUES (?,?,?,?,?,?,?)",params![room,id(&row["message_id"])?,id(&row["account"]["account_id"])?,row["account"]["name"].as_str().unwrap_or(""),row["body"].as_str().context("missing body")?,ts,date.format("%Y-%m-%d %H:%M:%S").to_string()])?;
    }
    if tx.table_exists(None, "sync_state")? {
        tx.execute(
            "INSERT OR REPLACE INTO sync_state(room_id,last_synced) VALUES(?,?)",
            params![room, chat_timestamp()],
        )?;
    }
    let total=tx.query_row("SELECT count(*) FROM messages WHERE room_id=? AND CAST(message_id AS INTEGER)>CAST(? AS INTEGER)",[room,last],|r|r.get(0))?;
    tx.commit()?;
    Ok(total)
}
pub(super) fn cache_account(cfg: &Value) -> Result<String> {
    let account = id(&cfg["account"])?;
    let file = path(cfg, "database")?;
    let dir = file.parent().context("cache directory")?;
    ensure!(
        !dir.is_symlink() && dir.file_name().and_then(|s| s.to_str()) == Some(account.as_str()),
        "wrong cache owner"
    );
    Ok(account)
}
pub(super) async fn verified_chat(account: &str) -> Result<(reqwest::Client, String)> {
    let key = std::env::var("AW_V2_CHATWORK_TOKEN").context("Chatwork authentication missing")?;
    let http = client()?;
    let me = fetch(
        http.get("https://api.chatwork.com/v2/me")
            .header("X-ChatWorkToken", &key),
    )
    .await?;
    ensure!(id(&me["account_id"])? == account, "wrong account");
    Ok((http, key))
}
pub(super) async fn room_messages(
    (http, key): &(reqwest::Client, String),
    room: &str,
) -> Result<Value> {
    let data = bytes(
        http.get(format!(
            "https://api.chatwork.com/v2/rooms/{room}/messages?force=1"
        ))
        .header("X-ChatWorkToken", key),
    )
    .await?;
    if data.is_empty() {
        return Ok(json!([]));
    }
    Ok(serde_json::from_slice(&data)?)
}
#[test]
fn account_must_match_cache_directory() -> Result<()> {
    let mut cfg = json!({"database":"/test/42/messages.db","account":"42"});
    assert_eq!(cache_account(&cfg)?, "42");
    cfg["account"] = json!("43");
    assert!(cache_account(&cfg).is_err());
    Ok(())
}
pub fn newer(_: &[String], cfg: &Value) -> Result<()> {
    let room = id(&cfg["room"])?;
    let last = id(
        &serde_json::from_slice::<Value>(&fs::read(path(cfg, "cursor")?)?)?["last_processed_message_id"],
    )?;
    let file = path(cfg, "database")?;
    let fixture = fixture(cfg)?;
    // After a reboot empties /tmp, rebuild the cache instead of failing.
    if fixture.is_none() {
        let account = cache_account(cfg)?;
        let cache = block(super::chat_receive::ensure_cache(
            &file,
            &account,
            "AW_V2_CHATWORK_TOKEN",
        ))?;
        if cache == super::chat_receive::Cache::Busy {
            println!("{}", super::chat_receive::CACHE_BUSY);
            return Ok(());
        }
    }
    ensure!(file.is_file() && !file.is_symlink(), "cache missing");
    let rows = if let Some(v) = fixture {
        v
    } else {
        let account = cache_account(cfg)?;
        block(async { room_messages(&verified_chat(&account).await?, &room).await })?
    };
    let mut db = Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let n = cache_messages(&mut db, &room, &rows, &last)?;
    println!("EDU_NEWER: {n} (cursor={last})");
    Ok(())
}

fn summarize(data: &Value, win: &str) -> Result<String> {
    let mut failed = vec![];
    let mut composed = 0;
    let ts = regex::Regex::new(r"\[(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2})\]")?;
    let team = regex::Regex::new(r#""team_id"\s*:\s*(\d+)"#)?;
    let reason = regex::Regex::new(r#""reason"\s*:\s*"([A-Za-z0-9_:.\-]{1,80})""#)?;
    for row in data["events"].as_array().context("missing events")? {
        let msg = field(row, "message")?;
        if msg.contains("karte transfer flow: composed") {
            composed += 1
        }
        if msg.contains("karte transfer flow: failed") {
            let extract = |pattern: &regex::Regex| {
                pattern
                    .captures(msg)
                    .and_then(|c| c.get(1))
                    .map_or("?", |m| m.as_str())
            };
            failed.push(format!(
                "  {} team={} reason={}",
                extract(&ts),
                extract(&team),
                extract(&reason)
            ))
        }
    }
    let kind = if failed.is_empty() { "OK" } else { "ALERT" };
    let mut out = vec![format!(
        "KARTE_COMPOSE_{kind} window={win} composed={composed} failed={}",
        failed.len()
    )];
    out.extend(failed.into_iter().take(80));
    Ok(out.join("\n"))
}
pub fn compose(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    if compose_window(cfg).is_err() {
        println!("KARTE_COMPOSE_ERROR window=- rc=read");
        anyhow::bail!("compose check incomplete");
    }
    Ok(())
}
fn compose_window(cfg: &Value) -> Result<()> {
    let cursor = path(cfg, "cursor")?;
    let now = now(cfg)?;
    let end = now.timestamp();
    let start = if cursor.try_exists()? {
        let value = fs::read_to_string(&cursor)?;
        if value.trim().is_empty() {
            end - 1800
        } else {
            value.trim().parse::<i64>()?
        }
    } else {
        end - 1800
    }
    .clamp(end - 7200, end - 600);
    let win = format!(
        "{}-{}",
        DateTime::from_timestamp(start, 0)
            .context("time")?
            .with_timezone(&jst())
            .format("%m-%d %H:%M"),
        now.format("%H:%M")
    );
    let data = if let Some(v) = fixture(cfg)? {
        v
    } else {
        ensure!(cfg.get("as_of").is_none(), "live clock required");
        block(cloud::aws(
            cfg,
            &[
                "logs",
                "filter-log-events",
                "--log-group-name",
                field(cfg, "log_group")?,
                "--filter-pattern",
                "\"karte transfer flow\"",
                "--start-time",
                &(start * 1000).to_string(),
                "--end-time",
                &(end * 1000).to_string(),
            ],
        ))?
    };
    let summary = summarize(&data, &win)?;
    atomic(&cursor, format!("{end}\n").as_bytes())?;
    ensure!(
        fs::read_to_string(&cursor)? == format!("{end}\n"),
        "cursor verification failed"
    );
    println!("{summary}");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compose_cursor_advances_only_on_valid_observation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cursor = tmp.path().join("cursor");
        let source = tmp.path().join("source");
        let cfg = json!({"cursor":cursor,"fixture":source,"as_of":"2026-01-01T12:00:00+09:00"});
        fs::write(&cursor, "1")?;
        fs::write(&source, b"{}")?;
        assert!(compose_window(&cfg).is_err());
        assert_eq!(fs::read_to_string(&cursor)?, "1");
        fs::write(&source, br#"{"events":[]}"#)?;
        compose_window(&cfg)?;
        assert_eq!(
            fs::read_to_string(&cursor)?.trim(),
            now(&cfg)?.timestamp().to_string()
        );
        Ok(())
    }
    #[test]
    fn no_cell_content() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("hash");
        let v = json!({"range":"A1","values":[["synthetic"]]});
        assert!(sheet_result(&v, &p)?.contains("changed (hash=none"));
        assert!(sheet_result(&v, &p)?.contains("unchanged"));
        assert!(!fs::read_to_string(&p)?.contains("synthetic"));
        Ok(())
    }
    #[test]
    fn rollback_on_invalid_cache_row() -> Result<()> {
        let mut c = Connection::open_in_memory()?;
        c.execute_batch("CREATE TABLE messages(room_id TEXT,message_id TEXT,account_id TEXT,account_name TEXT,body TEXT,send_time INTEGER,send_time_jst TEXT,PRIMARY KEY(room_id,message_id))")?;
        let row = json!({"message_id":"21","account":{"account_id":1},"send_time":1,"body":"test"});
        c.execute_batch("CREATE TABLE sync_state(room_id TEXT PRIMARY KEY,last_synced TEXT)")?;
        assert!(cache_messages(&mut c, "1", &json!([row, {}]), "20").is_err());
        assert_eq!(
            c.query_row("SELECT count(*) FROM sync_state", [], |r| r
                .get::<_, u64>(0))?,
            0
        );
        assert_eq!(cache_messages(&mut c, "1", &json!([]), "20")?, 0);
        let stamp = c.query_row("SELECT last_synced FROM sync_state", [], |r| {
            r.get::<_, String>(0)
        })?;
        assert_eq!(DateTime::parse_from_rfc3339(&stamp)?.offset(), &jst());
        assert_eq!(cache_messages(&mut c, "1", &json!([row, row]), "20")?, 1);
        Ok(())
    }
    #[test]
    fn log_minimization() -> Result<()> {
        let v = json!({"events":[{"message":"karte transfer flow: failed extra \"reason\":\"timeout\""},{"message":"karte transfer flow: composed"}]});
        let s = summarize(&v, "window")?;
        assert!(
            s.contains("composed=1 failed=1")
                && s.contains("reason=timeout")
                && !s.contains("extra")
        );
        Ok(())
    }
}

fn issuer(domain: &str) -> Result<reqwest::Url> {
    ensure!(
        !domain.is_empty()
            && domain.split('.').count() >= 2
            && domain.split('.').all(|part| !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
        "invalid OAuth host"
    );
    Ok(reqwest::Url::parse(&format!(
        "https://{domain}/oauth2/token"
    ))?)
}
pub(super) async fn edge_headers(
    legacy: &str,
) -> Result<std::collections::BTreeMap<String, String>> {
    if std::env::var_os("AW_V2_EDGE_HOST").is_none() {
        if legacy.is_empty() {
            return Ok(Default::default());
        }
        return Ok(serde_json::from_str(&std::env::var(legacy)?)?);
    }
    let url = issuer(&std::env::var("AW_V2_EDGE_HOST")?)?;
    let response = fetch(
        client()?
            .post(url)
            .basic_auth(
                std::env::var("AW_V2_EDGE_CLIENT")?,
                Some(std::env::var("AW_V2_EDGE_SECRET")?),
            )
            .form(&[
                ("grant_type", "client_credentials"),
                ("scope", "api/db:read"),
            ]),
    )
    .await?;
    let value = field(&response, "access_token")?;
    Ok(std::collections::BTreeMap::from([(
        "X-FS-Authorization".into(),
        format!("Bearer {value}"),
    )]))
}
#[test]
fn issuer_is_a_host_only() {
    assert!(issuer("oauth.example.org").is_ok());
    for bad in [
        "user@localhost",
        "host.example/redirect",
        "host.example:8000",
        "host.example?param",
        "",
    ] {
        assert!(issuer(bad).is_err())
    }
}
