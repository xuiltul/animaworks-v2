// The owner registry is the only shared critical section. No message bodies leave this tool.
use super::remote::{block, cache_messages, id};
use super::*;
use rusqlite::{Connection, OpenFlags};
use std::collections::{BTreeSet, HashMap};

struct Row {
    room: String,
    mid: String,
    ts: i64,
}
impl Row {
    fn key(&self) -> String {
        format!("own-{}-{}", self.room, self.mid)
    }
}
async fn sync(db: &mut Connection, selected: &BTreeSet<String>, account: &str) -> Result<()> {
    if selected.is_empty() {
        return chat_receive::sync_recent(db, account, "AW_V2_CHATWORK_TOKEN", 30).await;
    }
    let http = remote::verified_chat(account).await?;
    let mut items = vec![];
    for room in selected {
        items.push((room, remote::room_messages(&http, room).await?));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    for (room, rows) in items {
        cache_messages(db, room, &rows, "0")?;
    }
    Ok(())
}
fn set(cfg: &Value, key: &str) -> Result<BTreeSet<String>> {
    cfg[key]
        .as_array()
        .context("invalid ID list")?
        .iter()
        .map(id)
        .collect()
}
fn select(db: &Connection, mode: &str, cfg: &Value, now: i64) -> Result<Vec<Row>> {
    let posts = mode == "posts";
    let exclude = set(cfg, "exclude")?;
    let rooms = set(cfg, "rooms")?;
    let people = set(cfg, "accounts")?;
    ensure!(!people.is_empty(), "account filter required");
    let mut stmt=db.prepare("SELECT room_id,message_id,account_id,body,send_time FROM messages WHERE send_time>=? ORDER BY send_time DESC, rowid DESC")?;
    let mut result = vec![];
    let mut last = HashMap::new();
    let mut rows = stmt.query([if posts { now - 86400 } else { 0 }])?;
    while let Some(r) = rows.next()? {
        let room = r.get::<_, String>(0)?;
        if exclude.contains(&room) || !rooms.is_empty() && !rooms.contains(&room) {
            continue;
        }
        let ts = r.get::<_, i64>(4)?;
        if posts {
            if people.contains(&r.get::<_, String>(2)?) {
                last.entry(room).or_insert(ts);
                continue;
            }
            if last.get(&room).is_some_and(|t| *t > ts) {
                continue;
            }
        } else {
            let body = r.get::<_, Option<String>>(3)?.unwrap_or_default();
            if !people
                .iter()
                .any(|n| body.contains(&format!("To:{n}")) || body.contains(&format!("aid={n}")))
            {
                continue;
            }
        }
        let mid = r.get::<_, String>(1)?;
        id(&json!(mid))?;
        id(&json!(room))?;
        result.push(Row { room, mid, ts });
        if !posts && result.len() == 200 {
            break;
        }
    }
    result.reverse();
    Ok(result)
}
fn register(
    state: &Path,
    rows: &[Row],
    time: DateTime<FixedOffset>,
    mode: &str,
) -> Result<Vec<String>> {
    let claims = state.join("send_claims");
    fs::create_dir_all(&claims)?;
    ensure!(!claims.is_symlink(), "invalid claims directory");
    let registry = state.join("known_mention_ids_unified.json");
    let lock = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(registry.with_extension("lock"))?;
    lock.lock()?;
    ensure!(!registry.is_symlink(), "invalid registry");
    let mut known: BTreeSet<String> = if registry.try_exists()? {
        serde_json::from_reader(fs::File::open(&registry)?)?
    } else {
        BTreeSet::new()
    };
    let mut owned = BTreeSet::new();
    let mut output = vec![];
    let mut changed = false;
    for row in rows {
        if !known.insert(format!("{}-{}", row.room, row.mid)) {
            continue;
        }
        changed = true;
        let key = row.key();
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(claims.join(format!("{key}.json")))
        {
            Ok(mut f) => {
                let value = json!({"key":key,"kind":"send_message","status":"claimed","note":format!("tracker {mode}"),"claimed_at":time.format("%FT%T%z").to_string(),"claimed_epoch":time.timestamp(),"pid":std::process::id().to_string()});
                serde_json::to_writer(&mut f, &value)?;
                f.sync_all()?;
                owned.insert(key.clone());
                output.push(format!(
                    "NEW {} room_id={} mid={}\nCLAIM: {key} CLAIMED",
                    if mode == "posts" {
                        "ROOM POST"
                    } else {
                        "MENTION"
                    },
                    row.room,
                    row.mid
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    if changed {
        atomic(&registry, &serde_json::to_vec(&known)?)?
    }
    drop(lock);
    if mode == "posts" {
        let dir = claims.join("open_alerted");
        let mut current = fs::read_to_string(state.join("current_state.md")).unwrap_or_default();
        if let Some(f) = fs::read_dir(state)?
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("current-state-detail-") && n.ends_with(".md"))
            })
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        {
            current.push_str(&fs::read_to_string(f.path()).unwrap_or_default());
        }
        for row in rows {
            let key = row.key();
            let age = (time.timestamp() - row.ts) / 60;
            if owned.contains(&key) || age < 25 {
                continue;
            }
            let c = claims.join(format!("{key}.json"));
            ensure!(!c.is_symlink(), "invalid claim");
            let claim = fs::read(c)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .unwrap_or(Value::Null);
            if claim["status"] == "sent" {
                continue;
            }
            if age >= 45 {
                output.push(format!("OVERDUE {age}min {key}"));
                continue;
            }
            if claim["status"] != "claimed" || current.contains(&row.mid) {
                continue;
            }
            fs::create_dir_all(&dir)?;
            ensure!(!dir.is_symlink(), "invalid alert directory");
            match fs::File::create_new(dir.join(&key)) {
                Ok(_) => output.push(format!("OPEN_CLAIM {age}min {key}")),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    if output.is_empty() {
        output.push("NEW_MENTIONS: 0".into())
    }
    Ok(output)
}
pub fn run(_: &[String], cfg: &Value) -> Result<()> {
    let mode = field(cfg, "mode")?;
    ensure!(matches!(mode, "mentions" | "posts"), "unknown tracker mode");
    let file = path(cfg, "database")?;
    let offline = cfg["offline"] == true;
    // After a reboot empties /tmp, rebuild the cache instead of failing.
    if !offline {
        let account = remote::cache_account(cfg)?;
        let cache = block(chat_receive::ensure_cache(
            &file,
            &account,
            "AW_V2_CHATWORK_TOKEN",
        ))?;
        if cache == chat_receive::Cache::Busy {
            println!("{}", chat_receive::CACHE_BUSY);
            return Ok(());
        }
    }
    ensure!(file.is_file() && !file.is_symlink(), "cache missing");
    let state = path(cfg, "state")?;
    let mut db = Connection::open_with_flags(
        file,
        if offline {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        },
    )?;
    if !offline {
        let account = remote::cache_account(cfg)?;
        ensure!(
            set(cfg, "accounts")?.contains(&account),
            "untracked account"
        );
        block(sync(&mut db, &set(cfg, "rooms")?, &account))?
    }
    let time = now(cfg)?;
    let rows = select(&db, mode, cfg, time.timestamp())?;
    for line in register(&state, &rows, time, mode)? {
        println!("{line}")
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn simultaneous_trackers_claim_once() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut handles = vec![];
        for _ in 0..8 {
            let path = tmp.path().to_owned();
            handles.push(std::thread::spawn(move || {
                register(
                    &path,
                    &[Row {
                        room: "1".into(),
                        mid: "2".into(),
                        ts: 0,
                    }],
                    Utc::now().with_timezone(&jst()),
                    "mentions",
                )
                .unwrap()[0]
                    .starts_with("NEW MENTION")
            }));
        }
        assert_eq!(
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|v| *v)
                .count(),
            1
        );
        Ok(())
    }
    #[test]
    fn filters_and_reminders() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE messages(room_id TEXT,message_id TEXT,account_id TEXT,body TEXT,send_time INTEGER);INSERT INTO messages VALUES('1','1','2','To:1',0),('1','2','1','reply',10),('1','3','2','other',20);")?;
        let cfg = json!({"accounts":["1"],"exclude":[],"rooms":[]});
        assert_eq!(select(&db, "mentions", &cfg, 100)?[0].mid, "1");
        let rows = select(&db, "posts", &cfg, 100)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].mid, "3");
        let d = tempfile::tempdir()?;
        let run = |n| {
            register(
                d.path(),
                &rows,
                DateTime::from_timestamp(n, 0)
                    .unwrap()
                    .with_timezone(&jst()),
                "posts",
            )
        };
        assert!(run(60)?[0].starts_with("NEW ROOM POST"));
        assert!(run(1700)?[0].starts_with("OPEN_CLAIM"));
        assert_eq!(run(1800)?[0], "NEW_MENTIONS: 0");
        assert!(run(3000)?[0].starts_with("OVERDUE"));
        Ok(())
    }
    #[test]
    fn rebuilt_cache_does_not_report_known_messages_again() -> Result<()> {
        // A cache rebuilt after a reboot holds the latest messages again. The registry in
        // `state` (outside /tmp) still knows the old ones, so only the unseen one is new.
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE messages(room_id TEXT,message_id TEXT,account_id TEXT,body TEXT,send_time INTEGER);INSERT INTO messages VALUES('1','10','2','To:1 old',5),('1','11','2','To:1 new',6);")?;
        let cfg = json!({"accounts":["1"],"exclude":[],"rooms":[]});
        let rows = select(&db, "mentions", &cfg, 100)?;
        let d = tempfile::tempdir()?;
        let registry = d.path().join("known_mention_ids_unified.json");
        fs::write(&registry, r#"["1-10"]"#)?;
        let time = DateTime::from_timestamp(100, 0)
            .unwrap()
            .with_timezone(&jst());
        let text = register(d.path(), &rows, time, "mentions")?.join("\n");
        assert!(text.contains("mid=11"), "{text}");
        assert!(!text.contains("mid=10"), "{text}");
        let known: BTreeSet<String> = serde_json::from_slice(&fs::read(&registry)?)?;
        assert!(known.contains("1-10") && known.contains("1-11"));
        Ok(())
    }
}
