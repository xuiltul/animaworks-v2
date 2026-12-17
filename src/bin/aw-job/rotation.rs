// Only the operator-managed Zoom renewal command can use a vault writer.
// Secret values are passed through pipes, never in process arguments.
use super::*;
use std::process::{Command, Stdio};

struct Store {
    bin: PathBuf,
    vault: String,
    item: String,
    client: String,
    writer: String,
    title: String,
}
fn identifier(s: &str) -> Result<String> {
    ensure!(
        !s.is_empty()
            && s.len() <= 100
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "invalid reference"
    );
    Ok(s.to_owned())
}
impl Store {
    fn open() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("home")?);
        let file = home.join(".local/share/animaworks-v2/job-settings/zoom-rotation.json");
        let meta = file.symlink_metadata()?;
        ensure!(
            file.canonicalize()? == file
                && meta.is_file()
                && meta.uid() == unsafe { libc::geteuid() }
                && meta.mode() & 0o077 == 0
                && meta.len() < 4096,
            "rotation config"
        );
        let v: Value = serde_json::from_slice(&fs::read(file)?)?;
        let id = |k| identifier(field(&v, k)?);
        let s = Self {
            bin: home.join(".local/bin"),
            vault: id("vault")?,
            item: id("item")?,
            client: id("client")?,
            writer: id("writer")?,
            title: id("title")?,
        };
        ensure!(
            s.item != s.writer && s.item != s.client && s.client != s.writer,
            "references overlap"
        );
        Ok(s)
    }
    fn command(&self, name: &str) -> Command {
        let mut cmd = Command::new(self.bin.join(name));
        cmd.env_clear()
            .env("HOME", self.bin.parent().unwrap().parent().unwrap())
            .env(
                "PATH",
                format!("{}:/usr/local/bin:/usr/bin:/bin", self.bin.display()),
            )
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped());
        cmd
    }
    fn read(&self, item: &str, key: &str) -> Result<String> {
        let out = self
            .command("opsa")
            .args([
                "read",
                "--no-newline",
                &format!("op://{}/{item}/{key}", self.vault),
            ])
            .output()?;
        ensure!(out.status.success() && !out.stdout.is_empty(), "vault read");
        String::from_utf8(out.stdout).map_err(|_| anyhow::anyhow!("credential encoding"))
    }
    fn write(&self, writer: &str, token: &str) -> Result<()> {
        let data = json!({"title":self.title,"category":"API_CREDENTIAL","fields":[{"id":"credential","label":"credential","type":"CONCEALED","value":token}]});
        let mut child = self
            .command("op")
            .env("OP_SERVICE_ACCOUNT_TOKEN", writer)
            .args([
                "item",
                "edit",
                &self.item,
                "--vault",
                &self.vault,
                "--format",
                "json",
            ])
            .stdin(Stdio::piped())
            .spawn()?;
        let sent = child
            .stdin
            .take()
            .context("writer pipe")?
            .write_all(&serde_json::to_vec(&data)?);
        let out = child.wait_with_output()?;
        sent?;
        ensure!(out.status.success(), "vault update");
        let result: Value =
            serde_json::from_slice(&out.stdout).map_err(|_| anyhow::anyhow!("vault receipt"))?;
        ensure!(
            result["id"] == self.item && self.read(&self.item, "credential")? == token,
            "unverified renewal"
        );
        Ok(())
    }
}

pub(super) async fn renew() -> Result<String> {
    let store = Store::open()?;
    let lock = fs::File::open(
        store
            .bin
            .parent()
            .unwrap()
            .join("share/animaworks-v2/job-settings"),
    )?;
    lock.try_lock()?;
    let id = store.read(&store.client, "username")?;
    let secret = store.read(&store.client, "password")?;
    let writer = store.read(&store.writer, "credential")?;
    let old = store.read(&store.item, "credential")?;
    // Verify the writer can see the designated item before consuming a single-use grant.
    let known = store
        .command("op")
        .env("OP_SERVICE_ACCOUNT_TOKEN", &writer)
        .args(["item", "list", "--vault", &store.vault, "--format", "json"])
        .output()?;
    ensure!(known.status.success(), "writer unavailable");
    let items: Vec<Value> = serde_json::from_slice(&known.stdout)?;
    ensure!(
        items.iter().any(|v| v["id"] == store.item
            && v["title"] == store.title
            && v["category"] == "API_CREDENTIAL"),
        "renewal destination mismatch"
    );
    let v = remote::fetch(
        remote::client()?
            .post("https://zoom.us/oauth/token")
            .basic_auth(id, Some(secret))
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", old.as_str()),
            ]),
    )
    .await?;
    let next = field(&v, "refresh_token")?;
    for delay in [0, 2, 5, 15, 30] {
        if delay > 0 {
            std::thread::sleep(std::time::Duration::from_secs(delay))
        }
        if store.write(&writer, next).is_ok() {
            return Ok(field(&v, "access_token")?.to_owned());
        }
    }
    anyhow::bail!("renewal not confirmed, stop automatic retries")
}
#[test]
fn reference_is_not_a_path() {
    assert!(identifier("a-b_9").is_ok());
    for s in ["", "..", "x/y", "a\nb", "x?field"] {
        assert!(identifier(s).is_err())
    }
}
