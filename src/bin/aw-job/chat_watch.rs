// Read already synchronized caches. Each filter owns its cursor.
use super::*;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeMap;

struct Message {
    room: String,
    at: String,
    sender: String,
    author: String,
    body: String,
}

pub(super) fn scan(c: &Value, last: Option<i64>) -> Result<(Option<i64>, Vec<String>)> {
    let direct = match field(c, "mode")? {
        "direct" => true,
        "room" => false,
        _ => anyhow::bail!("unsupported filter"),
    };
    let target = remote::id(&c["account"])?;
    let rooms = c["rooms"]
        .as_array()
        .context("rooms")?
        .iter()
        .map(remote::id)
        .collect::<Result<Vec<_>>>()?;
    ensure!(!rooms.is_empty(), "empty room filter");
    let sources = c["databases"].as_array().context("databases")?;
    ensure!(!sources.is_empty(), "no cache");
    let mut seen = BTreeMap::new();
    for src in sources {
        let file = Path::new(src.as_str().context("database path")?);
        ensure!(
            file.is_absolute() && file.is_file() && !file.is_symlink(),
            "invalid cache"
        );
        let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut q=db.prepare("SELECT CAST(message_id AS INTEGER),send_time_jst,CAST(account_id AS TEXT),account_name,body FROM messages WHERE room_id=? AND CAST(message_id AS INTEGER)>?")?;
        for room in &rooms {
            let mut rows = q.query(rusqlite::params![room, last.unwrap_or_default()])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let body = row.get::<_, Option<String>>(4)?.unwrap_or_default();
                if direct {
                    let text = body.to_ascii_lowercase();
                    if !text.contains(&format!("[to:{target}]"))
                        && !text
                            .match_indices(&format!("rp aid={target}"))
                            .any(|(i, m)| {
                                !text[i + m.len()..].starts_with(|x: char| x.is_ascii_digit())
                            })
                    {
                        continue;
                    }
                }
                seen.insert(
                    id,
                    Message {
                        room: room.clone(),
                        at: row.get(1)?,
                        sender: row.get(2)?,
                        author: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        body,
                    },
                );
            }
        }
    }
    let mut next = last;
    let mut output = vec![];
    for (id, m) in seen {
        if direct
            && (m.sender == target
                || c["exclude_author"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && m.author.contains(s)))
        {
            continue;
        }
        next = Some(id);
        if !direct && (last.is_none() || m.sender == target || m.body.trim() == "[deleted]") {
            continue;
        }
        let short = m
            .body
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(500)
            .collect::<String>();
        let suffix = if direct {
            String::new()
        } else {
            format!("(aid={})", m.sender)
        };
        output.push(format!(
            "[{}] room_id={} {}{} message_id={id}: {short}",
            m.at, m.room, m.author, suffix
        ));
    }
    Ok((next, output))
}

pub fn run(args: &[String], c: &Value) -> Result<()> {
    let apply = args == ["--apply"];
    ensure!(
        apply || args.is_empty() || args == ["--dry-run"],
        "invalid arguments"
    );
    let cursor = path(c, "cursor")?;
    let lock = fs::File::open(cursor.parent().context("cursor directory")?)?;
    lock.try_lock()?;
    ensure!(!cursor.is_symlink(), "invalid cursor");
    let last = if cursor.try_exists()? {
        let n = fs::read_to_string(&cursor)?.trim().parse::<i64>()?;
        ensure!(n >= 0, "invalid cursor");
        Some(n)
    } else {
        None
    };
    let (next, output) = scan(c, last)?;
    if !apply {
        println!("count={} advance={}", output.len(), last != next);
        return Ok(());
    }
    let label = field(c, "label")?;
    ensure!(!label.contains(['\r', '\n']), "invalid label");
    let mut sink = std::io::stdout().lock();
    writeln!(sink, "{label}: {}", output.len())?;
    for line in output {
        writeln!(sink, "{line}")?
    }
    sink.flush()?;
    if last != next {
        atomic(&cursor, format!("{}\n", next.context("next")?).as_bytes())?
    }
    Ok(())
}

#[test]
fn deduplicate_and_filter_across_accounts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("cache");
    Connection::open(&db)?.execute_batch("CREATE TABLE messages(message_id TEXT,send_time_jst TEXT,room_id TEXT,account_id TEXT,account_name TEXT,body TEXT);
    INSERT INTO messages VALUES ('9','t','1','8','other','[To:7] ok'),('10','t','1','8','other','rp aid=71'),('11','t','1','8','other','[deleted]'),('12','t','1','7','own','[To:7]'),('13','t','2','8','other','[To:7]');")?;
    let mut c = json!({"mode":"room","account":"7","rooms":["1"],"databases":[db,db]});
    assert_eq!(scan(&c, None)?, (Some(12), vec![]));
    assert_eq!(scan(&c, Some(8))?.1.len(), 2);
    c["mode"] = json!("direct");
    let (n, msg) = scan(&c, None)?;
    assert_eq!(n, Some(9));
    assert_eq!(msg.len(), 1);
    assert!(scan(&c, n)?.1.is_empty());
    c["databases"][1] = json!(dir.path().join("missing"));
    assert!(scan(&c, n).is_err());
    Ok(())
}
