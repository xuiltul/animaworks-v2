use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

fn label(s: &str) -> Result<String> {
    let title = regex::Regex::new(r"\s*\(GMT[^)]*\)")?
        .replace_all(s.trim_start_matches("[自分用メモ]"), "");
    let title = regex::Regex::new(r"(\d{1,2}):(\d{2})\b")?.replace_all(&title, "$1$2");
    let title = title.replace(
        [
            '/',
            char::from(92),
            ':',
            '*',
            '?',
            '"',
            '<',
            '>',
            '|',
            '[',
            ']',
            '#',
            '^',
        ],
        " ",
    );
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in title.chars().filter(|c| !c.is_control()).take(80) {
        if out.len() + ch.len_utf8() > 166 {
            break;
        }
        out.push(ch)
    }
    if out.is_empty() {
        out = "無題".into()
    }
    Ok(out)
}
fn val<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}
fn signature(v: &Value) -> Value {
    json!([
        val(v, "note_name"),
        val(v, "manual_note_content").chars().count(),
        val(v, "generated_note_content").chars().count(),
        v["transcript"]["items"].as_array().map_or(0, Vec::len)
    ])
}
fn render(file: &Value, v: &Value, id: &str, now: DateTime<FixedOffset>) -> Result<String> {
    let day = parse_time(field(file, "created_time")?)?.with_timezone(&jst());
    let title = field(v, "note_name")
        .or_else(|_| field(file, "file_name"))
        .unwrap_or(id);
    let link = if v["canvas_markdown"].is_string() {
        val(v, "note_url")
    } else {
        field(v, "note_url").unwrap_or(val(file, "file_link"))
    };
    let modified = field(file, "modified_time")?;
    ensure!(
        ![id, link, modified]
            .iter()
            .any(|v| v.chars().any(char::is_control)),
        "invalid frontmatter"
    );
    let mut doc = format!(
        "---\ndate: {}\ntags: [会議録, Zoom]\nzoom_note_id: {id}\nzoom_url: {}\nzoom_modified: {modified}\nfetched: {}\n---\n\n# {title}\n",
        day.format("%F"),
        serde_json::to_string(link)?,
        now.format("%FT%T%:z")
    );
    for (key, heading) in [
        ("canvas_markdown", "Canvas"),
        ("manual_note_content", "手入力メモ"),
        ("generated_note_content", "AI生成サマリ"),
    ] {
        if let Ok(text) = field(v, key) {
            doc.push_str(&format!("\n## {heading}\n\n{text}\n"))
        }
    }
    if let Some(items) = v["transcript"]["items"]
        .as_array()
        .filter(|v| !v.is_empty())
    {
        doc.push_str("\n## 文字起こし");
        let mut prev = None;
        for item in items {
            let who = &item["speaker_id"];
            if prev != Some(who) {
                doc.push_str(&format!(
                    "\n\n**{}**: ",
                    who.as_str().map_or_else(|| who.to_string(), str::to_owned)
                ));
                prev = Some(who)
            }
            doc.push_str(val(item, "text"))
        }
        doc.push('\n');
    }
    Ok(doc)
}
fn index(base: &Path, map: &mut BTreeMap<String, PathBuf>, depth: u8) -> Result<()> {
    ensure!(depth <= 32, "directory depth");
    for f in fs::read_dir(base)? {
        let f = f?;
        let ty = f.file_type()?;
        let p = f.path();
        if ty.is_dir() {
            index(&p, map, depth + 1)?
        }
        if !ty.is_file() || p.extension().is_none_or(|x| x != "md") {
            continue;
        }
        let mut head = vec![];
        fs::File::open(&p)?.take(2048).read_to_end(&mut head)?;
        let text = String::from_utf8_lossy(&head);
        if text.lines().next() != Some("---") {
            continue;
        }
        if let Some(id) = text
            .lines()
            .skip(1)
            .take_while(|l| *l != "---")
            .find_map(|s| s.strip_prefix("zoom_note_id: "))
        {
            ensure!(
                map.insert(id.trim().into(), p).is_none(),
                "duplicate note identity"
            )
        }
    }
    Ok(())
}
fn provider_code(body: &[u8]) -> i64 {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v["code"].as_i64())
        .unwrap_or(-1)
}
fn has_body(v: &Value) -> bool {
    [
        "manual_note_content",
        "generated_note_content",
        "canvas_markdown",
    ]
    .iter()
    .any(|k| !val(v, k).trim().is_empty())
        || v["transcript"]["items"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| !val(r, "text").trim().is_empty()))
}
struct Api {
    client: reqwest::Client,
    access: String,
}
impl Api {
    // Retry only the same GET with the already-issued bearer, never token rotation.
    async fn read(&self, url: &reqwest::Url) -> Result<reqwest::Response> {
        for delay in [0, 500, 2000] {
            if delay > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await
            }
            let reply = self
                .client
                .get(url.clone())
                .bearer_auth(&self.access)
                .send()
                .await;
            match reply {
                Ok(r) if delay == 2000 || !matches!(r.status().as_u16(), 502..=504) => {
                    return Ok(r);
                }
                Err(e) if !(e.is_connect() || e.is_timeout()) => {
                    anyhow::bail!("note connection failed")
                }
                _ => (),
            }
        }
        anyhow::bail!("note connection failed")
    }
    async fn get(&self, url: reqwest::Url) -> Result<Value> {
        let r = self.read(&url).await?;
        ensure!(
            r.status().is_success(),
            "provider HTTP {}",
            r.status().as_u16()
        );
        Ok(serde_json::from_slice(&remote::body(r).await?)?)
    }
    // Only a rejected transcript expansion is retried without the query.
    async fn content(&self, mut url: reqwest::Url) -> Result<(Value, Option<i64>)> {
        let resp = self.read(&url).await?;
        let status = resp.status().as_u16();
        if status == 400 {
            let body = remote::body(resp).await?;
            let code = provider_code(&body);
            url.set_query(None);
            let plain = self.read(&url).await?;
            let other = plain.status().as_u16();
            let raw = remote::body(plain).await?;
            if matches!(other, 400 | 404) {
                return Ok((Value::Null, Some(code)));
            }
            ensure!(other == 200, "provider HTTP {other}");
            return Ok((serde_json::from_slice(&raw)?, Some(code)));
        }
        if status == 404 {
            return Ok((Value::Null, None));
        }
        ensure!(status == 200, "provider HTTP {status}");
        let raw = remote::body(resp).await?;
        let v: Value = serde_json::from_slice(&raw)?;
        ensure!(v.is_object(), "invalid content");
        Ok((v, None))
    }
    async fn files(&self) -> Result<Vec<Value>> {
        let mut data = vec![];
        let mut seen = BTreeSet::new();
        let mut folders = vec![("root".to_string(), 0)];
        while let Some((id, depth)) = folders.pop() {
            ensure!(depth <= 8, "folder depth");
            let mut page = String::new();
            let mut pages = BTreeSet::new();
            loop {
                ensure!(
                    pages.len() < 500 && pages.insert(page.clone()),
                    "folder pagination"
                );
                let mut url = reqwest::Url::parse("https://api.zoom.us/v2/docs/files")?;
                url.path_segments_mut().unwrap().push(&id).push("children");
                url.query_pairs_mut().append_pair("page_size", "30");
                if !page.is_empty() {
                    url.query_pairs_mut().append_pair("next_page_token", &page);
                }
                let reply = self.get(url).await?;
                for file in reply["files"].as_array().context("missing list")? {
                    let fid = field(file, "file_id")?;
                    ensure!(
                        fid.len() <= 64
                            && fid
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                            && seen.insert(fid.to_owned()),
                        "invalid note identity"
                    );
                    if file["file_type"] == "folder" {
                        folders.push((fid.to_string(), depth + 1))
                    } else {
                        data.push(file.clone())
                    }
                }
                page = val(&reply, "next_page_token").to_owned();
                if page.is_empty() {
                    break;
                }
            }
        }
        Ok(data)
    }
}

