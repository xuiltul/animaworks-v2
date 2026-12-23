//! Test-injectable process environment for CLI probes and HTTP discovery.
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub struct CliOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutput {
    pub fn combined(&self) -> String {
        let mut out = self.stdout.clone();
        out.push_str(&self.stderr);
        out
    }
}

pub trait CliEnv: Send + Sync {
    fn cache_key(&self) -> String {
        "process".to_string()
    }
    fn home(&self) -> Option<PathBuf> {
        None
    }
    fn env(&self, _name: &str) -> Option<String> {
        None
    }
    fn which(&self, _name: &str) -> Option<PathBuf> {
        None
    }
    fn run(&self, _program: &str, _args: &[&str]) -> Option<CliOutput> {
        None
    }
    fn http_get(&self, _url: &str, _headers: &[(&str, &str)]) -> Option<String> {
        None
    }
    fn http_get_response(&self, url: &str, headers: &[(&str, &str)]) -> Option<(u16, String)> {
        self.http_get(url, headers).map(|body| (200, body))
    }
    fn http_post_json(
        &self,
        _url: &str,
        _body: &str,
        _headers: &[(&str, &str)],
    ) -> Option<(u16, String)> {
        None
    }
}

/// Default environment: real process env, PATH lookup, subprocesses, and HTTP.
pub struct ProcessCli;

impl CliEnv for ProcessCli {
    fn home(&self) -> Option<PathBuf> {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
    }
    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
    fn which(&self, name: &str) -> Option<PathBuf> {
        let candidate = Path::new(name);
        if candidate.components().count() > 1 {
            return candidate.is_file().then(|| candidate.to_path_buf());
        }
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }
    fn run(&self, program: &str, args: &[&str]) -> Option<CliOutput> {
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        Some(CliOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
    fn http_get(&self, url: &str, headers: &[(&str, &str)]) -> Option<String> {
        let (status, body) = self.http_get_response(url, headers)?;
        (200..300).contains(&status).then_some(body)
    }
    fn http_get_response(&self, url: &str, headers: &[(&str, &str)]) -> Option<(u16, String)> {
        let url = url.to_string();
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        // `reqwest::blocking::Client` owns a Tokio runtime and panics if it is
        // created or dropped inside an async runtime context, so run the
        // blocking request on its own thread.
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(8))
                .build()
                .ok()?;
            let mut request = client.get(url);
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            let response = request.send().ok()?;
            let status = response.status().as_u16();
            let body = response.text().ok()?;
            Some((status, body))
        })
        .join()
        .ok()?
    }
    fn http_post_json(
        &self,
        url: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> Option<(u16, String)> {
        let url = url.to_string();
        let body = body.to_string();
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .ok()?;
            let mut request = client.post(url).body(body);
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            let response = request.send().ok()?;
            let status = response.status().as_u16();
            let body = response.text().ok()?;
            Some((status, body))
        })
        .join()
        .ok()?
    }
}

pub static PROCESS_CLI: ProcessCli = ProcessCli;

#[derive(Clone, Default)]
pub struct FakeCli {
    pub key: String,
    pub home: Option<PathBuf>,
    pub vars: BTreeMap<String, String>,
    pub executables: BTreeMap<String, PathBuf>,
    pub outputs: BTreeMap<(String, String), CliOutput>,
    pub http: BTreeMap<String, String>,
    pub http_statuses: BTreeMap<String, u16>,
}

impl FakeCli {
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            ..Self::default()
        }
    }
    pub fn executable(mut self, name: &str, path: PathBuf) -> Self {
        self.executables.insert(name.to_string(), path);
        self
    }
    pub fn output(mut self, program: &str, args: &[&str], status: i32, stdout: &str) -> Self {
        self.outputs.insert(
            (program.to_string(), args.join(" ")),
            CliOutput {
                status,
                stdout: stdout.to_string(),
                stderr: String::new(),
            },
        );
        self
    }
    pub fn var(mut self, name: &str, value: &str) -> Self {
        self.vars.insert(name.to_string(), value.to_string());
        self
    }
    pub fn http(mut self, url: &str, body: &str) -> Self {
        self.http.insert(url.to_string(), body.to_string());
        self
    }
    pub fn http_status(mut self, url: &str, status: u16) -> Self {
        self.http_statuses.insert(url.to_string(), status);
        self
    }
}

impl CliEnv for FakeCli {
    fn cache_key(&self) -> String {
        self.key.clone()
    }
    fn home(&self) -> Option<PathBuf> {
        self.home.clone()
    }
    fn env(&self, name: &str) -> Option<String> {
        self.vars.get(name).cloned()
    }
    fn which(&self, name: &str) -> Option<PathBuf> {
        self.executables.get(name).cloned()
    }
    fn run(&self, program: &str, args: &[&str]) -> Option<CliOutput> {
        self.outputs
            .get(&(program.to_string(), args.join(" ")))
            .cloned()
    }
    fn http_get(&self, url: &str, _headers: &[(&str, &str)]) -> Option<String> {
        let status = self.http_statuses.get(url).copied().unwrap_or(200);
        if !(200..300).contains(&status) {
            return None;
        }
        self.http.get(url).cloned()
    }
    fn http_get_response(&self, url: &str, _headers: &[(&str, &str)]) -> Option<(u16, String)> {
        let status = self.http_statuses.get(url).copied();
        match self.http.get(url).cloned() {
            Some(body) => Some((status.unwrap_or(200), body)),
            None => status.map(|code| (code, String::new())),
        }
    }
    fn http_post_json(
        &self,
        url: &str,
        body: &str,
        _headers: &[(&str, &str)],
    ) -> Option<(u16, String)> {
        let key = format!("{url}|{body}");
        let status = self.http_statuses.get(url).copied();
        match self.http.get(&key).or_else(|| self.http.get(url)).cloned() {
            Some(response) => Some((status.unwrap_or(200), response)),
            None => status.map(|code| (code, String::new())),
        }
    }
}

impl CliEnv for Arc<dyn CliEnv> {
    fn cache_key(&self) -> String {
        (**self).cache_key()
    }
    fn home(&self) -> Option<PathBuf> {
        (**self).home()
    }
    fn env(&self, name: &str) -> Option<String> {
        (**self).env(name)
    }
    fn which(&self, name: &str) -> Option<PathBuf> {
        (**self).which(name)
    }
    fn run(&self, program: &str, args: &[&str]) -> Option<CliOutput> {
        (**self).run(program, args)
    }
    fn http_get(&self, url: &str, headers: &[(&str, &str)]) -> Option<String> {
        (**self).http_get(url, headers)
    }
    fn http_get_response(&self, url: &str, headers: &[(&str, &str)]) -> Option<(u16, String)> {
        (**self).http_get_response(url, headers)
    }
    fn http_post_json(
        &self,
        url: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> Option<(u16, String)> {
        (**self).http_post_json(url, body, headers)
    }
}

pub fn parse_nonempty_json(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .is_some_and(|v| match v {
            Value::Null => false,
            Value::Bool(b) => b,
            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
        })
}
