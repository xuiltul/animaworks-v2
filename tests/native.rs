//! Native integration checks with only synthetic profiles and disposable state.
use anyhow::{Context, Result, ensure};
use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const BIN: &str = env!("CARGO_BIN_EXE_animaworks-v2");

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Result<Self> {
        let path =
            env::temp_dir().join(format!("aw{}", &Uuid::new_v4().simple().to_string()[..14]));
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self(path))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server(Option<Child>);
impl Server {
    fn stop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

fn binary() -> Command {
    let mut c = Command::new(BIN);
    for key in [
        "AW_V2_AUTO",
        "AW_V2_REPORT",
        "AW_V2_READ_ONLY",
        "AW_V2_CONTEXT",
        "AW_V2_LEGACY_WRITES",
        "ANIMAWORKS_DATA_DIR",
    ] {
        c.env_remove(key);
    }
    c
}

fn split_ticket(url: &str) -> Result<(&str, &str)> {
    let (origin, ticket) = url.split_once("/_login#").context("ticket url format")?;
    ensure!(
        origin.starts_with("http://127.0.0.1:"),
        "unexpected ticket origin"
    );
    ensure!(
        ticket.len() >= 16 && ticket.chars().all(|c| c.is_ascii_alphanumeric()),
        "invalid ticket"
    );
    Ok((origin, ticket))
}

fn session_cookie(raw: &str) -> Result<String> {
    let parts = raw.split(';').map(str::trim).collect::<Vec<_>>();
    ensure!(
        parts.first().is_some_and(|p| p.starts_with("aw_v2=")),
        "missing session"
    );
    ensure!(
        parts.iter().any(|p| p.eq_ignore_ascii_case("HttpOnly")),
        "cookie must be HttpOnly"
    );
    ensure!(
        parts
            .iter()
            .any(|p| p.eq_ignore_ascii_case("SameSite=Strict")),
        "cookie must be SameSite=Strict"
    );
    Ok(parts[0].to_string())
}

fn unix_client(state: &Path) -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .unix_socket(state.join("api.sock"))
        .timeout(Duration::from_secs(10))
        .build()?)
}