fn recovery(c: &Value, file: &Value, previous: &Value) -> bool {
    use sha2::{Digest, Sha256};
    let Some(id) = file["file_id"].as_str() else {
        return false;
    };
    file["file_type"] == "doc"
        && previous["error"] == "provider HTTP 400"
        && previous["skip"] != true
        && previous["path"].is_null()
        && c["recover_sha256"] == format!("{:x}", Sha256::digest(id.as_bytes()))
}
fn canvas_id(link: &str) -> Option<String> {
    let url = reqwest::Url::parse(link).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.host_str(), Some("docs.zoom.us" | "docs.zoom.com"))
    {
        return None;
    }
    let id = url.path().strip_prefix("/doc/")?.trim_end_matches('/');
    (!id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)))
    .then(|| id.to_owned())
}
fn official_document_url(link: &str) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(link).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !(host.ends_with(".zoom.us")
            || host.ends_with(".zoom.com")
            || host == "zoom.us"
            || host == "zoom.com")
        || url.path().trim_matches('/').is_empty()
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}
fn verified_metadata(raw: &[u8], file: &Value, info: &Value, meta: &mut Value) -> Value {
    let data: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
    let id = val(file, "file_id");
    let body = val(&data, "file_content");
    let link = val(&data, "file_link");
    let content_url = official_document_url(link);
    let detail_url = official_document_url(val(info, "file_link"));
    let listed_url = official_document_url(val(file, "file_link"));
    let id_matches = !id.is_empty() && info["file_id"] == id;
    let same_link = content_url.is_some() && content_url == detail_url;
    let same_name = !val(file, "file_name").trim().is_empty()
        && info["file_name"] == file["file_name"]
        && data["file_name"] == file["file_name"];
    let listed_id = canvas_id(val(file, "file_link"));
    let returned_id = canvas_id(link);
    let path_matches = content_url.as_ref().is_some_and(|url| {
        url.path_segments()
            .is_some_and(|mut parts| parts.any(|part| part == id))
    });
    let identical_path = content_url
        .as_ref()
        .zip(listed_url.as_ref())
        .is_some_and(|(a, b)| a.path() == b.path());
    meta["metadata_id_match"] = json!(id_matches);
    meta["metadata_link_match"] = json!(same_link);
    meta["metadata_name_match"] = json!(same_name);
    meta["path_has_id"] = json!(path_matches);
    meta["same_path"] = json!(identical_path);
    meta["listed_doc_id"] = json!(listed_id.as_deref().map(|s| s == id));
    meta["content_doc_id"] = json!(returned_id.as_deref().map(|s| s == id));
    if body.trim().is_empty()
        || !id_matches
        || !same_name
        || info.get("file_type").is_some_and(|v| v != "doc")
        || !(same_link || path_matches && identical_path)
    {
        return Value::Null;
    }
    meta["body_bytes"] = json!(body.len());
    meta["body_sha256"] = json!(format!(
        "{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(body)
    ));
    json!({"note_name":file["file_name"],"note_url":link,"canvas_markdown":body})
}

