//! Owner socket only. Neither the requested URL nor the sender credential
//! can be provided by the caller. Claims survive crashes and partial replies.
use super::*;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    actor: String,
    targets: Vec<String>,
    actions: Vec<String>,
    credential: [String; 3],
}
#[derive(Deserialize, serde::Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Input {
    action: String,
    target: String,
    #[serde(default)]
    number: u64,
    #[serde(default)]
    source: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    head: String,
    #[serde(default)]
    base: String,
    #[serde(default)]
    page: u32,
    #[serde(default)]
    request_id: String,
}
// Existing single-route files stay valid. The caller never chooses an identity.
fn select_route(bytes: &[u8], input: &Input) -> Result<Route> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Config {
        One(Route),
        Many(Vec<Route>),
    }
    let routes = match serde_json::from_slice(bytes)? {
        Config::One(r) => vec![r],
        Config::Many(routes) => routes,
    };
    let mut matches = routes
        .into_iter()
        .filter(|r| r.targets.contains(&input.target) && r.actions.contains(&input.action));
    let route = matches.next().context("no matching route")?;
    ensure!(matches.next().is_none(), "ambiguous route");
    Ok(route)
}
fn digits(s: &str) -> bool {
    !s.is_empty() && s.len() <= 24 && s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0')
}
fn repo(s: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.len() <= 100
            && !p.starts_with('.')
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    s.split_once('/').is_some_and(|(a, b)| part(a) && part(b))
}
fn id(v: &Value) -> Result<String> {
    let s = v
        .as_str()
        .map(String::from)
        .or_else(|| v.as_u64().map(|n| n.to_string()))
        .context("id")?;
    ensure!(digits(&s), "invalid id");
    Ok(s)
}
fn authorize(p: &Profile, svc: &str, r: &Route, i: &Input) -> Result<bool> {
    ensure!(
        p.enabled && r.targets.contains(&i.target) && r.actions.contains(&i.action),
        "unapproved operation"
    );
    let (permission, write) = match (svc, i.action.as_str()) {
        ("chatwork", "messages") => ("messages", false),
        ("chatwork", "reply" | "send") => ("send", true),
        ("github", "issues" | "pulls" | "comments" | "runs" | "repo") => ("issues", false),
        ("github", "comment") => ("comment", true),
        ("github", "create-issue" | "create-pr") => (i.action.as_str(), true),
        _ => anyhow::bail!("unknown action"),
    };
    ensure!(
        if svc == "github" {
            repo(&i.target)
        } else {
            digits(&i.target)
        },
        "invalid destination"
    );
    ensure!(
        digits(&r.actor) && (1..=1000).contains(&i.page.max(1)),
        "invalid account or page"
    );
    if write {
        ensure!(
            data::valid(&i.request_id)
                && !i.body.trim().is_empty()
                && i.body.len() <= 32000
                && i.title.len() <= 256,
            "invalid write"
        );
        if svc == "chatwork" {
            // Only the checked parent may supply a reply address. Otherwise a
            // send could bypass a denied reply or duplicate a verified one.
            ensure!(
                !i.body.split('[').skip(1).any(|tag| {
                    tag.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("rp"))
                        && tag[2..].starts_with(char::is_whitespace)
                }),
                "use the reply action with a source message"
            );
        }
        match i.action.as_str() {
            "reply" => ensure!(digits(&i.source), "missing parent"),
            "create-issue" | "create-pr" => ensure!(!i.title.trim().is_empty(), "missing title"),
            _ => {}
        }
        if i.action == "create-pr" {
            for branch in [&i.head, &i.base] {
                ensure!(
                    !branch.is_empty()
                        && branch.len() < 256
                        && !branch.contains("..")
                        && branch
                            .bytes()
                            .all(|x| x.is_ascii_alphanumeric() || b"-_/.".contains(&x)),
                    "invalid branch"
                )
            }
        }
    }
    if matches!(i.action.as_str(), "comments" | "comment") {
        ensure!(i.number > 0, "issue required")
    }
    policy::external(p, svc, permission, write)?;
    if permission != i.action {
        policy::external(p, svc, &i.action, write)?
    }
    Ok(write)
}
fn fingerprint(svc: &str, actor: &str, i: &Input) -> String {
    let mut key = i.clone();
    key.request_id.clear();
    key.page = 0;
    if svc == "github" {
        key.target.make_ascii_lowercase()
    }
    format!(
        "{:x}",
        Sha256::digest(
            json!([
                svc,
                actor,
                key.action,
                key.target,
                match key.action.as_str() {
                    "reply" => json!([key.source, key.body]),
                    "comment" => json!([key.number, key.body]),
                    "create-pr" => json!([key.title, key.body, key.head, key.base]),
                    "create-issue" => json!([key.title, key.body]),
                    _ => json!(key.body),
                }
            ])
            .to_string()
        )
    )
}
fn claim(db: &Connection, name: &str, key: &str, fp: &str) -> Result<Option<Value>> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS external_receipts(owner TEXT,request TEXT,hash TEXT UNIQUE,remote TEXT,PRIMARY KEY(owner,request))")?;
    if db.execute(
        "INSERT OR IGNORE INTO external_receipts(owner,request,hash) VALUES(?,?,?)",
        params![name, key, fp],
    )? == 1
    {
        return Ok(None);
    }
    let row = db
        .query_row(
            "SELECT hash,remote FROM external_receipts WHERE owner=? AND request=?",
            params![name, key],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()?
        .context("duplicate write")?;
    ensure!(row.0 == fp, "request reused");
    Ok(Some(
        json!({"status":if row.1.is_some(){"verified"}else{"uncertain"},"id":row.1,"duplicate":true}),
    ))
}
#[derive(Debug, Clone, Copy)]
enum Failure {
    Credential,
    Transport,
    Throttled,
    Rejected,
    Invalid,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "external {self:?}")
    }
}
impl std::error::Error for Failure {}
fn status(err: &anyhow::Error) -> StatusCode {
    match err.downcast_ref::<Failure>() {
        Some(Failure::Credential) => StatusCode::SERVICE_UNAVAILABLE,
        Some(Failure::Transport) => StatusCode::GATEWAY_TIMEOUT,
        Some(Failure::Throttled) => StatusCode::TOO_MANY_REQUESTS,
        Some(Failure::Rejected) => StatusCode::FAILED_DEPENDENCY,
        Some(Failure::Invalid) => StatusCode::BAD_GATEWAY,
        None => StatusCode::FORBIDDEN,
    }
}
struct Provider {
    client: reqwest::Client,
    url: String,
    github: bool,
    key: String,
}
impl Provider {
    fn request(&self, path: &str, write: bool) -> reqwest::RequestBuilder {
        let url = format!("{}{path}", self.url);
        let req = if write {
            self.client.post(url)
        } else {
            self.client.get(url)
        };
        if self.github {
            req.bearer_auth(&self.key)
        } else {
            req.header("X-ChatWorkToken", &self.key)
        }
    }
    async fn call(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let mut r = req.send().await.map_err(|_| Failure::Transport)?;
        if !r.status().is_success() {
            return Err(match r.status() {
                StatusCode::TOO_MANY_REQUESTS => Failure::Throttled,
                StatusCode::BAD_GATEWAY
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::GATEWAY_TIMEOUT => Failure::Transport,
                _ => Failure::Rejected,
            }
            .into());
        }

        if r.status() == StatusCode::NO_CONTENT {
            return Ok(json!([]));
        }
        let mut b = vec![];
        while let Some(part) = r.chunk().await.map_err(|_| Failure::Transport)? {
            if b.len() + part.len() > 8 << 20 {
                return Err(Failure::Invalid.into());
            }
            b.extend_from_slice(&part)
        }
        Ok(serde_json::from_slice(&b).map_err(|_| Failure::Invalid)?)
    }
    async fn get(&self, path: &str) -> Result<Value> {
        let result = self.call(self.request(path, false)).await;
        if matches!(
            result
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<Failure>()),
            Some(Failure::Transport)
        ) {
            tokio::time::sleep(Duration::from_millis(250)).await;
            return self.call(self.request(path, false)).await;
        }
        result
    }
    async fn actor(&self) -> Result<String> {
        if self.github {
            id(&self.get("/user").await?["id"])
        } else {
            id(&self.get("/me").await?["account_id"])
        }
    }
    async fn read(&self, i: &Input) -> Result<Value> {
        let n = i.number;
        let repo = format!("/repos/{}", i.target);
        let page = format!("?per_page=100&page={}", i.page.max(1));
        let path = match i.action.as_str() {
            "messages" => format!("/rooms/{}/messages?force=1", i.target),
            "repo" => repo,
            "issues" | "pulls" if n > 0 => format!("{repo}/{}/{n}", i.action),
            "issues" | "pulls" => format!("{repo}/{}{page}&state=all", i.action),
            "comments" => format!("{repo}/issues/{n}/comments{page}"),
            "runs" if n > 0 => format!("{repo}/actions/runs/{n}"),
            "runs" => format!("{repo}/actions/runs{page}"),
            _ => anyhow::bail!("unsupported read"),
        };
        self.get(&path).await
    }
    #[cfg(test)]
    async fn write(&self, i: &Input, actor: &str) -> Result<String> {
        self.deliver(i, actor, None, |_| Ok(())).await
    }
    async fn deliver(
        &self,
        i: &Input,
        actor: &str,
        pending: Option<String>,
        remember: impl FnOnce(&str) -> Result<()>,
    ) -> Result<String> {
        if let Some(remote) = &pending {
            ensure!(digits(remote), "invalid pending receipt");
        }
        if !self.github {
            let base = format!("/rooms/{}/messages", i.target);
            let body = if i.action == "reply" {
                let parent = self.get(&format!("{base}/{}", i.source)).await?;
                ensure!(id(&parent["message_id"])? == i.source, "wrong parent");
                let sender = id(&parent["account"]["account_id"])?;
                format!("[rp aid={sender} to={}-{}]\n{}", i.target, i.source, i.body)
            } else {
                i.body.clone()
            };
            let mid = if let Some(mid) = pending {
                mid
            } else {
                let result = self
                    .call(self.request(&base, true).form(&[("body", &body)]))
                    .await?;
                let mid = id(&result["message_id"])?;
                remember(&mid)?;
                mid
            };
            let check = self.get(&format!("{base}/{mid}")).await?;
            ensure!(
                id(&check["message_id"])? == mid
                    && id(&check["account"]["account_id"])? == actor
                    && check["body"] == body,
                "unconfirmed message"
            );
            return Ok(mid);
        }
        let base = format!("/repos/{}", i.target);
        let (post, read, body) = match i.action.as_str() {
            "comment" => (
                format!("issues/{}/comments", i.number),
                "issues/comments",
                json!({"body":i.body}),
            ),
            "create-issue" => (
                "issues".into(),
                "issues",
                json!({"body":i.body,"title":i.title}),
            ),
            "create-pr" => (
                "pulls".into(),
                "pulls",
                json!({"body":i.body,"title":i.title,"head":i.head,"base":i.base}),
            ),
            _ => anyhow::bail!("unsupported write"),
        };
        let field = if i.action == "comment" {
            "id"
        } else {
            "number"
        };
        let rid = if let Some(rid) = pending {
            rid
        } else {
            let res = self
                .call(self.request(&format!("{base}/{post}"), true).json(&body))
                .await?;
            let rid = id(&res[field])?;
            remember(&rid)?;
            rid
        };
        let check = self.get(&format!("{base}/{read}/{rid}")).await?;
        ensure!(
            id(&check[field])? == rid
                && id(&check["user"]["id"])? == actor
                && check["body"] == i.body,
            "unconfirmed write"
        );
        if field == "number" {
            ensure!(check["title"] == i.title, "title mismatch");
            if i.action == "create-issue" {
                ensure!(
                    check.get("pull_request").is_none(),
                    "unexpected pull request"
                )
            }
        } else {
            let expected = format!("https://api.github.com{base}/issues/{}", i.number);
            ensure!(
                check["issue_url"]
                    .as_str()
                    .is_some_and(|url| url.eq_ignore_ascii_case(&expected)),
                "comment attached to another issue"
            )
        }

        if i.action == "create-pr" {
            ensure!(
                check["head"]["ref"] == i.head
                    && check["base"]["ref"] == i.base
                    && ["head", "base"]
                        .iter()
                        .all(|side| check[*side]["repo"]["full_name"]
                            .as_str()
                            .is_some_and(|name| name.eq_ignore_ascii_case(&i.target))),
                "branch mismatch"
            )
        }
        Ok(rid)
    }
}