async fn health(state: &Path) -> Result<Value> {
    let client = unix_client(state)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if state.join("api.sock").exists()
            && let Ok(r) = client
                .get("http://localhost/api/system/health")
                .send()
                .await
            && r.status().is_success()
        {
            return r.json().await.context("health response");
        }
        ensure!(
            Instant::now() < deadline,
            "server did not expose a healthy socket"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn web_socket_health_ticket_and_browser_session() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().join("data");
    let state = tmp.path().join("state");
    let profile = root.join("animas/example");
    fs::create_dir_all(&profile)?;
    fs::write(
        profile.join("status.json"),
        r#"{"model":"test","enabled":true}"#,
    )?;
    fs::write(profile.join("IDENTITY.md"), "You are a test assistant.")?;
    fs::write(root.join("config.json"), r#"{"setup_complete":true}"#)?;
    fs::write(
        root.join("auth.json"),
        r#"{"auth_mode":"password","trust_localhost":false,"owner":{"username":"owner","role":"owner"}}"#,
    )?;

    let child = binary()
        .arg(&root)
        .arg(&state)
        .arg("0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start animaworks-v2")?;
    let mut server = Server(Some(child));

    let health = health(&state).await?;
    assert_eq!(health["status"], "ok");
    assert_eq!(health["runtime"], "rust-v2");
    assert_eq!(health["animas"], 1);
    assert_eq!(health["autonomous_profiles"], 0);

    let private = unix_client(&state)?;
    let ticket_response = private
        .post("http://localhost/api/web/ticket")
        .send()
        .await?;
    assert_eq!(ticket_response.status(), StatusCode::OK);
    let ticket_url = ticket_response.json::<Value>().await?["url"]
        .as_str()
        .context("ticket URL")?
        .to_string();
    let (origin, ticket) = split_ticket(&ticket_url)?;
    let http = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;

    let login_page = http.get(format!("{origin}/_login")).send().await?;
    assert_eq!(login_page.status(), StatusCode::OK);
    assert!(login_page.text().await?.contains("AnimaWorks"));

    let unauth = http.get(format!("{origin}/api/animas")).send().await?;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let missing_ticket = http
        .post(format!("{origin}/_login"))
        .header(header::ORIGIN, origin)
        .send()
        .await?;
    assert_eq!(missing_ticket.status(), StatusCode::UNAUTHORIZED);
    let bad_ticket = http
        .post(format!("{origin}/_login"))
        .header(header::ORIGIN, origin)
        .header("X-AW-Ticket", "not-a-ticket")
        .send()
        .await?;
    assert_eq!(bad_ticket.status(), StatusCode::UNAUTHORIZED);

    let login = http
        .post(format!("{origin}/_login"))
        .header(header::ORIGIN, origin)
        .header("X-AW-Ticket", ticket)
        .send()
        .await?;
    assert_eq!(login.status(), StatusCode::NO_CONTENT);
    let cookie = session_cookie(
        login
            .headers()
            .get(header::SET_COOKIE)
            .context("login cookie")?
            .to_str()?,
    )?;

    let reused = http
        .post(format!("{origin}/_login"))
        .header(header::ORIGIN, origin)
        .header("X-AW-Ticket", ticket)
        .send()
        .await?;
    assert_eq!(reused.status(), StatusCode::UNAUTHORIZED);

    let list = http
        .get(format!("{origin}/api/animas"))
        .header(header::COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(list.status(), StatusCode::OK);
    let animas: Value = list.json().await?;
    ensure!(
        animas
            .as_array()
            .is_some_and(|a| a.iter().any(|p| p["name"] == "example"))
    );

    let wrong_origin = http
        .post(format!("{origin}/api/auth/logout"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "https://example.invalid")
        .send()
        .await?;
    assert_eq!(wrong_origin.status(), StatusCode::FORBIDDEN);
    let missing_origin = http
        .post(format!("{origin}/api/auth/logout"))
        .header(header::COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(missing_origin.status(), StatusCode::FORBIDDEN);
    let cross_site = http
        .get(format!("{origin}/api/animas"))
        .header(header::COOKIE, &cookie)
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await?;
    assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);
    let wrong_host = http
        .get(format!("{origin}/api/animas"))
        .header(header::COOKIE, &cookie)
        .header(header::HOST, "example.invalid")
        .send()
        .await?;
    assert_eq!(wrong_host.status(), StatusCode::FORBIDDEN);

    let still_authenticated = http
        .get(format!("{origin}/api/animas"))
        .header(header::COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(still_authenticated.status(), StatusCode::OK);

    let logout = http
        .post(format!("{origin}/api/auth/logout"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, origin)
        .send()
        .await?;
    assert_eq!(logout.status(), StatusCode::OK);
    assert_eq!(logout.json::<Value>().await?["status"], "ok");

    let after_logout = http
        .get(format!("{origin}/api/animas"))
        .header(header::COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(after_logout.status(), StatusCode::UNAUTHORIZED);
    server.stop();
    Ok(())
}

#[test]
fn bridge_prevents_twelve_duplicate_claims_and_replay() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().join("data");
    let profile = root.join("animas/test");
    fs::create_dir_all(&profile)?;
    fs::write(profile.join("status.json"), r#"{"model":"test"}"#)?;
    let cron = "## smoke\nschedule: * * * * *\ntype: command\ncommand: printf RECEIPT";
    fs::write(profile.join("cron.md"), cron)?;
    let root = fs::canonicalize(root)?;
    let root_arg = root.to_str().context("root path")?;

    let plan = binary().args(["bridge", "plan", root_arg]).output()?;
    assert!(
        plan.status.success(),
        "bridge plan failed: {}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let plan: Value = serde_json::from_slice(&plan.stdout)?;
    let jobs = plan.as_array().context("plan array")?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["owner"], "test");
    assert_eq!(jobs[0]["name"], "smoke");
    assert_eq!(jobs[0]["kind"], "command");
    assert_eq!(jobs[0]["schedule"], "* * * * *");
    let digest = jobs[0]["digest"].as_str().context("job digest")?;

    let run_dir = root.join("run/cron-v2");
    fs::create_dir_all(&run_dir)?;
    fs::write(run_dir.join("approved"), format!("{digest}\n"))?;

    let payload = json!({
        "name": "smoke",
        "type": "command",
        "schedule": "* * * * *",
        "command": "printf RECEIPT",
    })
    .to_string();
    // Avoid crossing a minute boundary while the claim wave validates the schedule.
    let second = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() % 60;
    if second >= 57 {
        std::thread::sleep(Duration::from_secs(60 - second));
    }

    let mut children = Vec::new();
    for _ in 0..12 {
        children.push(
            binary()
                .args(["bridge", "claim", root_arg, "test"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        );
    }
    for child in &mut children {
        child
            .stdin
            .as_mut()
            .context("claim stdin")?
            .write_all(payload.as_bytes())?;
        child.stdin.take();
    }
    let mut claims = Vec::new();
    for child in children {
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "claim failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        claims.push(String::from_utf8(out.stdout)?.trim().to_string());
    }
    assert_eq!(
        claims.iter().filter(|c| c.as_str() == "duplicate").count(),
        11,
        "claims: {claims:?}"
    );
    let claim = claims
        .into_iter()
        .find(|c| c != "duplicate")
        .context("one winning claim")?;
    assert_eq!(claim.len(), 32);
    assert!(claim.chars().all(|c| c.is_ascii_alphanumeric()));

    let exec = || {
        binary()
            .args(["bridge", "exec", root_arg, "test", &claim])
            .output()
    };
    let first = exec()?;
    assert!(
        first.status.success(),
        "first exec failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(first.stdout, b"RECEIPT");
    let replay = exec()?;
    assert!(!replay.status.success(), "replay of a claim must fail");

    let finish = binary()
        .args(["bridge", "finish", root_arg, &claim, "done"])
        .output()?;
    assert!(
        finish.status.success(),
        "finish failed: {}",
        String::from_utf8_lossy(&finish.stderr)
    );
    Ok(())
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn parses_ticket_and_strict_cookie() -> Result<()> {
        let (origin, ticket) =
            split_ticket("http://127.0.0.1:18502/_login#0123456789abcdef0123456789abcdef")?;
        assert_eq!(origin, "http://127.0.0.1:18502");
        assert_eq!(ticket.len(), 32);
        assert!(split_ticket("https://example.invalid/_login#abc").is_err());
        assert_eq!(
            session_cookie("aw_v2=abc; Path=/; HttpOnly; SameSite=Strict; Max-Age=3600")?,
            "aw_v2=abc"
        );
        assert!(session_cookie("aw_v2=abc; Path=/").is_err());
        Ok(())
    }
}