// Browser URLs can be aliases and are not the API file identifier. For the
// pinned recovery only, bracket an independent export with versioned metadata.
// Do not navigate to, persist, or reconstruct a disputed browser link.
fn stable_export(
    file: &Value,
    first: &[u8],
    before: &Value,
    second: &Value,
    after: &Value,
    meta: &mut Value,
) -> Value {
    let one: Value = serde_json::from_slice(first).unwrap_or_default();
    let id = val(file, "file_id");
    let body = val(&one, "file_content");
    let identity = !id.is_empty()
        && file["file_type"] == "doc"
        && [before, after]
            .iter()
            .all(|d| d["file_id"] == id && d["file_type"] == "doc")
        && [&one, second]
            .iter()
            .all(|d| d.get("file_id").is_none_or(|v| v == id));
    let names = !val(file, "file_name").trim().is_empty()
        && [&one, before, second, after]
            .iter()
            .all(|d| d["file_name"] == file["file_name"]);
    let same_time = |key: &str| {
        let Ok(t) = parse_time(val(file, key)) else {
            return false;
        };
        [before, after]
            .iter()
            .all(|d| parse_time(val(d, key)).is_ok_and(|ts| ts == t))
    };
    let version = same_time("modified_time") && same_time("created_time");
    let unchanged = !body.trim().is_empty() && second["file_content"] == body;
    let consistent = [file, &one, before, second, after]
        .iter()
        .all(|d| canvas_id(val(d, "file_link")).is_none_or(|s| s == id));
    meta["stable_identity"] = json!(identity);
    meta["stable_version"] = json!(version);
    meta["stable_title"] = json!(names);
    meta["repeat_match"] = json!(unchanged);
    meta["no_conflicting_id"] = json!(consistent);
    if !(identity && names && version && unchanged && consistent) {
        return Value::Null;
    }
    meta["body_bytes"] = json!(body.len());
    meta["body_sha256"] = json!(format!(
        "{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(body)
    ));
    json!({"note_name":file["file_name"],"note_url":"","canvas_markdown":body})
}