pub(crate) async fn credential(reference: &[String; 3]) -> Result<String> {
    ensure!(
        reference.iter().all(|s| data::valid(s)),
        "invalid reference"
    );
    let home = PathBuf::from(std::env::var_os("HOME").context("home")?);
    let mut cmd = tokio::process::Command::new(home.join(".local/bin/opsa"));
    cmd.env_clear()
        .env("HOME", &home)
        .env(
            "PATH",
            format!(
                "{}/.local/bin:/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin",
                home.display()
            ),
        )
        .args([
            "read",
            "--no-newline",
            &format!("op://{}", reference.join("/")),
        ])
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    tokio::time::timeout(Duration::from_secs(20), read_credential(&mut cmd))
        .await
        .context(Failure::Credential)?
}

// Retry the local credential read only. No provider request or job has started.
// Keep both attempts within the original deadline and never log CLI output.
async fn read_credential(cmd: &mut tokio::process::Command) -> Result<String> {
    let mut out = cmd.output().await.context(Failure::Credential)?;
    if !out.status.success()
        && out.stdout.is_empty()
        && [
            "socket is not connected",
            "connection reset by peer",
            "i/o timeout",
        ]
        .iter()
        .any(|m| out.stderr.windows(m.len()).any(|w| w == m.as_bytes()))
    {
        tokio::time::sleep(Duration::from_millis(400)).await;
        out = cmd.output().await.context(Failure::Credential)?;
    }
    if !out.status.success() || out.stdout.is_empty() {
        return Err(Failure::Credential.into());
    }
    String::from_utf8(out.stdout).context(Failure::Credential)
}
#[cfg(test)]
#[tokio::test]
async fn retry_only_transient_empty_credential_reads() -> Result<()> {
    let d = tempfile::tempdir()?;
    for (cause, partial, attempts) in [
        ("socket is not connected", "", 2),
        ("permission denied", "", 1),
        ("i/o timeout", "partial", 1),
        ("connection reset by peer", "", 2),
    ] {
        let log = d.path().join("attempts");
        fs::write(&log, "")?;
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(r#"printf x >> "$1"; printf %s "$2" >&2; printf %s "$3"; exit 1"#)
            .arg("fixture")
            .arg(&log)
            .arg(cause)
            .arg(partial);
        let err = read_credential(&mut cmd).await.unwrap_err();
        assert_eq!(status(&err), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!err.to_string().contains(cause));
        assert_eq!(fs::metadata(log)?.len(), attempts);
    }
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(r#"if test -e "$1"; then printf fixture; else touch "$1"; echo 'i/o timeout' >&2; exit 1; fi"#)
        .arg("fixture").arg(d.path().join("retry"));
    assert_eq!(read_credential(&mut cmd).await?, "fixture");
    Ok(())
}
async fn run(a: Shared, name: &str, svc: &str, i: &Input) -> Result<Value> {
    ensure!(
        data::valid(name) && matches!(svc, "github" | "chatwork"),
        "invalid subject"
    );
    let load = || -> Result<(Route, bool)> {
        let p = a
            .current(name)
            .map_err(|_| anyhow::anyhow!("unknown profile"))?;
        ensure!(!control::paused(&a, name), "paused");
        let path = a.state.join(format!("external-{name}-{svc}.json"));
        let r = select_route(&native::private(&path, 65536)?, i)?;
        let write = authorize(&p, svc, &r, i)?;
        ensure!(
            !write || (!read_only() && !legacy_live(&a.root)),
            "write disabled"
        );
        Ok((r, write))
    };
    let (r, write) = load()?;
    let key = credential(&r.credential).await?;
    let github = svc == "github";
    let api = Provider {
        client: reqwest::Client::builder()
            .user_agent("animaworks-v2")
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()?,
        url: if github {
            "https://api.github.com"
        } else {
            "https://api.chatwork.com/v2"
        }
        .into(),
        github,
        key,
    };
    ensure!(api.actor().await? == r.actor, "credential mismatch");
    let (again, current) = load()?;
    ensure!(
        again.actor == r.actor && again.credential == r.credential && write == current,
        "changed route"
    );
    if !write {
        return api.read(i).await;
    }
    deliver_once(&a.db, &api, name, &r.actor, i).await
}

// Persist only the provider ID between POST and GET. A missing ID is ambiguous
// after a crash. Neither a missing ID nor a failed readback permits another POST.
async fn deliver_once(
    db: &Mutex<Connection>,
    api: &Provider,
    name: &str,
    actor: &str,
    i: &Input,
) -> Result<Value> {
    let svc = if api.github { "github" } else { "chatwork" };
    let fp = fingerprint(svc, actor, i);
    let pending = {
        let conn = db.lock().unwrap();
        conn.execute_batch("CREATE TABLE IF NOT EXISTS external_pending(hash TEXT PRIMARY KEY, remote TEXT NOT NULL)")?;
        if let Some(receipt) = claim(&conn, name, &i.request_id, &fp)? {
            if receipt["status"] == "verified" {
                return Ok(receipt);
            }
            let Some(id) = conn
                .query_row(
                    "SELECT remote FROM external_pending WHERE hash=?",
                    [&fp],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            else {
                return Ok(receipt);
            };
            Some(id)
        } else {
            None
        }
    };
    let duplicate = pending.is_some();
    let remember = |remote: &str| -> Result<()> {
        db.lock().unwrap().execute(
            "INSERT INTO external_pending(hash,remote) VALUES(?,?)",
            params![fp, remote],
        )?;
        Ok(())
    };
    let Ok(remote) = api.deliver(i, actor, pending, remember).await else {
        return Ok(json!({"status":"uncertain","duplicate":duplicate}));
    };
    let mut conn = db.lock().unwrap();
    let tx = conn.transaction()?;
    ensure!(tx.execute("UPDATE external_receipts SET remote=? WHERE owner=? AND request=? AND hash=? AND (remote IS NULL OR remote=?)",params![remote,name,i.request_id,fp,remote])?==1,"receipt");
    tx.execute("DELETE FROM external_pending WHERE hash=?", [fp])?;
    tx.commit()?;
    Ok(json!({"status":"verified","id":remote,"duplicate":duplicate}))
}
pub async fn handle(
    State(a): State<Shared>,
    Path((name, svc)): Path<(String, String)>,
    Json(i): Json<Input>,
) -> Api {
    run(a, &name, &svc, &i)
        .await
        .map(Json)
        .map_err(|e| status(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Form, extract::Request};
    use std::sync::atomic::{AtomicUsize, Ordering};
    fn input() -> Input {
        serde_json::from_value(
            json!({"target":"123","action":"reply","source":"42","body":"ok","request_id":"once"}),
        )
        .unwrap()
    }
    #[test]
    fn policy_and_target_both_required() -> Result<()> {
        let d = tempfile::tempdir()?;
        let path = d.path().join("animas/alpha");
        fs::create_dir_all(&path)?;
        let mut p: Profile = serde_json::from_value(json!({"model":"test"}))?;
        p.dir = path.clone();
        p.name = "alpha".into();
        let mut r: Route = serde_json::from_value(
            json!({"actor":"1","targets":["123"],"actions":["reply","comment"],"credential":["v","i","f"]}),
        )?;
        let mut i = input();
        let policy = |allow: Value, deny: Value| {
            fs::write(path.join("permissions.json"),json!({"commands":{},"external_tools":{"allow_all":true,"allow":allow,"deny":deny}}).to_string())
        };
        policy(json!([]), json!([]))?;
        assert!(authorize(&p, "chatwork", &r, &i).is_err());
        policy(json!(["chatwork_send"]), json!([]))?;
        assert!(authorize(&p, "chatwork", &r, &i)?);
        r.actions.push("send".into());
        for action in ["send", "reply"] {
            i.action = action.into();
            i.body = "[info]ordinary text[/info]".into();
            assert!(authorize(&p, "chatwork", &r, &i)?);
            for tag in ["[rp aid=7 to=123-42]", "text\n[RP\taid=7 to=123-42]"] {
                i.body = tag.into();
                assert!(authorize(&p, "chatwork", &r, &i).is_err());
            }
        }
        i = input();
        i.target = "999".into();
        assert!(authorize(&p, "chatwork", &r, &i).is_err());
        i.target = "123".into();
        policy(json!(["chatwork_send"]), json!(["chatwork_reply"]))?;
        assert!(authorize(&p, "chatwork", &r, &i).is_err());
        i.action = "comment".into();
        i.target = "org/project".into();
        i.number = 12;
        r.targets.push(i.target.clone());
        assert!(authorize(&p, "github", &r, &i).is_err());
        policy(json!(["github_comment"]), json!([]))?;
        assert!(authorize(&p, "github", &r, &i)?);
        p.enabled = false;
        assert!(authorize(&p, "github", &r, &i).is_err());
        for s in ["../bad", "a/b?", "a/b/c", "org/%2e", "a/."] {
            assert!(!repo(s))
        }
        Ok(())
    }
    #[test]
    fn parallel_claim_and_restart() -> Result<()> {
        let d = tempfile::tempdir()?;
        let path = d.path().join("receipts");
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let joins: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let db = Connection::open(path).unwrap();
                    barrier.wait();
                    claim(&db, "alpha", "key", "fp").unwrap()
                })
            })
            .collect();
        let results: Vec<_> = joins.into_iter().map(|x| x.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|x| x.is_none()).count(), 1);
        let db = Connection::open(&path)?;
        assert_eq!(
            claim(&db, "alpha", "key", "fp")?.unwrap()["status"],
            "uncertain"
        );
        assert!(claim(&db, "alpha", "other", "fp").is_err());
        assert!(claim(&db, "alpha", "key", "new").is_err());
        db.execute("UPDATE external_receipts SET remote='4'", [])?;
        assert_eq!(claim(&db, "alpha", "key", "fp")?.unwrap()["id"], "4");
        let mut i = input();
        let fp = fingerprint("chatwork", "1", &i);
        i.request_id = "changed".into();
        i.number = 42;
        assert_eq!(fp, fingerprint("chatwork", "1", &i));
        Ok(())
    }
    #[tokio::test]
    async fn verify_recipient_and_receipt() -> Result<()> {
        let count = Arc::new(AtomicUsize::new(0));
        let posts = count.clone();
        let app=Router::new()
 .route("/me",get(||async{Json(json!({"account_id":1}))}))
 .route("/rooms/123/messages/42",get(||async{Json(json!({"message_id":"42","account":{"account_id":9}}))}))
 .route("/rooms/123/messages",post(move|Form(data):Form<BTreeMap<String,String>>|async move{
 assert_eq!(data["body"],"[rp aid=9 to=123-42]\nok");posts.fetch_add(1,Ordering::Relaxed);Json(json!({"message_id":"43"}))
 }).get(||async{Json(json!([{"message_id":"42"}]))}))
 .route("/rooms/123/messages/43",get(||async{Json(json!({"message_id":"43","account":{"account_id":1},"body":"[rp aid=9 to=123-42]\nok"}))}))
 .route("/repos/org/project/issues/5/comments",post(|Json(v):Json<Value>|async move{assert_eq!(v["body"],"ok");Json(json!({"id":8}))}))
 .route("/repos/org/project/issues/comments/8",get(|_:Request|async{Json(json!({"id":8,"body":"ok","user":{"id":1},"issue_url":"https://api.github.com/repos/org/project/issues/5"}))}));
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", sock.local_addr()?);
        let task = tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
        let mut api = Provider {
            url,
            client: reqwest::Client::builder().no_proxy().build()?,
            key: "test".into(),
            github: false,
        };
        let mut i = input();
        assert_eq!(api.actor().await?, "1");
        assert_eq!(api.write(&i, "1").await?, "43");
        assert_eq!(count.load(Ordering::Relaxed), 1);
        i.action = "messages".into();
        assert_eq!(api.read(&i).await?[0]["message_id"], "42");
        api.github = true;
        i.action = "comment".into();
        i.number = 5;
        i.target = "org/project".into();
        assert_eq!(api.write(&i, "1").await?, "8");
        assert!(api.write(&i, "2").await.is_err());
        task.abort();
        Ok(())
    }
    #[tokio::test]
    async fn transient_read_retries_but_posts_are_never_replayed() -> Result<()> {
        let reads = Arc::new(AtomicUsize::new(0));
        let attempts = reads.clone();
        let writes = Arc::new(AtomicUsize::new(0));
        let posts = writes.clone();
        let app = Router::new()
            .route(
                "/test",
                get(move || async move {
                    if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                        (StatusCode::SERVICE_UNAVAILABLE, "")
                    } else {
                        (StatusCode::OK, "[]")
                    }
                })
                .post(move || async move {
                    posts.fetch_add(1, Ordering::Relaxed);
                    StatusCode::BAD_GATEWAY
                }),
            )
            .route("/limit", get(|| async { StatusCode::TOO_MANY_REQUESTS }))
            .route(
                "/denied",
                get(|| async { (StatusCode::FORBIDDEN, "private detail") }),
            );
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let api = Provider {
            url: format!("http://{}", sock.local_addr()?),
            client: reqwest::Client::builder().no_proxy().build()?,
            github: false,
            key: "test".into(),
        };
        let task = tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
        assert_eq!(api.get("/test").await?, json!([]));
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert_eq!(
            status(&api.call(api.request("/test", true)).await.unwrap_err()),
            StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(writes.load(Ordering::Relaxed), 1);
        assert_eq!(
            status(&api.get("/limit").await.unwrap_err()),
            StatusCode::TOO_MANY_REQUESTS
        );
        let e = api.get("/denied").await.unwrap_err();
        assert_eq!(status(&e), StatusCode::FAILED_DEPENDENCY);
        assert!(!e.to_string().contains("private detail"));
        assert_eq!(status(&anyhow::anyhow!("local")), StatusCode::FORBIDDEN);
        task.abort();
        Ok(())
    }
    #[test]
    fn target_and_action_must_select_one_identity() -> Result<()> {
        let a = json!({"actor":"1","targets":["123"],"actions":["messages"],"credential":["vault","first","field"]});
        let b = json!({"actor":"2","targets":["123","124"],"actions":["reply"],"credential":["vault","second","field"]});
        let routes = serde_json::to_vec(&json!([a, b]))?;
        let mut i = input();
        assert_eq!(select_route(&serde_json::to_vec(&b)?, &i)?.actor, "2");
        assert_eq!(select_route(&routes, &i)?.actor, "2");
        assert!(select_route(&serde_json::to_vec(&json!([b, b]))?, &i).is_err());
        i.action = "messages".into();
        assert_eq!(select_route(&routes, &i)?.actor, "1");
        i.target = "124".into();
        assert!(select_route(&routes, &i).is_err());
        assert!(
            serde_json::from_value::<Input>(json!({"target":"123","action":"reply","actor":"2"}))
                .is_err()
        );
        Ok(())
    }
    #[tokio::test]
    async fn creation_checks_the_returned_object_and_parent() -> Result<()> {
        let app=Router::new()
 .route("/repos/org/project/issues",post(|Json(v):Json<Value>|async move{
 assert_eq!(v,json!({"body":"ok","title":"title"}));Json(json!({"number":7}))}))
 .route("/repos/org/project/issues/7",get(||async{Json(json!({"number":7,"title":"title","body":"ok","user":{"id":1}}))}))
 .route("/repos/org/project/pulls",post(|Json(v):Json<Value>|async move{
 assert_eq!(v["base"],"main");Json(json!({"number":9}))}))
 .route("/repos/org/project/pulls/9",get(||async{Json(json!({"number":9,"title":"title","body":"ok","user":{"id":1},"head":{"ref":"feature","repo":{"full_name":"org/project"}},"base":{"ref":"main","repo":{"full_name":"org/project"}}}))}))
 .route("/repos/org/project/issues/7/comments",post(||async{Json(json!({"id":3}))}))
 .route("/repos/org/project/issues/comments/3",get(||async{Json(json!({"id":3,"body":"ok","user":{"id":1},"issue_url":"https://api.github.com/repos/org/project/issues/8"}))}));
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let api = Provider {
            url: format!("http://{}", sock.local_addr()?),
            client: reqwest::Client::builder().no_proxy().build()?,
            key: "test".into(),
            github: true,
        };
        let task = tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
        let mut i = input();
        i.target = "org/project".into();
        i.action = "create-issue".into();
        i.title = "title".into();
        assert_eq!(api.write(&i, "1").await?, "7");
        i.action = "create-pr".into();
        i.head = "feature".into();
        i.base = "main".into();
        assert_eq!(api.write(&i, "1").await?, "9");
        i.head = "other".into();
        assert!(api.write(&i, "1").await.is_err());
        i.action = "comment".into();
        i.number = 7;
        assert!(api.write(&i, "1").await.is_err());
        task.abort();
        Ok(())
    }
    #[tokio::test]
    async fn recover_remote_ids_after_restart_without_reposting() -> Result<()> {
        for github in [true, false] {
            let mut i = input();
            let (post_path, get_path, receipt, matched) = if github {
                i.target = "org/project".into();
                i.action = "comment".into();
                i.number = 7;
                (
                    "/repos/org/project/issues/7/comments",
                    "/repos/org/project/issues/comments/43",
                    json!({"id":43}),
                    json!({"id":43,"body":"ok","user":{"id":1},"issue_url":"https://api.github.com/repos/org/project/issues/7"}),
                )
            } else {
                (
                    "/rooms/123/messages",
                    "/rooms/123/messages/43",
                    json!({"message_id":"43"}),
                    json!({"message_id":"43","account":{"account_id":1},"body":"[rp aid=9 to=123-42]\nok"}),
                )
            };
            let count = Arc::new(AtomicUsize::new(0));
            let posts = count.clone();
            let reads = Arc::new(AtomicUsize::new(0));
            let gets = reads.clone();
            let app = Router::new()
                .route(
                    "/rooms/123/messages/42",
                    get(|| async { Json(json!({"message_id":"42","account":{"account_id":9}})) }),
                )
                .route(
                    post_path,
                    post(move || {
                        posts.fetch_add(1, Ordering::Relaxed);
                        let obj = receipt.clone();
                        async move { Json(obj) }
                    }),
                )
                .route(
                    get_path,
                    get(move || {
                        let mut obj = matched.clone();
                        let n = gets.fetch_add(1, Ordering::Relaxed);
                        async move {
                            if n == 0 {
                                return (StatusCode::NOT_FOUND, Json(Value::Null));
                            }
                            if n == 1 {
                                obj["body"] = json!("wrong");
                            }
                            (StatusCode::OK, Json(obj))
                        }
                    }),
                );
            let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let api = Provider {
                url: format!("http://{}", sock.local_addr()?),
                client: reqwest::Client::builder().no_proxy().build()?,
                key: "test".into(),
                github,
            };
            let task = tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("db");
            let open = || Connection::open(&path).map(Mutex::new);
            assert_eq!(
                deliver_once(&open()?, &api, "alpha", "1", &i).await?["status"],
                "uncertain"
            );
            let db = open()?;
            assert!(deliver_once(&db, &api, "other", "1", &i).await.is_err());
            let mut changed = i.clone();
            changed.body = "changed".into();
            assert!(
                deliver_once(&db, &api, "alpha", "1", &changed)
                    .await
                    .is_err()
            );
            assert_eq!(
                deliver_once(&db, &api, "alpha", "1", &i).await?["status"],
                "uncertain"
            );
            let expected = json!({"status":"verified","id":"43","duplicate":true});
            for _ in 0..2 {
                assert_eq!(
                    deliver_once(&open()?, &api, "alpha", "1", &i).await?,
                    expected
                );
            }
            assert_eq!(count.load(Ordering::Relaxed), 1);
            assert_eq!(reads.load(Ordering::Relaxed), 3);
            assert_eq!(
                db.lock()
                    .unwrap()
                    .query_row("SELECT count(*) FROM external_pending", [], |r| r
                        .get::<_, usize>(0))?,
                0
            );
            task.abort();
        }
        Ok(())
    }
}
