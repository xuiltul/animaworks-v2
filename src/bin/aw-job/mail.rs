use super::*;
use base64::{
    Engine,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use remote::fetch;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

fn header<'a>(msg: &'a Value, key: &str) -> Option<&'a str> {
    msg["payload"]["headers"]
        .as_array()?
        .iter()
        .rev()
        .find(|h| {
            h["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(key))
        })?["value"]
        .as_str()
        .filter(|v| !v.is_empty())
}
fn body(v: &Value, html: bool, depth: usize) -> Result<Option<String>> {
    ensure!(depth < 32, "MIME nesting");
    if v["filename"].as_str().unwrap_or_default().is_empty()
        && v["mimeType"] == if html { "text/html" } else { "text/plain" }
        && let Some(s) = v["body"]["data"].as_str()
    {
        let b = URL_SAFE_NO_PAD.decode(s).or_else(|_| URL_SAFE.decode(s))?;
        let text = String::from_utf8_lossy(&b).trim().to_string();
        if !text.is_empty() {
            return Ok(Some(text));
        }
    }
    if let Some(parts) = v["parts"].as_array() {
        for part in parts {
            if let Some(b) = body(part, html, depth + 1)? {
                return Ok(Some(b));
            }
        }
    }
    Ok(None)
}
fn ignored(c: &Value, key: &str, text: &str) -> Result<bool> {
    let text = text.to_lowercase();
    for item in c[key].as_array().context("filters")? {
        let s = item.as_str().context("filter")?;
        ensure!(!s.is_empty(), "empty filter");
        if text.contains(&s.to_lowercase()) {
            return Ok(true);
        }
    }
    Ok(false)
}
fn key(account: &Value) -> Result<&str> {
    let k = field(account, "key")?;
    ensure!(
        k.len() <= 64
            && !k.to_ascii_uppercase().ends_with("_REFRESH")
            && !k.to_ascii_uppercase().ends_with("_OAUTH")
            && k.bytes().all(|v| v.is_ascii_alphanumeric() || v == b'_'),
        "account key"
    );
    Ok(k)
}
struct Mail {
    http: reqwest::Client,
    token: String,
}
impl Mail {
    async fn open(account: &Value) -> Result<Self> {
        let mail = Self {
            http: remote::client()?,
            token: google::token(&format!(
                "AW_V2_GMAIL_{}",
                key(account)?.to_ascii_uppercase()
            ))
            .await?,
        };
        let profile = mail.get("profile", &[]).await?;
        ensure!(
            field(&profile, "emailAddress")?.eq_ignore_ascii_case(field(account, "address")?),
            "account mismatch"
        );
        Ok(mail)
    }
    async fn get(&self, path: &str, q: &[(&str, &str)]) -> Result<Value> {
        fetch(
            self.http
                .get(format!(
                    "https://gmail.googleapis.com/gmail/v1/users/me/{path}"
                ))
                .query(q)
                .bearer_auth(&self.token),
        )
        .await
    }
    async fn list(&self, q: &str, all: bool) -> Result<Vec<String>> {
        let mut ids = vec![];
        let mut tokens = BTreeSet::new();
        let mut cursor = String::new();
        loop {
            let mut args = vec![("q", q), ("maxResults", "50")];
            if !cursor.is_empty() {
                args.push(("pageToken", &cursor))
            }
            let page = self.get("messages", &args).await?;
            if let Some(rows) = page["messages"].as_array() {
                ensure!(rows.len() <= 50, "unexpected mailbox window");
                for row in rows {
                    ids.push(github::valid(field(row, "id")?)?.to_owned())
                }
            } else {
                ensure!(page["resultSizeEstimate"] == 0, "missing page")
            }
            if !all || page["nextPageToken"].is_null() {
                break;
            }
            cursor = field(&page, "nextPageToken")?.to_owned();
            ensure!(
                tokens.len() < 99 && tokens.insert(cursor.clone()),
                "mail pagination incomplete"
            );
        }
        ensure!(
            ids.iter().collect::<BTreeSet<_>>().len() == ids.len(),
            "mailbox changed during pagination"
        );
        Ok(ids)
    }
    async fn message(&self, id: &str) -> Result<Value> {
        let msg = self
            .get(&format!("messages/{id}"), &[("format", "full")])
            .await?;
        ensure!(
            msg["id"] == id && msg["payload"].is_object(),
            "message mismatch"
        );
        Ok(msg)
    }
}
fn seen(p: &Path) -> Result<BTreeSet<String>> {
    if !p.try_exists()? {
        return Ok(BTreeSet::new());
    }
    ensure!(!p.is_symlink(), "state symlink");
    Ok(fs::read_to_string(p)?.lines().map(str::to_owned).collect())
}
fn save(p: &Path, s: &BTreeSet<String>) -> Result<()> {
    let data = s.iter().cloned().collect::<Vec<_>>().join("\n") + "\n";
    atomic(p, data.as_bytes())?;
    ensure!(
        fs::read(p)? == data.as_bytes(),
        "mail state readback failed"
    );
    Ok(())
}
fn reserve(dir: &Path, id: &str) -> Result<PathBuf> {
    let p = dir.join(format!(".pending-{:x}", Sha256::digest(id)));
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&p)?;
    f.write_all(b"uncertain\n")?;
    f.sync_all()?;
    fs::File::open(dir)?.sync_all()?;
    Ok(p)
}
fn verify_forward(saved: &Value, mid: &str, sender: &str, msg: &str) -> Result<()> {
    ensure!(
        remote::id(&saved["message_id"])? == mid
            && remote::id(&saved["account"]["account_id"])? == sender
            && field(saved, "body")?.replace("\r\n", "\n") == msg.replace("\r\n", "\n"),
        "unconfirmed delivery"
    );
    Ok(())
}
fn tab_name(name: &str) -> String {
    name.strip_prefix('\'')
        .and_then(|n| n.strip_suffix('\''))
        .map_or_else(|| name.to_owned(), |n| n.replace("''", "'"))
}
fn append_range<'a>(ack: &'a Value, sheet: &str, range: &str, n: usize) -> Result<&'a str> {
    ensure!(
        ack["spreadsheetId"] == sheet && ack["updates"]["updatedRows"] == n && n > 0,
        "unconfirmed append"
    );
    let saved = field(&ack["updates"], "updatedRange")?;
    let (name, span) = saved.rsplit_once('!').context("missing tab")?;
    let (expected, _) = range.rsplit_once('!').context("expected tab")?;
    ensure!(tab_name(name) == tab_name(expected), "different tab");
    let (start, end) = span
        .strip_prefix('A')
        .and_then(|s| s.split_once(":I"))
        .context("wrong columns")?;
    let first = start.parse::<usize>()?;
    ensure!(
        first > 0 && first.checked_add(n - 1) == Some(end.parse::<usize>()?),
        "wrong row range"
    );
    Ok(saved)
}
fn verify_rows(saved: &Value, range: &str, rows: &[Vec<Value>]) -> Result<()> {
    ensure!(
        saved["range"] == range && saved["values"] == json!(rows),
        "appended cells differ"
    );
    Ok(())
}
async fn forward(
    http: &reqwest::Client,
    c: &Value,
    msg: &Value,
    dir: &Path,
    id: &str,
) -> Result<PathBuf> {
    let token = std::env::var("AW_V2_CHATWORK_TOKEN")?;
    let me = fetch(
        http.get("https://api.chatwork.com/v2/me")
            .header("X-ChatWorkToken", &token),
    )
    .await?;
    ensure!(
        remote::id(&me["account_id"])? == remote::id(&c["sender"])?,
        "sender mismatch"
    );
    let room = remote::id(&c["room"])?;
    let target = remote::id(&c["target"])?;
    let raw = body(&msg["payload"], false, 0)?.context("missing text")?;
    let msg = format!(
        "[To:{target}]\n{}\n{}",
        field(c, "heading")?,
        raw.replace('[', "［").replace(']', "］")
    );
    ensure!(msg.chars().count() < 10000, "message too long");
    let claim = reserve(dir, id)?;
    let receipt = fetch(
        http.post(format!("https://api.chatwork.com/v2/rooms/{room}/messages"))
            .header("X-ChatWorkToken", &token)
            .form(&[("body", &msg)]),
    )
    .await?;
    let mid = remote::id(&receipt["message_id"])?;
    let saved = fetch(
        http.get(format!(
            "https://api.chatwork.com/v2/rooms/{room}/messages/{mid}"
        ))
        .header("X-ChatWorkToken", &token),
    )
    .await?;
    verify_forward(&saved, &mid, &remote::id(&c["sender"])?, &msg)?;

    Ok(claim)
}
async fn scan(c: &Value, account: &Value, apply: bool) -> Result<Vec<String>> {
    let dir = path(c, "directory")?;
    let p = dir.join(format!("{}.txt", key(account)?));
    let mut ids = seen(&p)?;
    let mail = Mail::open(account).await?;
    let mut out = vec![];
    for id in mail.list("in:inbox is:unread", false).await? {
        if ids.contains(&id) {
            continue;
        }
        let msg = mail.message(&id).await?;
        let from = header(&msg, "From")
            .or_else(|| header(&msg, "Sender"))
            .context("sender")?;
        let subject = header(&msg, "Subject").unwrap_or("（件名なし）");
        let mut claim = None;
        if !ignored(c, "ignore_domains", from)? && !ignored(c, "ignore_subjects", subject)? {
            let mut who = from;
            if let Some(domain) = c["forward"]["domain"].as_str() {
                let address = from
                    .rsplit_once('<')
                    .map_or(from, |pair| pair.1)
                    .trim_end_matches('>')
                    .trim();
                if !domain.is_empty()
                    && address
                        .rsplit_once('@')
                        .is_some_and(|(_, v)| v.eq_ignore_ascii_case(domain))
                {
                    who = "転送候補";
                    if apply {
                        ensure!(
                            header(&msg, "Authentication-Results").is_some_and(|s| s
                                .contains("dmarc=pass")
                                && s.to_lowercase()
                                    .split_whitespace()
                                    .any(|v| v.trim_end_matches(';')
                                        == format!("header.from={domain}"))),
                            "sender not authenticated"
                        );
                        claim = Some(
                            forward(
                                &mail.http,
                                &c["forward"],
                                &msg,
                                &dir,
                                &format!("{}:{id}", key(account)?),
                            )
                            .await?,
                        );
                        who = "電話代行メール → Chatwork転送済み";
                    }
                }
            }
            out.push(format!(
                "[{}] {who}\n  件名: {subject}\n  日時: {}",
                account["label"].as_str().unwrap_or(key(account)?),
                header(&msg, "Date").unwrap_or_default()
            ))
        }
        if apply {
            ids.insert(id);
            save(&p, &ids)?;
            if let Some(claim) = claim {
                fs::remove_file(claim)?
            }
        }
    }
    Ok(out)
}
fn apply(args: &[String], c: &Value) -> Result<bool> {
    ensure!(
        args.is_empty() || args == ["--dry-run"] || args == ["--apply"],
        "unexpected mail arguments"
    );
    if args != ["--apply"] {
        return Ok(false);
    }
    ensure!(
        c.get("as_of").is_none() && c.get("fixture").is_none(),
        "live operation only"
    );
    Ok(true)
}
pub fn unread(args: &[String], c: &Value) -> Result<()> {
    let apply = apply(args, c)?;
    let dir = fs::File::open(path(c, "directory")?)?;
    dir.try_lock()?;
    let mut out = vec![];
    let mut errors = 0;
    let accounts = c["accounts"].as_array().context("accounts")?;
    ensure!(!accounts.is_empty(), "no accounts");
    let mut unique = BTreeSet::new();
    for account in accounts {
        ensure!(
            unique.insert(key(account)?.to_ascii_uppercase()),
            "duplicate account key"
        );
    }
    // Poll independent mailboxes concurrently while preserving configured output order.
    let results = remote::block(async {
        use futures_util::StreamExt;
        Ok(
            futures_util::stream::iter(accounts.iter().map(|account| scan(c, account, apply)))
                .buffered(4)
                .collect::<Vec<_>>()
                .await,
        )
    })?;
    for result in results {
        match result {
            Ok(messages) => out.extend(messages),
            Err(_) => errors += 1,
        }
    }
    if errors == 0 && out.is_empty() {
        println!("No unread emails.")
    } else if apply {
        println!("{}", out.join("\n"))
    } else {
        println!("DRY_RUN messages={}", out.len())
    }
    ensure!(errors == 0, "{errors} incomplete mailbox checks");
    Ok(())
}
fn properties(html: &str, c: &Value, id: &str, date: &str) -> Result<Vec<Vec<Value>>> {
    let visible = regex::Regex::new(r"(?s)<!--.*?-->")?.replace_all(html, "");
    let html = visible.as_ref();
    ensure!(!html.contains("<!--"), "unterminated listing comment");
    let attr = regex::Regex::new(r#"(?is)<a\b[^>]*?\bhref\s*=\s*["']([^"']+)["']"#)?;
    let mut links = vec![];
    for m in attr.captures_iter(html) {
        let href = html_escape::decode_html_entities(&m[1]).to_string();
        if !href.contains(field(c, "link_marker")?) {
            continue;
        }
        let url = reqwest::Url::parse(&href)?;
        ensure!(
            url.scheme() == "https"
                && url.host_str() == Some(field(c, "link_host")?)
                && url.username().is_empty()
                && url.password().is_none(),
            "unexpected link"
        );
        links.push(href)
    }
    let text = regex::Regex::new(r"(?s)<[^>]*>")?.replace_all(html, "\n");
    let text = html_escape::decode_html_entities(&text)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let category = regex::Regex::new(r"(?m)^(土地|戸建|マンション|その他)$")?;
    let mut items = category.find_iter(&text).peekable();
    let mut rows = vec![];
    while let Some(m) = items.next() {
        let end = items.peek().map_or(text.len(), |m| m.start());
        let block = &text[m.end()..end];
        let (name, rest) = block.split_once("媒介価格：").context("missing price")?;
        let (price, rest) = rest
            .split_once("入札締切日：")
            .context("missing deadline")?;
        let (deadline, address) = rest.split_once("所在地：").context("missing address")?;
        let address = address
            .split("お送りしている")
            .next()
            .unwrap_or("")
            .split_whitespace()
            .collect::<String>();
        let yen = price
            .chars()
            .filter(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u64>()?;
        let amount = (yen as f64 / 10000.).round_ties_even() as u64;
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        let deadline = deadline
            .split('【')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        ensure!(
            !address.is_empty() && !name.is_empty() && !deadline.is_empty(),
            "incomplete row"
        );
        let link = links
            .get(rows.len())
            .cloned()
            .unwrap_or_else(|| format!("{id}:{}:{name}:{address}:{amount}", rows.len() + 1));
        rows.push(vec![
            json!(date),
            json!(address),
            json!(amount),
            json!(""),
            json!(""),
            json!(format!("{} / {}", field(c, "label")?, m.as_str())),
            json!(format!("{name} / 入札締切: {deadline}")),
            json!(""),
            json!(link),
        ]);
    }
    ensure!(
        !rows.is_empty() && (links.is_empty() || links.len() == rows.len()),
        "listing count mismatch"
    );
    Ok(rows)
}
fn normalize(link: &str) -> String {
    link.split("?utm_")
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string()
}
// Older USER_ENTERED rows store dates as day counts. Only accept the
// exact expected day in column A. Leave the remaining cells untouched.
fn verify_listing(
    saved: &Value,
    range: &str,
    mut row: Vec<Value>,
    day: chrono::NaiveDate,
) -> Result<()> {
    if saved["values"][0][0].is_number() {
        let epoch = chrono::NaiveDate::from_ymd_opt(1899, 12, 30).context("date epoch")?;
        row[0] = json!((day - epoch).num_days());
    }
    verify_rows(saved, range, &[row])
}
type Window = (DateTime<FixedOffset>, DateTime<FixedOffset>);
fn verify_window(start: &str, end: &str) -> Result<Window> {
    let a = parse_time(start)?.with_timezone(&jst());
    let b = parse_time(end)?.with_timezone(&jst());
    ensure!(
        a < b && b <= Utc::now() && b - a <= chrono::Duration::hours(48),
        "invalid verification window"
    );
    Ok((a, b))
}
async fn listings(c: &Value, apply: bool, window: Option<Window>) -> Result<()> {
    ensure!(!apply || window.is_none(), "verification is read only");
    let p = path(c, "appended")?;
    let last = path(c, "last_checked")?;
    let dir = p.parent().context("directory")?;
    let lock = fs::File::open(dir)?;
    lock.try_lock()?;
    let t = if let Some((_, end)) = window {
        end
    } else {
        now(c)?
    };
    let since = if let Some((start, _)) = window {
        start
    } else if last.try_exists()? {
        parse_time(fs::read_to_string(&last)?.trim())?
    } else {
        parse_time(field(c, "since")?)?
    };
    let mut ids = seen(&p)?;
    let mail = Mail::open(&c["account"]).await?;
    let token = google::token("AW_V2_SHEETS_TOKEN").await?;
    let sheet = github::valid(field(c, "sheet")?)?;
    let endpoint = |key: &str, post: bool| -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&format!(
            "https://sheets.googleapis.com/v4/spreadsheets/{sheet}/values"
        ))?;
        let suffix = if post { ":append" } else { "" };
        url.path_segments_mut()
            .unwrap()
            .push(&format!("{}{suffix}", field(c, key)?));
        Ok(url)
    };
    let values = fetch(mail.http.get(endpoint("links", false)?).bearer_auth(&token)).await?;
    ensure!(values["range"].is_string(), "missing sheet range");
    let mut links = BTreeSet::new();
    let mut positions = std::collections::BTreeMap::new();
    if let Some(raw) = values.get("values") {
        for (idx, row) in raw.as_array().context("sheet values")?.iter().enumerate() {
            if let Some(link) = row[0].as_str() {
                positions
                    .entry(normalize(link))
                    .or_insert_with(Vec::new)
                    .push(idx);
                links.insert(normalize(link));
            }
        }
    }
    let count = links.len();
    let mut rows = vec![];
    let mut parsed = 0;
    let query = format!("{} after:{}", field(c, "query")?, since.timestamp() - 1);
    let mut messages = mail.list(&query, true).await?;
    messages.reverse();
    for id in messages {
        let msg = mail.message(&id).await?;
        let stamp = field(&msg, "internalDate")?.parse::<i64>()?;
        if stamp <= since.timestamp_millis()
            || stamp > t.timestamp_millis()
            || !header(&msg, "Subject")
                .unwrap_or_default()
                .contains(field(c, "subject")?)
        {
            continue;
        }
        let html = body(&msg["payload"], true, 0)?.context("missing html")?;
        for row in properties(&html, c, &id, &t.format("%Y/%m/%d").to_string())? {
            parsed += 1;
            let unique = normalize(row[8].as_str().context("link")?);
            if window.is_some() {
                ensure!(ids.contains(&unique), "missing ledger entry");
                let indexes = positions.get(&unique).context("missing sheet link")?;
                ensure!(indexes.len() == 1, "duplicate sheet link");
                let (tab, span) = field(&values, "range")?.rsplit_once('!').context("tab")?;
                let (configured, _) = field(c, "range")?
                    .rsplit_once('!')
                    .context("configured tab")?;
                ensure!(tab_name(tab) == tab_name(configured), "different tab");
                let start = span
                    .strip_prefix('I')
                    .and_then(|x| x.split_once(":I"))
                    .context("link column")?
                    .0
                    .parse::<usize>()?;
                let n = start.checked_add(indexes[0]).context("row overflow")?;
                let range = format!("{tab}!A{n}:I{n}");
                let mut url = reqwest::Url::parse(&format!(
                    "https://sheets.googleapis.com/v4/spreadsheets/{sheet}/values"
                ))?;
                url.path_segments_mut().unwrap().push(&range);
                let saved = fetch(
                    mail.http
                        .get(url)
                        .bearer_auth(&token)
                        .query(&[("valueRenderOption", "UNFORMATTED_VALUE")]),
                )
                .await?;
                verify_listing(&saved, &range, row, t.date_naive())?;
            } else if ids.insert(unique.clone()) && links.insert(unique) {
                rows.push(row)
            }
        }
    }
    if window.is_some() {
        ensure!(parsed > 0, "no listings in verification window");
        println!("VERIFIED listings={parsed} ledger=true cells_per_row=9");
        return Ok(());
    }
    if !apply {
        println!("DRY_RUN parsed={parsed} new={}", rows.len());
        return Ok(());
    }
    let marker = dir.join(".append-pending");
    ensure!(!marker.try_exists()?, "pending append needs reconciliation");
    if !rows.is_empty() {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&marker)?;
        file.write_all(format!("{:x}", Sha256::digest(serde_json::to_vec(&rows)?)).as_bytes())?;
        file.sync_all()?;
        lock.sync_all()?;
        let ack = fetch(
            mail.http
                .post(endpoint("range", true)?)
                .bearer_auth(&token)
                .query(&[
                    ("valueInputOption", "RAW"),
                    ("insertDataOption", "INSERT_ROWS"),
                ])
                .json(&json!({"values":rows})),
        )
        .await?;
        let range = append_range(&ack, sheet, field(c, "range")?, rows.len())?;
        let mut url = reqwest::Url::parse(&format!(
            "https://sheets.googleapis.com/v4/spreadsheets/{sheet}/values"
        ))?;
        url.path_segments_mut().unwrap().push(range);
        let saved = fetch(
            mail.http
                .get(url)
                .bearer_auth(&token)
                .query(&[("valueRenderOption", "UNFORMATTED_VALUE")]),
        )
        .await?;
        verify_rows(&saved, range, &rows)?;
        save(&p, &ids)?;
        fs::remove_file(marker)?;
    }
    atomic(&last, t.to_rfc3339().as_bytes())?;
    println!(
        "既存リンク数: {count}\n解析物件数: {parsed}\nNEW: {}件\n追記完了: {}件",
        rows.len(),
        rows.len()
    );
    Ok(())
}
pub fn append(args: &[String], c: &Value) -> Result<()> {
    if let [flag, start, end] = args
        && flag == "--verify-window"
    {
        return remote::block(listings(c, false, Some(verify_window(start, end)?)));
    }
    remote::block(listings(c, apply(args, c)?, None))
}
#[test]
fn window_cannot_be_combined_with_writes() -> Result<()> {
    let t = "2025-05-01T12:00:00+09:00";
    assert!(verify_window(t, t).is_err());
    assert!(verify_window(t, "2025-05-05T12:00:00+09:00").is_err());
    let w = verify_window(t, "2025-05-02T12:00:00+09:00")?;
    assert!(
        remote::block(listings(&json!({}), true, Some(w)))
            .unwrap_err()
            .to_string()
            .contains("read only")
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mail_fields() -> Result<()> {
        let v = json!({"payload":{"headers":[{"name":"FROM","value":"old"},{"name":"From","value":"new"}],"parts":[{"mimeType":"text/plain","body":{"data":"b2s"}}]}});
        assert_eq!(header(&v, "from"), Some("new"));
        assert_eq!(body(&v["payload"], false, 0)?.as_deref(), Some("ok"));
        Ok(())
    }
    #[test]
    fn receipt_is_exclusive() -> Result<()> {
        let t = tempfile::tempdir()?;
        reserve(t.path(), "id")?;
        assert!(reserve(t.path(), "id").is_err());
        Ok(())
    }
    #[test]
    fn listing_rows() -> Result<()> {
        let c = json!({"link_marker":"?key=","link_host":"example.org","label":"demo"});
        let input = r#"土地<br>Example<br>媒介価格：15,000円<br>入札締切日：Friday<br>所在地：example<br><a href="https://example.org/?key=1"></a>"#;
        let r = properties(input, &c, "id", "day")?;
        assert_eq!(r[0][2], 2);
        let decorated =
            format!("{input}<!-- <br>hidden --><!-- <a href=\"https://example.org/?key=2\"> -->");
        assert_eq!(properties(&decorated, &c, "id", "day")?, r);
        assert!(properties(&format!("{input}<!--"), &c, "id", "day").is_err());
        let day = chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
        let mut saved = json!({"range":"R","values":r});
        saved["values"][0][0] = json!(25569);
        verify_listing(&saved, "R", r[0].clone(), day)?;
        saved["values"][0][0] = json!(25570);
        assert!(verify_listing(&saved, "R", r[0].clone(), day).is_err());
        assert!(
            properties(
                &input.replace("example.org", "example.net"),
                &c,
                "id",
                "day"
            )
            .is_err()
        );
        Ok(())
    }
}
#[test]
fn readbacks_require_matching_sender_range_and_cells() -> Result<()> {
    let v = json!({"message_id":"7","account":{"account_id":4},"body":"line\ntext"});
    verify_forward(&v, "7", "4", "line\r\ntext")?;
    assert!(verify_forward(&v, "7", "5", "line\ntext").is_err());
    assert!(verify_forward(&v, "7", "4", "changed").is_err());
    let ack = json!({"spreadsheetId":"sheet","updates":{"updatedRows":1,"updatedRange":"'Example'!A9:I9"}});
    let range = append_range(&ack, "sheet", "Example!A1", 1)?;
    assert!(append_range(&ack, "sheet", "Other!A1", 1).is_err());
    let mut row = vec![json!(""); 9];
    row[8] = json!("link");
    let mut saved = json!({"range":range,"values":[row]});
    verify_rows(&saved, range, std::slice::from_ref(&row))?;
    saved["values"][0][0] = json!("changed");
    assert!(verify_rows(&saved, range, &[row]).is_err());
    Ok(())
}