fn canvas_result(status: u16, raw: &[u8], file: &Value) -> (Value, Value) {
    let v: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
    let mut meta = json!({"http":status,"code":v["code"].as_i64()});
    if status != 200 {
        meta["missing_export_scope"] = json!(val(&v, "message").contains("docs:read:export"));
        return (Value::Null, meta);
    }
    let body = val(&v, "file_content");
    let link = val(&v, "file_link");
    let listed = val(file, "file_link");
    let id = val(file, "file_id");
    let same = !listed.is_empty() && link == listed;
    let target = canvas_id(link);
    let source = canvas_id(listed);
    let name_match =
        !val(file, "file_name").trim().is_empty() && val(file, "file_name") == val(&v, "file_name");
    let id_match = target.as_deref() == Some(id) && source.as_deref().is_none_or(|s| s == id);
    meta["empty"] = json!(body.trim().is_empty());
    meta["link_match"] = json!(same);
    meta["id_match"] = json!(id_match);
    meta["name_match"] = json!(name_match);
    if body.trim().is_empty() || !(same || id_match && name_match) {
        return (Value::Null, meta);
    }
    meta["body_bytes"] = json!(body.len());
    meta["body_sha256"] = json!(format!(
        "{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(body)
    ));
    (
        json!({"note_name":file["file_name"],"note_url":link,"canvas_markdown":body}),
        meta,
    )
}
impl Api {
    async fn canvas(&self, file: &Value) -> Result<(Value, Value)> {
        let mut url = reqwest::Url::parse("https://api.zoom.us/v2/docs/files")?;
        url.path_segments_mut()
            .unwrap()
            .push(field(file, "file_id")?)
            .push("content");
        url.query_pairs_mut().append_pair("format", "markdown");
        let response = self.read(&url).await?;
        let status = response.status().as_u16();
        let raw = remote::body(response).await?;
        let (mut doc, mut meta) = canvas_result(status, &raw, file);
        // Some browser links are aliases. Resolve the pinned file through the same API,
        // never by following a link supplied in the response.
        if status == 200 && doc.is_null() && meta["empty"] == false && meta["name_match"] == true {
            let mut details = reqwest::Url::parse("https://api.zoom.us/v2/docs/files")?;
            details
                .path_segments_mut()
                .unwrap()
                .push(field(file, "file_id")?);
            let response = self.read(&details).await;
            if let Ok(r) = response {
                meta["metadata_http"] = json!(r.status().as_u16());
                if r.status().as_u16() == 200 {
                    let info: Value =
                        serde_json::from_slice(&remote::body(r).await?).unwrap_or_default();
                    doc = verified_metadata(&raw, file, &info, &mut meta);
                    if doc.is_null()
                        && meta["metadata_id_match"] == true
                        && meta["metadata_name_match"] == true
                    {
                        if let Ok(second) = self.get(url).await
                            && let Ok(after) = self.get(details).await
                        {
                            doc = stable_export(file, &raw, &info, &second, &after, &mut meta);
                        } else {
                            meta["repeat_failed"] = json!(true);
                        }
                    }
                }
            }
        }
        Ok((doc, meta))
    }
}

