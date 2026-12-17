// The transport starts a dedicated Chrome process over a private pipe.
// No debugging listener, shared profile or credentials in process arguments.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
    time::{sleep, timeout},
};
struct Pipe {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    session: Value,
    id: u64,
}
impl Pipe {
    async fn command(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        let mut frame = json!({"method":method,"params":params,"id":self.id});
        if !self.session.is_null() && !method.starts_with("Browser.") {
            frame["sessionId"] = self.session.clone();
        }
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(0);
        timeout(Duration::from_secs(15), async {
            self.input.write_all(&bytes).await?;
            loop {
                let mut data = Vec::new();
                (&mut self.output)
                    .take(2_000_001)
                    .read_until(0, &mut data)
                    .await?;
                ensure!(
                    data.len() <= 2_000_000 && data.pop() == Some(0),
                    "meeting pipe closed"
                );
                let mut v: Value = serde_json::from_slice(&data)?;
                if v["id"] == self.id {
                    ensure!(v["error"].is_null(), "browser command failed");
                    return Ok(v["result"].take());
                }
            }
        })
        .await?
    }
    async fn evaluate(&mut self, expression: &str) -> Result<Value> {
        let mut r = self
            .command(
                "Runtime.evaluate",
                json!({"expression":expression,"awaitPromise":true,"returnByValue":true}),
            )
            .await?;
        ensure!(r["exceptionDetails"].is_null(), "meeting page error");
        Ok(r["result"]["value"].take())
    }
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Vm {
    port: u16,
    transport: std::path::PathBuf,
}
pub async fn run(state: &Path, name: String, http: reqwest::Client) -> Result<()> {
    let vm: Vm = serde_json::from_slice(&crate::native::private(
        &state.join(format!("meeting-{name}.json")),
        4096,
    )?)?;
    ensure!(
        vm.port > 0 && vm.transport.is_absolute(),
        "invalid meeting transport"
    );
    crate::native::private(&vm.transport, 65536)?;
    let mut data = Vec::new();
    tokio::io::stdin()
        .take(65537)
        .read_to_end(&mut data)
        .await?;
    ensure!(data.len() <= 65536, "meeting input too large");
    let mut options: BTreeMap<String, String> = serde_json::from_slice(&data)?;
    options.insert("anima".into(), name.clone());
    for key in ["control", "face_url"] {
        if let Some(endpoint) = options.get(key) {
            let url = reqwest::Url::parse(endpoint)?;
            ensure!(
                url.host_str() == Some("127.0.0.1")
                    && url.username().is_empty()
                    && url.password().is_none()
                    && matches!(url.scheme(), "http" | "ws"),
                "expected local meeting helper"
            );
        }
    }
    let mut child = Command::new(vm.transport)
        .env_clear()
        .env("HOME", std::env::var("HOME")?)
        .env("PATH", "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut pipe = Pipe {
        input: child.stdin.take().context("pipe")?,
        output: BufReader::new(child.stdout.take().context("pipe")?),
        session: Value::Null,
        id: 0,
    };
    let url = format!("http://127.0.0.1:{}/_meeting", vm.port);
    let id = pipe
        .command("Target.createTarget", json!({"url":"about:blank"}))
        .await?["targetId"]
        .take();
    pipe.session = pipe
        .command(
            "Target.attachToTarget",
            json!({"targetId":id,"flatten":true}),
        )
        .await?["sessionId"]
        .take();
    ensure!(pipe.session.is_string(), "missing browser session");
    pipe.command("Page.navigate", json!({"url":url})).await?;
    timeout(Duration::from_secs(15), async {
        loop {
            sleep(Duration::from_millis(150)).await;
            if pipe
                .evaluate("typeof window.startMeeting==='function' && location.href")
                .await?
                == url
            {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;
    let grant: Value = http
        .post(format!("http://localhost/api/meeting/{name}/ticket"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let call = format!(
        "location.href==={} && window.startMeeting({},{})",
        serde_json::to_string(&url)?,
        grant["ticket"],
        serde_json::to_string(&options)?
    );
    ensure!(
        pipe.evaluate(&call).await? == true,
        "meeting authentication failed"
    );
    println!("meeting authenticated");
    timeout(Duration::from_secs(3600), monitor(&mut pipe)).await??;
    pipe.command("Browser.close", json!({})).await?;
    ensure!(
        timeout(Duration::from_secs(10), child.wait())
            .await??
            .success(),
        "meeting transport exit"
    );
    println!("meeting left and session revoked");
    Ok(())
}

async fn monitor(pipe: &mut Pipe) -> Result<()> {
    let mut joined = false;
    loop {
        sleep(Duration::from_millis(700)).await;
        let state=pipe.evaluate("window.__meetingVoice?.isConnected ? 'joined' : document.getElementById('state')?.textContent").await?;
        if state == "joined" && !joined {
            joined = true;
            println!("meeting voice connected");
        }
        if state == "退出しました" {
            ensure!(joined, "meeting connection unverified");
            for _ in 0..10 {
                if pipe
                    .evaluate("(async()=> (await fetch('/meeting.html')).status)()")
                    .await?
                    == 401
                {
                    return Ok(());
                }
                sleep(Duration::from_millis(200)).await;
            }
            anyhow::bail!("departure not verified");
        }
        ensure!(
            state != "接続できません" && state != "マイクを使えません",
            "meeting unavailable"
        );
    }
}
