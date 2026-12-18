//! Keep the legacy cache and per-account cursors. Never advance on partial sync.
use super::*;
use regex::Regex;
use rusqlite::{Connection, OpenFlags, params};
use std::collections::BTreeSet;

fn exclusive(file: &Path) -> Result<fs::File> {
    let f = fs::OpenOptions::new()
        .create(true)
        .mode(0o600)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(file)?;
    ensure!(f.metadata()?.is_file(), "lock file");
    f.try_lock()?;
    Ok(f)
}

// Only work sharing the same account and cache waits for its writer.
// A failed sync never publishes freshness or advances a reader.
async fn cache_lock(dir: &Path, account: &str) -> Result<(fs::File, PathBuf)> {
    ensure!(
        !account.is_empty() && account.bytes().all(|b| b.is_ascii_digit()),
        "account"
    );
    let path = dir.join(format!(".aw-chat-{account}.lock"));
    let f = fs::OpenOptions::new()
        .create(true)
        .mode(0o600)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    ensure!(f.metadata()?.is_file(), "lock file");
    tokio::time::timeout(std::time::Duration::from_secs(80), async {
        loop {
            match f.try_lock() {
                Ok(()) => return Ok::<_, std::io::Error>(()),
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    })
    .await??;
    Ok((f, dir.join(format!(".aw-chat-{account}.synced"))))
}
async fn sync(db: &mut Connection, account: &str, token: &str) -> Result<()> {
    sync_recent(db, account, token, 50).await
}
pub(super) async fn sync_recent(
    db: &mut Connection,
    account: &str,
    token: &str,
    limit: usize,
) -> Result<()> {
    let key = std::env::var(token)?;
    let http = remote::client()?;
    let request = |path: &str| {
        http.get(format!("https://api.chatwork.com/v2/{path}"))
            .header("X-ChatWorkToken", &key)
    };
    let me = remote::fetch(request("me")).await?;
    ensure!(remote::id(&me["account_id"])? == account, "wrong account");
    let db_file = Path::new(db.path().context("cache path")?).to_owned();
    let (_writer, stamp) = cache_lock(db_file.parent().context("directory")?, account).await?;
    let stamp = if limit == 50 {
        stamp
    } else {
        stamp.with_extension(format!("synced-{limit}"))
    };
    if stamp.try_exists()? {
        ensure!(!stamp.is_symlink(), "invalid stamp");
        if stamp
            .metadata()?
            .modified()?
            .elapsed()
            .is_ok_and(|d| d.as_secs() < 45)
            && fs::read_to_string(&stamp)? == db_file.to_string_lossy()
        {
            return Ok(());
        }
    }
    let mut value = remote::fetch(request("rooms")).await?;

    let rooms = value.as_array_mut().context("rooms")?;
    rooms.sort_by_key(|r| std::cmp::Reverse(r["last_update_time"].as_i64().unwrap_or_default()));
    let mut items = vec![];
    for r in rooms.iter().take(limit) {
        let room = remote::id(&r["room_id"])?;
        let bytes = remote::bytes(request(&format!("rooms/{room}/messages?force=1"))).await?;
        if !bytes.is_empty() {
            items.push((room, serde_json::from_slice::<Value>(&bytes)?))
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    let updated = remote::chat_timestamp();
    let tx = db.transaction()?;
    for r in rooms {
        tx.execute(
            "INSERT OR REPLACE INTO rooms(room_id,name,type,updated_at) VALUES(?,?,?,?)",
            params![
                remote::id(&r["room_id"])?,
                field(r, "name")?,
                field(r, "type")?,
                updated
            ],
        )?;
    }
    tx.commit()?;
    for (room, rows) in items {
        remote::cache_messages(db, &room, &rows, "0")?;
    }
    atomic(&stamp, db_file.as_os_str().as_encoded_bytes())
}
fn select(db: &Connection, c: &Value, unanswered: bool, last: i64) -> Result<(i64, Vec<Value>)> {
    let target = remote::id(&c["account"])?;
    let exclude = c["exclude"]
        .as_array()
        .context("exclusions")?
        .iter()
        .map(remote::id)
        .collect::<Result<BTreeSet<_>>>()?;
    let rooms = Regex::new(field(c, "excluded_names")?)?;
    let links = Regex::new(r"#!rid(\d+)-")?;
    let quote = Regex::new(r"\[qtmeta[^\]]*\]\s*([^\n]+)")?;
    let tag = Regex::new(r"\[To:\d+\][^\n]*\n?")?;
    let mut excluded = BTreeSet::new();
    if unanswered && c.get("excluded_headers").is_some() {
        let file = path(c, "excluded_headers")?;
        ensure!(!file.is_symlink(), "unsafe exclusions");
        excluded.extend(
            fs::read_to_string(file)?
                .lines()
                .map(|s| s.trim().to_string()),
        );
    }
    let mut q=db.prepare("WITH recent AS (
 SELECT m.*,r.name AS room FROM messages m LEFT JOIN rooms r USING(room_id)
 WHERE CAST(m.message_id AS INTEGER)>?5 AND m.account_id!=?1 AND ((m.body LIKE ?2 AND m.body NOT LIKE '%[toall]%') OR r.type='direct')
 ORDER BY m.send_time DESC,m.rowid DESC LIMIT ?3)
 SELECT room_id,message_id,account_name,body,send_time_jst,coalesce(room,room_id) FROM recent
 WHERE NOT ?4 OR NOT EXISTS(SELECT 1 FROM messages a WHERE a.room_id=recent.room_id AND a.account_id=?1 AND a.send_time>recent.send_time)
 ORDER BY send_time DESC,CAST(message_id AS INTEGER) DESC")?;
    let mut rows = q.query(params![
        target,
        format!("%[To:{target}]%"),
        if unanswered { 200 } else { -1 },
        unanswered,
        last
    ])?;
    let mut out = Vec::new();
    let mut cursor = last;
    while let Some(row) = rows.next()? {
        let room: String = row.get(0)?;
        let mid = row.get::<_, String>(1)?.parse::<i64>()?;
        let sender: String = row.get(2)?;
        let body: String = row.get(3)?;
        let timestamp: String = row.get(4)?;
        let label: String = row.get(5)?;
        cursor = cursor.max(mid);
        if mid <= last || exclude.contains(&room) || rooms.is_match(&label) {
            continue;
        }
        if c["exclude_author"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && sender.contains(s))
        {
            continue;
        }
        if c["mirrors"] == true
            && body.contains("[dtext:task_")
            && (links.captures_iter(&body).any(|v| exclude.contains(&v[1]))
                || quote.captures(&body).is_some_and(|m| rooms.is_match(&m[1])))
        {
            continue;
        }
        if unanswered {
            if excluded.contains(&format!("{timestamp} [{label}]")) {
                continue;
            }
            // Preserve IDs produced by the legacy non-greedy header parser.
            // Check exclusions on the full room name before truncation.
            let label = label.split_once(']').map_or(label.as_str(), |p| p.0);
            let clean = tag.replace_all(body.trim(), "");
            let clean = clean.trim();
            let mut short = clean
                .replace('\n', " ")
                .chars()
                .take(120)
                .collect::<String>();
            if clean.chars().count() > 120 {
                short.push_str("...")
            }
            let text = if short.trim().is_empty() {
                String::new()
            } else {
                format!("{}\n", short.trim())
            };
            out.push(json!({"timestamp":timestamp,"room_name":label,"message_id":format!("{timestamp}_{label}"),"sender":sender,"body":text,"status":"new"}));
        } else {
            let width = if c["mirrors"] == true { 120 } else { 160 };
            let short = body
                .trim()
                .replace('\n', " ")
                .chars()
                .take(width)
                .collect::<String>();
            out.push(json!(format!("[{timestamp}] [{label}] {sender}: {short}")));
        }
    }
    Ok((cursor, out))
}
fn reconcile(old: &[Value], items: &[Value], at: &str) -> Result<(Vec<Value>, usize)> {
    let ids = |rows: &[Value]| -> Result<BTreeSet<String>> {
        rows.iter()
            .map(|x| Ok(field(x, "message_id")?.to_string()))
            .collect()
    };
    let past = ids(old)?;
    let active = ids(items)?;
    ensure!(
        active.len() == items.len() && past.len() == old.len(),
        "ambiguous legacy key"
    );
    let mut all = vec![];
    for v in items {
        if !past.contains(field(v, "message_id")?) {
            let mut item = v.clone();
            item["detected_at"] = json!(at);
            all.push(item)
        }
    }
    let new = all.len();
    for v in old {
        if active.contains(field(v, "message_id")?) {
            all.push(v.clone())
        }
    }
    Ok((all, new))
}
pub fn run(args: &[String], c: &Value) -> Result<()> {
    let apply = args == ["--apply"];
    ensure!(apply || args == ["--dry-run"], "choose apply or dry-run");
    let unanswered = match field(c, "mode")? {
        "unreplied" => true,
        "mentions" => false,
        _ => anyhow::bail!("mode"),
    };
    let file = path(c, "database")?;
    ensure!(file.is_file() && !file.is_symlink(), "cache");
    let output = path(c, if unanswered { "tagged" } else { "cursor" })?;
    ensure!(!output.is_symlink(), "state");
    let _lock = if apply {
        Some(exclusive(&output.with_extension("aw-lock"))?)
    } else {
        None
    };
    let mut db = Connection::open_with_flags(
        &file,
        if apply {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
    )?;
    let last = if unanswered {
        0
    } else {
        fs::read_to_string(&output)?.trim().parse::<i64>()?
    };
    if apply {
        remote::block(sync(
            &mut db,
            &remote::id(&c["account"])?,
            "AW_V2_CHATWORK_TOKEN",
        ))?
    }
    let (next, items) = select(&db, c, unanswered, last)?;
    if !unanswered {
        if !apply {
            println!("count={} advance={}", items.len(), next > last);
            return Ok(());
        }
        let mut sink = std::io::stdout().lock();
        writeln!(sink, "{}: {}", field(c, "label")?, items.len())?;
        for line in items {
            writeln!(sink, "{}", line.as_str().context("text")?)?
        }
        sink.flush()?;
        if next > last {
            atomic(&output, format!("{next}\n").as_bytes())?
        }
        return Ok(());
    }
    let old: Vec<Value> = serde_json::from_slice(&fs::read(&output)?)?;
    let (all, new) = reconcile(
        &old,
        &items,
        &now(c)?.format("%Y-%m-%d %H:%M:%S").to_string(),
    )?;
    if !apply {
        let saved: Vec<Value> = serde_json::from_slice(&fs::read(path(c, "current")?)?)?;
        let matching = items.iter().filter(|item| saved.contains(item)).count();
        println!("same_records={matching}/{}", saved.len());
        println!(
            "current={} previous={} new={} resolved={}",
            all.len(),
            old.len(),
            new,
            old.len() + new - all.len()
        );
        return Ok(());
    }
    atomic(&path(c, "current")?, &serde_json::to_vec_pretty(&items)?)?;
    atomic(&output, &serde_json::to_vec_pretty(&all)?)?;
    if new > 0 {
        println!("=== NEW UNREPLIED MESSAGES ===");
        for v in all.iter().take(new) {
            println!(
                "【{}】 {}\nFrom: {}\n{}\n---",
                field(v, "timestamp")?,
                field(v, "room_name")?,
                field(v, "sender")?,
                v["body"].as_str().unwrap_or_default()
            )
        }
    }
    println!(
        "=== SUMMARY ===\nTotal unreplied: {}\nNew messages: {new}",
        all.len()
    );
    Ok(())
}
#[test]
fn inbound_filters_and_tags() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE rooms(room_id TEXT,name TEXT,type TEXT);CREATE TABLE messages(room_id TEXT,message_id TEXT,account_id TEXT,account_name TEXT,body TEXT,send_time INTEGER,send_time_jst TEXT);
 INSERT INTO rooms VALUES ('1','first','group'),('2','[second] via chat','direct'),('3','reserved','group');
 INSERT INTO messages VALUES ('1','1','8','user','[To:7] hi',1,'one'),('1','2','7','self','reply',2,'two'),('2','3','8','user','question',3,'three'),('3','4','8','user','[To:7] other',4,'four'),('1','5','8','user','[To:7] [dtext:task_added] #!rid3-1',5,'five');")?;
    let c = json!({"account":"7","exclude":["3"],"excluded_names":"reserved","mirrors":true});
    let (next, mentions) = select(&db, &c, false, 0)?;
    assert_eq!((next, mentions.len()), (5, 2));
    assert!(select(&db, &c, false, next)?.1.is_empty());
    let items = select(&db, &c, true, 0)?.1;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["message_id"], "three_[second");
    let (mut first, count) = reconcile(&[], &items, "a")?;
    assert_eq!(count, 1);
    first[0]["status"] = json!("handled");
    let (second, count) = reconcile(&first, &items, "b")?;
    assert_eq!(count, 0);
    assert_eq!(second, first);
    assert!(reconcile(&second, &[], "b")?.0.is_empty());
    Ok(())
}

pub fn combined(args: &[String], c: &Value) -> Result<()> {
    let apply = args == ["--apply"];
    ensure!(apply || args == ["--dry-run"], "mode");
    collect_streams(c, apply, &mut std::io::stdout(), |owner, user, accounts| {
        remote::block(async {
            tokio::try_join!(
                sync(owner, &accounts[0], "AW_V2_CHATWORK_OWNER"),
                sync(user, &accounts[1], "AW_V2_CHATWORK_SELF")
            )?;
            Ok(())
        })?;

        Ok(())
    })
}
fn collect_streams(
    c: &Value,
    apply: bool,
    sink: &mut dyn Write,
    refresh: impl FnOnce(&mut Connection, &mut Connection, &[String]) -> Result<()>,
) -> Result<()> {
    let state = path(c, "checkpoint")?;
    ensure!(!state.is_symlink(), "checkpoint");
    let folder = state.parent().context("state directory")?;
    let _lock = if apply {
        Some(exclusive(&state.with_extension("aw-lock"))?)
    } else {
        None
    };
    let streams = c["streams"].as_array().context("streams")?;
    ensure!(streams.len() == 4, "four streams");
    let mut initial = [0i64; 4];
    for (i, s) in streams.iter().enumerate() {
        ensure!(
            s["mode"] == ["mentions", "mentions", "direct", "room"][i],
            "stream order"
        );
        let cursor = path(s, "cursor")?;
        ensure!(
            cursor != state && cursor.parent() == Some(folder) && !cursor.is_symlink(),
            "cursor"
        );
        initial[i] = fs::read_to_string(cursor)?.trim().parse()?;
        ensure!(initial[i] >= 0, "cursor");
        for k in ["heading", "label", "counter"] {
            ensure!(!field(s, k)?.contains(['\r', '\n']), "label")
        }
    }
    let accounts = streams
        .iter()
        .map(|s| remote::id(&s["account"]))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        accounts[0] != accounts[1] && accounts[2..].iter().all(|x| x == &accounts[1]),
        "identity"
    );
    let last = if state.try_exists()? {
        let v: Value = serde_json::from_slice(&fs::read(&state)?)?;
        ensure!(v["accounts"] == json!(accounts), "checkpoint identity");
        let baseline: [i64; 4] = serde_json::from_value(v["initial"].clone())?;
        let positions: [i64; 4] = serde_json::from_value(v["positions"].clone())?;
        // Independent monitors can mirror different streams at different times.
        // Never use the mirror to advance or rewind a committed position.
        ensure!(
            positions
                .iter()
                .zip(baseline)
                .zip(initial)
                .all(|((&pos, base), cursor)| base >= 0
                    && pos >= base
                    && (cursor == base || cursor == pos)),
            "inconsistent cursor snapshot"
        );
        positions
    } else {
        initial
    };
    let open = |s: &Value| -> Result<Connection> {
        let file = path(s, "database")?;
        ensure!(file.is_file() && !file.is_symlink(), "cache");
        Ok(Connection::open_with_flags(
            file,
            if apply {
                OpenFlags::SQLITE_OPEN_READ_WRITE
            } else {
                OpenFlags::SQLITE_OPEN_READ_ONLY
            },
        )?)
    };
    let mut owner = open(&streams[0])?;
    let mut user = open(&streams[1])?;
    if apply {
        refresh(&mut owner, &mut user, &accounts)?;
    }
    let mut next = last;
    let mut lines = Vec::new();
    let mut counts = [0usize; 4];
    let mut counters = vec![];
    for (i, s) in streams.iter().enumerate() {
        let items = if i < 2 {
            let (n, items) = select(if i == 0 { &owner } else { &user }, s, false, last[i])?;
            next[i] = n;
            items
                .into_iter()
                .map(|x| x.as_str().map(str::to_owned).context("text"))
                .collect::<Result<Vec<_>>>()?
        } else {
            let (n, items) = super::chat_watch::scan(s, Some(last[i]))?;
            next[i] = n.context("cursor")?;
            items
        };
        counts[i] = items.len();
        counters.push(format!("{}={}", field(s, "counter")?, items.len()));
        lines.push(format!("=== {} ===", field(s, "heading")?));
        lines.push(format!("{}: {}", field(s, "label")?, items.len()));
        lines.extend(items);
    }
    if !apply {
        println!("counts={counts:?} advance={}", next != last);
        return Ok(());
    }
    let total = counts.iter().sum::<usize>();
    for line in lines {
        writeln!(sink, "{line}")?
    }
    let detail = if total > 0 {
        format!(" ({})", counters.join(" "))
    } else {
        String::new()
    };
    writeln!(sink, "New Chatwork combined alerts: {total}{detail}")?;
    sink.flush()?;
    atomic(
        &state,
        &serde_json::to_vec(&json!({"accounts":accounts,"initial":initial,"positions":next}))?,
    )
}

#[test]
fn combined_failure_and_retry() -> Result<()> {
    struct FailWrite;
    impl Write for FailWrite {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let file = root.join("messages");
    let state = root.join("checkpoint");
    let db = Connection::open(&file)?;
    db.execute_batch("CREATE TABLE rooms(room_id TEXT,name TEXT,type TEXT);CREATE TABLE messages(room_id TEXT,message_id TEXT,account_id TEXT,account_name TEXT,body TEXT,send_time INTEGER,send_time_jst TEXT);
    INSERT INTO rooms VALUES('1','room','group');")?;
    for n in 1..=35 {
        db.execute(
            "INSERT INTO messages VALUES('1',?1,'9','sender','[To:7] example',?1,'time')",
            [n],
        )?;
    }
    let mut streams = vec![];
    for (i, mode) in ["mentions", "mentions", "direct", "room"]
        .iter()
        .enumerate()
    {
        let cursor = root.join(i.to_string());
        fs::write(&cursor, "0")?;
        streams.push(json!({"cursor":cursor,"mode":mode,"account":if i==0{"8"}else{"7"},"label":mode,"heading":mode,"counter":mode,"database":file,"databases":[file],"rooms":["1"],"exclude":[],"excluded_names":"excluded"}));
    }
    let c = json!({"streams":streams,"checkpoint":state});
    let mut out = vec![];
    assert!(collect_streams(&c, true, &mut out, |_, _, _| anyhow::bail!("partial")).is_err());
    assert!(out.is_empty() && !state.exists());
    assert!(collect_streams(&c, true, &mut FailWrite, |_, _, _| Ok(())).is_err());
    assert!(!state.exists());
    collect_streams(&c, true, &mut out, |_, _, _| Ok(()))?;
    assert!(String::from_utf8(out)?.contains("combined alerts: 105 "));
    let mut second = vec![];
    collect_streams(&c, true, &mut second, |_, _, _| Ok(()))?;
    assert!(String::from_utf8(second)?.ends_with("combined alerts: 0\n"));
    let saved = fs::read(&state)?;
    let snapshot: Value = serde_json::from_slice(&saved)?;
    fs::write(root.join("1"), "1")?;
    assert!(collect_streams(&c, true, &mut vec![], |_, _, _| Ok(())).is_err());
    fs::write(root.join("1"), snapshot["positions"][1].to_string())?;
    let mut single = vec![];
    collect_streams(&c, true, &mut single, |_, _, _| Ok(()))?;
    assert!(String::from_utf8(single)?.ends_with("combined alerts: 0\n"));
    assert_eq!(audit::load(&state)?["positions"], snapshot["positions"]);
    fs::write(&state, &saved)?;
    for (i, pos) in snapshot["positions"].as_array().unwrap().iter().enumerate() {
        fs::write(root.join(i.to_string()), pos.to_string())?;
    }
    let mut swapped = c.clone();
    swapped["streams"][0]["account"] = json!("99");
    assert!(collect_streams(&swapped, true, &mut vec![], |_, _, _| Ok(())).is_err());
    assert_eq!(fs::read(&state)?, saved);
    let mut replay = vec![];
    collect_streams(&c, true, &mut replay, |_, _, _| Ok(()))?;
    assert!(String::from_utf8(replay)?.ends_with("combined alerts: 0\n"));
    let after: Value = serde_json::from_slice(&fs::read(&state)?)?;
    assert_eq!(after["positions"], snapshot["positions"]);
    assert_eq!(after["initial"], after["positions"]);
    fs::write(root.join("1"), "9223372036854775807")?;
    assert!(collect_streams(&c, true, &mut vec![], |_, _, _| Ok(())).is_err());
    Ok(())
}

#[tokio::test]
async fn shared_cache_lock_is_account_scoped() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (a, stamp) = cache_lock(dir.path(), "1").await?;
    let (_other, b) = cache_lock(dir.path(), "2").await?;
    assert_ne!(stamp, b);
    assert!(!stamp.exists());
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(10),
            cache_lock(dir.path(), "1")
        )
        .await
        .is_err()
    );
    drop(a);
    let _again = cache_lock(dir.path(), "1").await?;
    assert!(cache_lock(dir.path(), "../a").await.is_err());
    Ok(())
}