async fn sync(c: &Value, apply: bool, renew: bool) -> Result<()> {
    let state = path(c, "state")?;
    let base = path(c, "root")?.canonicalize()?;
    let out = path(c, "directory")?.canonicalize()?;
    ensure!(out.starts_with(&base), "outside vault");
    let lock = fs::File::open(&out)?;
    lock.try_lock()?;
    let t = now(c)?;
    let mut ledger = audit::load(&state)?;
    ensure!(ledger.is_object(), "invalid state");
    let mut paths = BTreeMap::new();
    index(&base, &mut paths, 0)?;
    let api = Api {
        client: remote::client()?,
        access: if renew {
            rotation::renew().await?
        } else {
            std::env::var("AW_V2_ZOOM_ACCESS")?
        },
    };
    let files = api.files().await.context("note listing")?;
    let mut changed = 0;
    let mut deferred = 0;
    let mut received = 0;

    for file in &files {
        let id = field(file, "file_id")?;
        let modified = field(file, "modified_time")?;
        let created = parse_time(field(file, "created_time")?)?.with_timezone(&jst());
        let previous = &ledger[id];
        let current = paths.get(id);
        if previous["skip"] == true {
            continue;
        }
        if previous["canvas"]["http"] == 200
            && previous["error"].is_null()
            && current.is_some()
            && previous["mtime"] == modified
        {
            continue;
        }
        if previous["error"].is_null()
            && previous["mtime"] == modified
            && previous["sig"].is_array()
            && (current.is_some() || previous["path"].is_null())
            && t - created > chrono::Duration::days(3)
        {
            continue;
        }
        let mut url = reqwest::Url::parse("https://api.zoom.us/v2/my_notes/notes")?;
        url.path_segments_mut().unwrap().push(id).push("content");
        url.query_pairs_mut().append_pair("include", "transcript");
        let (mut content, code) = api.content(url).await.context("note content")?;
        let mut canvas = None;
        if !has_body(&content) && code.is_some() && current.is_none() && recovery(c, file, previous)
        {
            let (doc, meta) = api
                .canvas(file)
                .await
                .unwrap_or_else(|_| (Value::Null, json!({"read_failed":true})));
            canvas = Some(meta);
            content = doc;
        }
        if !has_body(&content) {
            if !content.is_null() && code.is_none() && previous["error"].is_null() {
                ensure!(content.get("note_name").is_some(), "missing note");
                continue;
            }
            deferred += 1;
            let kind = match val(file, "file_type") {
                k @ ("doc" | "note" | "my_notes" | "my_note" | "document" | "sheet"
                | "data_table" | "whiteboard" | "canvas") => k,
                _ => "other",
            };
            let reason = if code.is_some() {
                "provider HTTP 400"
            } else if content.is_null() {
                "provider HTTP 404"
            } else {
                "empty note"
            };
            let mut item = if previous.is_object() {
                previous.clone()
            } else {
                json!({})
            };
            item["error"] = json!(reason);
            item["provider_code"] = json!(code);
            item["kind"] = json!(kind);
            item["plain_empty"] = json!(!content.is_null());
            if let Some(meta) = canvas {
                item["canvas"] = meta;
            }
            if apply && &item != previous {
                ledger[id] = item;
                atomic(&state, &serde_json::to_vec(&ledger)?)?;
            }
            continue;
        }
        received += 1;
        let sig = signature(&content);
        // An unexpanded response must never replace an existing transcript.
        if code.is_some() && current.is_some() {
            deferred += 1;
            continue;
        }
        let doc = render(file, &content, id, t)?;
        let fingerprint = format!(
            "{:x}",
            <sha2::Sha256 as sha2::Digest>::digest(content.to_string())
        );
        if previous["mtime"] == modified
            && previous["error"].is_null()
            && current.is_some()
            && (previous["hash"] == fingerprint
                || previous["hash"].is_null() && previous["sig"] == sig)
        {
            continue;
        }
        let title = label(
            field(&content, "note_name")
                .or_else(|_| field(file, "file_name"))
                .unwrap_or(id),
        )?;
        let stem = format!("{}_{title}", created.format("%Y%m%d"));
        let mut dest = out.join(format!("{stem}.md"));
        if let Some(existing) = current.filter(|x| x.parent() != Some(&out)) {
            dest = existing.clone()
        }
        if dest.try_exists()? && Some(&dest) != current {
            dest = out.join(format!("{stem}__{id}.md"))
        }
        ensure!(
            !dest.is_symlink() && (!dest.try_exists()? || Some(&dest) == current),
            "destination conflict"
        );
        if apply {
            if let Some(old) = current {
                let hash = previous["saved_hash"]
                    .as_str()
                    .context("unverified local note requires review")?;
                ensure!(
                    format!(
                        "{:x}",
                        <sha2::Sha256 as sha2::Digest>::digest(fs::read(old)?)
                    ) == hash,
                    "local edit requires review"
                )
            }
            atomic(&dest, doc.as_bytes())?;
            ensure!(fs::read(&dest)? == doc.as_bytes(), "saved note mismatch");
            if let Some(old) = current
                && old != &dest
            {
                fs::remove_file(old)?
            }
            ledger[id] = json!({"mtime":modified,"sig":sig,"path":dest,"created":file["created_time"],"hash":fingerprint,"transcript_fallback":code,"saved_hash":format!("{:x}",<sha2::Sha256 as sha2::Digest>::digest(&doc))});
            if let Some(meta) = canvas {
                ledger[id]["canvas"] = meta;
            }
            atomic(&state, &serde_json::to_vec(&ledger)?)?;
        }
        changed += 1;
    }
    if deferred > 0 {
        println!("content_pending={deferred} content_received={received}");
    }
    ensure!(
        deferred == 0 || received > 0,
        "all requested note bodies unavailable"
    );
    println!(
        "Canvas 上のファイル {} 件を検出\n新規/更新 {changed} 件 / 変更なし {} 件",
        files.len(),
        files.len() - changed - deferred
    );
    Ok(())
}
// This audit must never construct the API client or rotate credentials.
fn verify_saved(c: &Value) -> Result<usize> {
    let (body, appended) = verify_origin(c)?;
    ensure!(appended == 0, "saved file changed");
    Ok(body)
}
fn verify_origin(c: &Value) -> Result<(usize, usize)> {
    use sha2::{Digest, Sha256};
    let pin = field(c, "recover_sha256")?;
    ensure!(
        pin.len() == 64 && pin.bytes().all(|x| x.is_ascii_hexdigit()),
        "invalid recovery pin"
    );
    let ledger = audit::load(&path(c, "state")?)?;
    let (id, entry) = ledger
        .as_object()
        .context("invalid ledger")?
        .iter()
        .find(|(k, _)| format!("{:x}", Sha256::digest(k.as_bytes())) == pin)
        .context("missing recovery entry")?;
    let meta = &entry["canvas"];
    ensure!(
        entry["skip"] != true
            && entry["error"].is_null()
            && meta["http"] == 200
            && meta["empty"] == false,
        "recovery pending"
    );
    let root = path(c, "root")?.canonicalize()?;
    let file = path(entry, "path")?;
    ensure!(
        file.starts_with(&root) && file.canonicalize()? == file && file.is_file(),
        "invalid saved path"
    );
    let mut existing = BTreeMap::new();
    index(&root, &mut existing, 0)?;
    ensure!(existing.get(id) == Some(&file), "saved identity mismatch");
    let doc = fs::read_to_string(&file)?;
    let n = meta["body_bytes"]
        .as_u64()
        .and_then(|x| usize::try_from(x).ok())
        .context("missing size")?;
    // The recovered Canvas section terminates the original generated document.
    // Delimit it by the recorded byte length, even if its text repeats the heading.
    let marker = "\n## Canvas\n\n";
    let start = doc.find(marker).context("missing Canvas")? + marker.len();
    let end = start.checked_add(n).context("invalid length")?;
    let body = doc.get(start..end).context("invalid body boundary")?;
    ensure!(
        !body.trim().is_empty()
            && format!("{:x}", Sha256::digest(body.as_bytes())) == field(meta, "body_sha256")?,
        "saved body mismatch"
    );
    ensure!(
        doc.as_bytes().get(end) == Some(&b'\n'),
        "invalid terminator"
    );
    let original = &doc.as_bytes()[..=end];
    ensure!(
        format!("{:x}", Sha256::digest(original)) == field(entry, "saved_hash")?,
        "saved file changed"
    );
    Ok((n, doc.len() - original.len()))
}
#[test]
fn saved_document_audit_checks_independent_body_and_identity() -> Result<()> {
    use sha2::{Digest, Sha256};
    let hash = |s: &str| format!("{:x}", Sha256::digest(s.as_bytes()));
    let root = tempfile::tempdir()?;
    let base = root.path().canonicalize()?;
    let state = base.join("state");
    let file = base.join("sample.md");
    let cfg = json!({"root":base,"state":state,"recover_sha256":hash("sample")});
    let body = "文書\n## Canvas\n\n続き\n";
    let doc = format!("---\nzoom_note_id: sample\n---\n\n## Canvas\n\n{body}\n");
    fs::write(&file, &doc)?;
    let mut ledger = json!({"sample":{"path":file,"saved_hash":hash(&doc),"canvas":{"http":200,"empty":false,"body_bytes":body.len(),"body_sha256":hash(body)}}});
    fs::write(&state, ledger.to_string())?;
    assert_eq!(verify_saved(&cfg)?, body.len());
    let extra = "## Local notes\n追加\n";
    fs::write(&file, format!("{doc}{extra}"))?;
    assert!(verify_saved(&cfg).is_err());
    assert_eq!(verify_origin(&cfg)?, (body.len(), extra.len()));
    for changed in [
        doc.replacen("---", " --", 1),
        doc.replace("続き", "変更"),
        doc.trim_end().to_owned(),
    ] {
        fs::write(&file, format!("{changed}{extra}"))?;
        assert!(verify_origin(&cfg).is_err());
    }
    fs::write(&file, &doc)?;
    let duplicate = base.join("copy.md");
    fs::write(&duplicate, &doc)?;
    assert!(verify_saved(&cfg).is_err());
    fs::remove_file(duplicate)?;
    fs::write(&file, doc.replace("続き", "変更"))?;
    assert!(verify_saved(&cfg).is_err());
    fs::write(&file, &doc)?;
    ledger["sample"]["canvas"]["body_sha256"] = json!(hash("other"));
    fs::write(&state, ledger.to_string())?;
    assert!(verify_saved(&cfg).is_err());
    Ok(())
}
pub fn run(args: &[String], c: &Value) -> Result<()> {
    if args == ["--verify-origin"] {
        let (n, extra) = verify_origin(c)?;
        println!(
            "{}",
            json!({"identity_verified":true,"original_verified":true,"file_verified":extra==0,"body_verified":true,"body_bytes":n,"appended_bytes":extra})
        );
        return Ok(());
    }
    if args == ["--verify-saved"] {
        let n = verify_saved(c)?;
        println!(
            "{}",
            json!({"identity_verified":true,"file_verified":true,"body_verified":true,"body_bytes":n})
        );
        return Ok(());
    }

    ensure!(
        args.is_empty()
            || args == ["--apply"]
            || args == ["--dry-run"]
            || args == ["--renew", "--apply"]
            || args == ["--renew", "--check"],
        "bad arguments"
    );
    let renew = args.first().is_some_and(|x| x == "--renew");
    ensure!(
        !renew || c.get("as_of").is_none() && c.get("fixture").is_none(),
        "live renewal only"
    );
    remote::block(sync(c, args.last().is_some_and(|x| x == "--apply"), renew))
}
#[test]
fn notes_format() -> Result<()> {
    let v = json!({"note_name":"[自分用メモ] 12:34 (GMT+9)","transcript":{"items":[{"speaker_id":"a","text":"x"},{"speaker_id":"a","text":"y"},{"speaker_id":"b","text":"z"}]}});
    let f = json!({"created_time":"2025-01-01T23:30:00Z","modified_time":"2025-01-02T00:00:00Z"});
    let text = render(&f, &v, "sample", now(&json!({}))?)?;
    assert!(text.contains("date: 2025-01-02") && text.contains("**a**: xy\n\n**b**: z"));
    assert_eq!(label(val(&v, "note_name"))?, "1234");
    Ok(())
}
#[test]
fn note_metadata_is_not_content() {
    assert!(!has_body(
        &json!({"note_name":"a","transcript":{"items":[{"text":" "}]}})
    ));
    assert!(has_body(&json!({"manual_note_content":"x"})));
    assert!(has_body(&json!({"transcript":{"items":[{"text":"y"}]}})));
    assert_eq!(
        provider_code(br#"{"code":123,"message":"not logged"}"#),
        123
    );
    assert_eq!(provider_code(b"bad"), -1);
}

#[tokio::test]
async fn retry_only_rejected_expansion() -> Result<()> {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        routing::get,
    };
    let app = Router::new()
        .route(
            "/content",
            get(|uri: Uri| async move {
                if uri.query() == Some("include=transcript") {
                    return (StatusCode::BAD_REQUEST, Json(json!({"code":777})));
                }
                assert!(uri.query().is_none());
                (
                    StatusCode::OK,
                    Json(json!({"generated_note_content":"body"})),
                )
            }),
        )
        .route("/private", get(|| async { StatusCode::FORBIDDEN }))
        .route(
            "/missing",
            get(|| async { (StatusCode::BAD_REQUEST, Json(json!({"code":123}))) }),
        );
    let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = sock.local_addr()?;
    let task = tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
    let api = Api {
        client: remote::client()?,
        access: "fixture".into(),
    };
    let url = |p: &str| reqwest::Url::parse(&format!("http://{addr}/{p}?include=transcript"));
    let (doc, code) = api.content(url("content")?).await?;
    assert!(has_body(&doc));
    assert_eq!(code, Some(777));
    assert_eq!(
        api.content(url("missing")?).await?,
        (Value::Null, Some(123))
    );
    assert!(api.content(url("private")?).await.is_err());
    task.abort();
    Ok(())
}
#[test]
fn canvas_recovery_requires_a_pinned_document_and_matching_link() -> Result<()> {
    use sha2::{Digest, Sha256};
    let mut file = json!({"file_id":"sample","file_type":"doc","file_link":"https://example.test/doc","file_name":"example","created_time":"2026-01-01T00:00:00Z","modified_time":"2026-01-01T00:00:00Z"});
    let cfg = json!({"recover_sha256":format!("{:x}",Sha256::digest(b"sample"))});
    let prev = json!({"error":"provider HTTP 400"});
    assert!(recovery(&cfg, &file, &prev));
    assert!(!recovery(&json!({}), &file, &prev));
    assert!(!recovery(
        &cfg,
        &file,
        &json!({"skip":true,"error":"provider HTTP 400"})
    ));
    let (bad, meta) = canvas_result(
        401,
        br#"{"code":4711,"message":"denied docs:read:export"}"#,
        &file,
    );
    assert!(bad.is_null() && meta["missing_export_scope"] == true && meta.get("message").is_none());
    let raw = br#"{"file_content":"a saved body","file_link":"https://example.test/doc"}"#;
    let (body, _) = canvas_result(200, raw, &file);
    assert!(has_body(&body));
    assert!(render(&file, &body, "sample", now(&json!({}))?)?.contains("a saved body"));
    file["file_link"] = json!("other");
    assert!(canvas_result(200, raw, &file).0.is_null());
    file["file_id"] = json!("other");
    assert!(!recovery(&cfg, &file, &prev));
    Ok(())
}

