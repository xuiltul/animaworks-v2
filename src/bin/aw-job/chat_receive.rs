//! Keep the legacy cache and per-account cursors. Never advance on partial sync.
use super::*;
use regex::Regex;
use rusqlite::{Connection, OpenFlags, params};
use std::collections::BTreeSet;

async fn sync(db: &mut Connection, account: &str) -> Result<()> {
    let key = std::env::var("AW_V2_CHATWORK_TOKEN")?;
    let http = remote::client()?;
    let request = |path: &str| {
        http.get(format!("https://api.chatwork.com/v2/{path}"))
            .header("X-ChatWorkToken", &key)
    };
    let me = remote::fetch(request("me")).await?;
    ensure!(remote::id(&me["account_id"])? == account, "wrong account");
    let mut value = remote::fetch(request("rooms")).await?;
    let rooms = value.as_array_mut().context("rooms")?;
    rooms.sort_by_key(|r| std::cmp::Reverse(r["last_update_time"].as_i64().unwrap_or_default()));
    let mut items = vec![];
    for r in rooms.iter().take(50) {
        let room = remote::id(&r["room_id"])?;
        let bytes = remote::bytes(request(&format!("rooms/{room}/messages?force=1"))).await?;
        if !bytes.is_empty() {
            items.push((room, serde_json::from_slice::<Value>(&bytes)?))
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    let tx = db.transaction()?;
    for r in rooms {
        tx.execute("INSERT OR REPLACE INTO rooms(room_id,name,type,updated_at) VALUES(?,?,?,datetime('now'))",params![remote::id(&r["room_id"])?,field(r,"name")?,field(r,"type")?])?;
    }
    tx.commit()?;
    for (room, rows) in items {
        remote::cache_messages(db, &room, &rows, "0")?;
        db.execute(
            "INSERT OR REPLACE INTO sync_state(room_id,last_synced) VALUES(?,datetime('now'))",
            [room],
        )?;
    }
    Ok(())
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
 WHERE m.account_id!=?1 AND ((m.body LIKE ?2 AND m.body NOT LIKE '%[toall]%') OR r.type='direct')
 ORDER BY m.send_time DESC,m.rowid DESC LIMIT ?3)
 SELECT room_id,message_id,account_name,body,send_time_jst,coalesce(room,room_id) FROM recent
 WHERE NOT ?4 OR NOT EXISTS(SELECT 1 FROM messages a WHERE a.room_id=recent.room_id AND a.account_id=?1 AND a.send_time>recent.send_time)
 ORDER BY send_time DESC,CAST(message_id AS INTEGER) DESC")?;
    let mut rows = q.query(params![
        target,
        format!("%[To:{target}]%"),
        if unanswered { 200 } else { 30 },
        unanswered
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
    let lock = fs::File::open(output.parent().context("directory")?)?;
    lock.try_lock()?;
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
        remote::block(sync(&mut db, &remote::id(&c["account"])?))?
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
