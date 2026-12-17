use super::*;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::os::unix::fs::DirBuilderExt;

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|v| !v.is_symlink()))
        .map(|e| e.path())
        .collect::<Vec<_>>();
    paths.sort();
    paths
}
fn name(p: &Path) -> &str {
    p.file_name().and_then(|x| x.to_str()).unwrap_or_default()
}
fn dirs(cfg: &Value, k: &str) -> Result<Vec<PathBuf>> {
    cfg[k]
        .as_array()
        .context("directories")?
        .iter()
        .map(|v| path(&json!({"path":v}), "path"))
        .collect()
}
fn names(dir: &Path) -> Vec<String> {
    entries(dir).iter().map(|v| name(v).to_string()).collect()
}
fn hash(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}
fn add(map: &mut Value, key: &str, version: &str, place: &str) {
    if key.is_empty() || version.is_empty() {
        return;
    }
    let a = &mut map[key][version];
    if !a.is_array() {
        *a = json!([])
    }
    let a = a.as_array_mut().unwrap();
    if !a.iter().any(|v| v == place) {
        a.push(json!(place))
    }
}
fn normalize(s: &str) -> String {
    static N: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new("[-_.]+").unwrap());
    N.replace_all(s, "-").to_ascii_lowercase()
}
fn site(out: &mut Value, p: &Path, env: &str) -> Result<()> {
    let pattern = Regex::new(r"^(.+?)-(\d[^-]*)\.dist-info$")?;
    let exec = Regex::new(r"(?m)^\s*import\s|exec\(")?;
    for entry in entries(p) {
        let file = name(&entry);
        if entry.is_dir()
            && let Some(c) = pattern.captures(file)
        {
            add(
                &mut out["python"]["packages"],
                &normalize(&c[1]),
                &c[2],
                env,
            )
        } else if (file.ends_with(".pth") || file == "sitecustomize.py")
            && entry.is_file()
            && let Ok(bytes) = fs::read(&entry)
        {
            let info = json!({"path":entry,"sha256":hash(&bytes),"mtime":entry.metadata()?.mtime(),"executes_code":exec.is_match(&String::from_utf8_lossy(&bytes[..bytes.len().min(4000)])),"sitecustomize":file=="sitecustomize.py"});
            out["pth_files"].as_array_mut().context("pth")?.push(info)
        }
    }
    Ok(())
}
fn manifest(out: &mut Value, p: &Path) -> Result<()> {
    let text = fs::read_to_string(p)?;
    let place = p.to_string_lossy();
    match name(p) {
        "package-lock.json" => {
            let v: Value = serde_json::from_str(&text)?;
            for (k, meta) in v["packages"].as_object().into_iter().flatten() {
                if let Some((_, key)) = k.rsplit_once("node_modules/")
                    && let Some(ver) = meta["version"].as_str()
                {
                    add(&mut out["npm"]["packages"], key, ver, &place)
                }
            }
        }
        "composer.lock" => {
            let v: Value = serde_json::from_str(&text)?;
            for key in ["packages", "packages-dev"] {
                for m in v[key].as_array().into_iter().flatten() {
                    add(
                        &mut out["composer"]["packages"],
                        field(m, "name")?,
                        field(m, "version")?.trim_start_matches('v'),
                        &place,
                    )
                }
            }
        }
        "pnpm-lock.yaml" => {
            let re = Regex::new(r#"(?m)^  ['"]?/?(@?[^\s'"]+?)@(\d[^\s'":(]*)"#)?;
            for c in re.captures_iter(&text) {
                add(&mut out["npm"]["packages"], &c[1], &c[2], &place)
            }
        }
        "uv.lock" | "poetry.lock" => {
            let key = Regex::new(r#"(?m)^name\s*=\s*"([^"]+)""#)?;
            let version = Regex::new(r#"(?m)^version\s*=\s*"([^"]+)""#)?;
            for part in text.split("[[package]]").skip(1) {
                if let (Some(k), Some(v)) = (key.captures(part), version.captures(part)) {
                    add(
                        &mut out["python"]["locked"],
                        &normalize(&k[1]),
                        &v[1],
                        &place,
                    )
                }
            }
        }
        _ => {
            let xml = roxmltree::Document::parse(&text)?;
            for node in xml
                .descendants()
                .filter(|n| n.has_tag_name("PackageReference"))
            {
                if let (Some(k), Some(v)) = (node.attribute("Include"), node.attribute("Version")) {
                    add(&mut out["nuget"]["packages"], k, v, &place)
                }
            }
        }
    }
    Ok(())
}
fn packages(cfg: &Value, home: &Path, out: &mut Value) -> Result<()> {
    let mut other = vec![];
    for (kind, locks) in [("roots", false), ("locks", true)] {
        let mut stack = dirs(cfg, kind)?;
        while let Some(p) = stack.pop() {
            if p.is_symlink() {
                continue;
            }
            if !locks && matches!(name(&p), "site-packages" | "dist-packages") {
                site(out, &p, &p.to_string_lossy())?;
                continue;
            }
            for entry in entries(&p) {
                let s = name(&entry);
                if entry.is_dir() {
                    if matches!(
                        s,
                        "node_modules"
                            | ".git"
                            | "__pycache__"
                            | ".cache"
                            | "activity_log"
                            | "episodes"
                            | "transcripts"
                            | "prompt_logs"
                            | "token_usage"
                            | "vectordb"
                            | "shortterm"
                            | "archive"
                            | "archived"
                            | ".codex_home"
                            | "logs"
                            | "tmp"
                            | "Caskroom"
                    ) || locks
                        && (matches!(s, "vendor" | "Pods" | "build" | "dist" | ".gradle")
                            || s.starts_with(".venv"))
                    {
                        continue;
                    }
                    stack.push(entry)
                } else if locks && entry.is_file() {
                    if matches!(
                        s,
                        "package-lock.json"
                            | "pnpm-lock.yaml"
                            | "composer.lock"
                            | "uv.lock"
                            | "poetry.lock"
                    ) || s.ends_with(".csproj")
                    {
                        if manifest(out, &entry).is_err() {
                            other.push(format!("{} (読めない)", entry.display()))
                        }
                    } else if matches!(
                        s,
                        "yarn.lock"
                            | "bun.lock"
                            | "bun.lockb"
                            | "Gemfile.lock"
                            | "Podfile.lock"
                            | "Cargo.lock"
                    ) {
                        other.push(entry.display().to_string())
                    }
                }
            }
        }
    }
    for p in entries(&home.join(".cache/uv/archive-v0")) {
        if p.is_dir() {
            site(out, &p, &format!("uv-cache:{}", name(&p)))?
        }
    }
    for pkg in entries(&home.join(".nuget/packages")) {
        for v in entries(&pkg) {
            if v.is_dir() {
                add(
                    &mut out["nuget"]["packages"],
                    name(&pkg),
                    name(&v),
                    "~/.nuget/packages",
                )
            }
        }
    }
    let count = out["python"]["packages"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .flat_map(|m| m.as_object().into_iter().flat_map(|a| a.values()))
        .flat_map(|v| v.as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect::<BTreeSet<_>>()
        .len();
    out["python"]["env_count"] = json!(count);
    out["other_lockfiles"] = json!(other);
    Ok(())
}
fn read(bin: &str, args: &[&str]) -> String {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args).env("HOMEBREW_NO_AUTO_UPDATE", "1");
    remote::block(async {
        let o = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            cmd.kill_on_drop(true)
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await??;
        ensure!(o.status.success(), "probe");
        Ok(String::from_utf8_lossy(if o.stdout.is_empty() {
            &o.stderr
        } else {
            &o.stdout
        })
        .trim()
        .to_owned())
    })
    .unwrap_or_default()
}
fn collect(cfg: &Value, home: &Path, out: &mut Value) -> Result<()> {
    out["host"] = json!(read("uname", &["-n"]));
    out["os"] = json!({"kernel":read("uname",&["-r"]),"product_version":read("sw_vers",&["-productVersion"]),"build":read("sw_vers",&["-buildVersion"])});
    for (k, flag) in [("formulae", "--formula"), ("casks", "--cask")] {
        let mut v = json!({});
        for l in read("brew", &["list", "--versions", flag]).lines() {
            if let Some((key, value)) = l.split_once(' ') {
                v[key] = json!(value.trim())
            }
        }
        out["brew"][k] = v
    }
    for (bin, flag) in cfg["tools"].as_object().context("tools")? {
        ensure!(
            matches!(
                bin.as_str(),
                "claude"
                    | "codex"
                    | "agy"
                    | "gh"
                    | "node"
                    | "npm"
                    | "pnpm"
                    | "uv"
                    | "docker"
                    | "colima"
                    | "op"
                    | "git"
                    | "ssh"
                    | "rclone"
                    | "aws"
                    | "tailscale"
                    | "restic"
                    | "brew"
            ),
            "unknown tool"
        );
        ensure!(
            matches!(flag.as_str(), Some("--version" | "version" | "-V")),
            "unknown probe"
        );
        out["tools"][bin] = json!(read(bin, &[flag.as_str().unwrap()]).lines().next())
    }
    for base in dirs(cfg, "apps")? {
        for p in entries(&base)
            .into_iter()
            .filter(|f| name(f).ends_with(".app"))
        {
            let info = read(
                "/usr/bin/plutil",
                &[
                    "-convert",
                    "json",
                    "-o",
                    "-",
                    &p.join("Contents/Info.plist").to_string_lossy(),
                ],
            );
            let v: Value = serde_json::from_str(&info).unwrap_or_default();
            out["applications"][p.to_string_lossy().as_ref()] =
                json!({"id":v["CFBundleIdentifier"],"version":v["CFBundleShortVersionString"]})
        }
    }
    for p in dirs(cfg, "editors")? {
        if p.is_dir() {
            out["editor_extensions"][p.strip_prefix(home)?.to_string_lossy().as_ref()] =
                json!(names(&p))
        }
    }
    for profile in entries(&home.join("Library/Application Support/Google/Chrome")) {
        for ext in entries(&profile.join("Extensions")) {
            out["chrome_extensions"][name(&profile)][name(&ext)] = json!(names(&ext))
        }
    }
    let mut images = vec![];
    for line in read("docker", &["images", "--digests", "--format", "{{json .}}"]).lines() {
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            images.push(
                ["Repository", "Tag", "Digest", "ID"]
                    .map(|k| v[k].as_str().unwrap_or("").to_owned())
                    .join(" "),
            )
        }
    }
    images.sort();
    out["docker_images"] = json!(images);
    for (k, p) in [
        ("launch_agents_user", home.join("Library/LaunchAgents")),
        (
            "launch_agents_system",
            PathBuf::from("/Library/LaunchAgents"),
        ),
        ("launch_daemons", PathBuf::from("/Library/LaunchDaemons")),
    ] {
        for file in entries(&p) {
            if name(&file).ends_with(".plist")
                && file.is_file()
                && let Ok(b) = fs::read(&file)
            {
                out["persistence"][k][name(&file)] = json!(hash(&b))
            }
        }
    }
    out["persistence"]["local_bin"] = json!(names(&home.join(".local/bin")));
    let cron = read("crontab", &["-l"]);
    if !cron.is_empty() {
        out["persistence"]["crontab_sha256"] = json!(hash(cron.as_bytes()))
    }
    for p in dirs(cfg, "metadata")? {
        if let Ok(m) = p.symlink_metadata() {
            out["secrets"][p.strip_prefix(home)?.to_string_lossy().as_ref()] = json!({"kind":if m.is_dir(){"dir"}else{"file"},"mode":format!("{:#o}",m.mode()&0o777),"size":m.len(),"mtime":m.mtime()})
        }
    }
    out["home_top"] = json!(
        entries(home)
            .iter()
            .filter(|p| p.is_dir() && name(p).starts_with('.'))
            .map(|p| name(p))
            .collect::<Vec<_>>()
    );
    let gems = read("gem", &["list", "--local"]);
    out["rubygems"]["has_default"] = json!(gems.contains("default:"));
    let re = Regex::new(r"^([\w.-]+) \(([^),]+)")?;
    for line in gems.lines() {
        if let Some(c) = re.captures(line) {
            add(
                &mut out["rubygems"]["packages"],
                &c[1],
                &c[2],
                "gem list --local",
            )
        }
    }
    if let Ok(v) =
        serde_json::from_str::<Value>(&read("npm", &["list", "-g", "--depth=0", "--json"]))
    {
        for (k, m) in v["dependencies"].as_object().into_iter().flatten() {
            out["npm_global"][k] = m["version"].clone()
        }
    }
    out["listening"] = json!(
        read("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN"])
            .lines()
            .filter_map(|l| {
                let parts = l.split_whitespace().collect::<Vec<_>>();
                (parts.len() >= 10 && parts.last() == Some(&"(LISTEN)"))
                    .then(|| format!("{} {} {}", parts[0], parts[2], parts[8]))
            })
            .collect::<BTreeSet<_>>()
    );
    out["not_collected"] = json!([
        "credential contents",
        "shell profiles",
        "other users",
        "virtual machine contents",
        "Python interpreter version"
    ]);
    Ok(())
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let t = now(cfg)?;
    let dir = path(cfg, "output")?;
    let home = path(cfg, "home")?;
    let mut out = json!({"generated_at":t.to_rfc3339(),"python":{"packages":{},"locked":{}},"pth_files":[],"nuget":{"packages":{}},"npm":{"packages":{}},"composer":{"packages":{}},"applications":{},"editor_extensions":{},"chrome_extensions":{},"secrets":{}});
    collect(cfg, &home, &mut out)?;
    packages(cfg, &home, &mut out)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let data = serde_json::to_vec(&out)?;
    atomic(&dir.join(format!("{}.json", t.date_naive())), &data)?;
    atomic(&dir.join("latest.json"), &data)?;
    for p in entries(&dir) {
        if p.is_file()
            && name(&p).len() == 15
            && let Some(d) = name(&p).strip_suffix(".json")
            && let Ok(day) = chrono::NaiveDate::parse_from_str(d, "%F")
            && (t.date_naive() - day).num_days() > 14
            && cfg.get("as_of").is_none()
            && cfg["prune"] == true
        {
            let v = audit::load(&p)?;
            if v.get("generated_at").is_some() && v.get("pth_files").is_some() {
                fs::remove_file(p)?
            }
        }
    }
    Ok(())
}
#[test]
fn parse_metadata_without_running_packages() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let site = tmp.path().join("site-packages");
    fs::create_dir_all(site.join("test_pkg-1.0.dist-info"))?;
    fs::write(site.join("fake.pth"), "import nonexistent")?;
    fs::write(
        tmp.path().join("package-lock.json"),
        r#"{"packages":{"node_modules/a":{"version":"2"}}}"#,
    )?;
    let mut out = json!({"pth_files":[]});
    packages(
        &json!({"roots":[tmp.path()],"locks":[tmp.path()]}),
        tmp.path(),
        &mut out,
    )?;
    assert_eq!(out["python"]["packages"]["test-pkg"]["1.0"][0], json!(site));
    assert_eq!(out["pth_files"][0]["executes_code"], true);
    assert_eq!(
        out["npm"]["packages"]["a"]["2"][0],
        json!(tmp.path().join("package-lock.json"))
    );
    Ok(())
}