#[test]
fn canvas_link_variants_require_matching_document_and_title() {
    let file = json!({"file_id":"key","file_name":"title","file_link":"https://docs.zoom.us/doc/key?from=list"});
    let mut data = json!({"file_content":"text","file_link":"https://docs.zoom.us/doc/key","file_name":"title"});
    let read = |data: &Value| canvas_result(200, data.to_string().as_bytes(), &file);
    let (content, meta) = read(&data);
    assert_eq!(content["canvas_markdown"], "text");
    assert_eq!(meta["body_bytes"], 4);
    assert!(!meta.to_string().contains("title"));
    for link in [
        "https://docs.zoom.us/doc/other",
        "https://docs.zoom.us.example.org/doc/key",
        "https://docs.zoom.us/doc/key/sub",
        "http://docs.zoom.us/doc/key",
    ] {
        data["file_link"] = json!(link);
        assert!(read(&data).0.is_null());
    }
    data["file_link"] = json!("https://docs.zoom.us/doc/key");
    data["file_name"] = json!("other");
    assert!(read(&data).0.is_null());
}
#[test]
fn verified_canvas_alias_requires_independent_file_identity() {
    let file =
        json!({"file_id":"key","file_name":"title","file_link":"https://docs.zoom.us/doc/key"});
    let raw=br#"{"file_name":"title","file_content":"secret body","file_link":"https://docs.zoom.us/doc/alias"}"#;
    let mut detail = json!({"file_id":"key","file_name":"title","file_type":"doc","file_link":"https://docs.zoom.us/doc/alias"});
    let mut meta = json!({});
    assert!(has_body(&verified_metadata(raw, &file, &detail, &mut meta)));
    assert!(!meta.to_string().contains("secret body"));
    for (k, v) in [
        ("file_id", "unrelated"),
        ("file_name", "other"),
        ("file_type", "folder"),
        ("file_link", "https://docs.zoom.us/doc/unrelated"),
    ] {
        let mut other = detail.clone();
        other[k] = json!(v);
        assert!(verified_metadata(raw, &file, &other, &mut json!({})).is_null());
    }
    detail["file_link"] = json!("https://notzoom.us/doc/alias");
    assert!(verified_metadata(raw, &file, &detail, &mut json!({})).is_null());
}
#[tokio::test]
async fn retry_the_same_listing_page_only_for_gateway_errors() -> Result<()> {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        routing::get,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let app = Router::new().route(
        "/children",
        get(move |uri: Uri, h: HeaderMap| async move {
            assert_eq!(h["authorization"], "Bearer fixture");
            assert_eq!(uri.query(), Some("next_page_token=example"));
            let status = match calls.fetch_add(1, Ordering::SeqCst) {
                0 => StatusCode::GATEWAY_TIMEOUT,
                1 => StatusCode::OK,
                2 => StatusCode::TOO_MANY_REQUESTS,
                _ => StatusCode::UNAUTHORIZED,
            };
            (status, Json(json!({"files":[]})))
        }),
    );
    let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = reqwest::Url::parse(&format!(
        "http://{}/children?next_page_token=example",
        sock.local_addr()?
    ))?;
    let task = tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
    let api = Api {
        client: remote::client()?,
        access: "fixture".into(),
    };
    assert_eq!(api.get(url.clone()).await?["files"], json!([]));
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert!(
        api.get(url.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("429")
    );
    assert!(api.get(url).await.unwrap_err().to_string().contains("401"));
    assert_eq!(count.load(Ordering::SeqCst), 4);
    task.abort();
    Ok(())
}

#[test]
fn disputed_links_require_a_repeat_export_and_an_unchanged_revision() -> Result<()> {
    let file = json!({"file_id":"key","file_type":"doc","file_name":"report","file_link":"https://zoom.us/alias/a","created_time":"2026-01-01T00:00:00Z","modified_time":"2026-01-02T00:00:00Z"});
    let data = json!({"file_name":"report","file_link":"https://zoom.us/alias/b","file_content":"doc\ntext"});
    let raw = serde_json::to_vec(&data)?;
    let verify = |second: &Value, after: &Value| {
        stable_export(&file, &raw, &file, second, after, &mut json!({}))
    };
    let recovered = verify(&data, &file);
    assert!(has_body(&recovered));
    let saved = render(&file, &recovered, "key", now(&json!({}))?)?;
    assert!(saved.contains("doc\ntext") && !saved.contains("alias"));
    for key in [
        "file_id",
        "modified_time",
        "created_time",
        "file_type",
        "file_name",
    ] {
        let mut bad = file.clone();
        bad[key] = json!("other");
        assert!(verify(&data, &bad).is_null());
    }
    for (key, value) in [
        ("file_content", "other"),
        ("file_name", "another"),
        ("file_link", "https://docs.zoom.us/doc/other"),
        ("file_id", "wrong"),
    ] {
        let mut bad = data.clone();
        bad[key] = json!(value);
        assert!(verify(&bad, &file).is_null());
    }
    Ok(())
}
