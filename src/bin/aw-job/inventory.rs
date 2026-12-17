use super::*;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::os::unix::fs::DirBuilderExt;

fn entries(dir: &Path) -> Vec<PathBuf> {
    directory(dir, false)
}
fn directory(dir: &Path, include_links: bool) -> Vec<PathBuf> {
    let mut paths = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| include_links || e.file_type().is_ok_and(|v| !v.is_symlink()))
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
    static PATTERN: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^(.+?)-(\d[^-]*)\.dist-info$").unwrap());
    static EXEC: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?m)^\s*import\s|exec\(").unwrap());
    for entry in entries(p) {
        let file = name(&entry);
        if entry.is_dir()
            && let Some(c) = PATTERN.captures(file)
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
            let info = json!({"path":entry,"sha256":hash(&bytes),"mtime":entry.metadata()?.mtime(),"executes_code":EXEC.is_match(&String::from_utf8_lossy(&bytes).chars().take(4000).collect::<String>()),"sitecustomize":file=="sitecustomize.py"});
            out["pth_files"].as_array_mut().context("pth")?.push(info)
        }
    }
    Ok(())
}
fn manifest(out: &mut Value, p: &Path) -> Result<()> {
    manifest_for(out, p, true)
}
fn manifest_for(out: &mut Value, p: &Path, multiplicity: bool) -> Result<()> {
    let text = fs::read_to_string(p)?;
    let place = p.to_string_lossy();
    match name(p) {
        "package-lock.json" => {
            let v: Value = serde_json::from_str(&text)?;
            for (k, meta) in v["packages"].as_object().into_iter().flatten() {
                if let Some((_, key)) = k.rsplit_once("node_modules/")
                    && let Some(ver) = meta["version"].as_str()
                {
                    if multiplicity && !ver.is_empty() {
                        let locations = &mut out["npm"]["packages"][key][ver];
                        if locations.is_null() {
                            *locations = json!([])
                        }
                        locations
                            .as_array_mut()
                            .context("lockfile")?
                            .push(json!(place))
                    } else {
                        add(&mut out["npm"]["packages"], key, ver, &place)
                    }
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
            let re =
                Regex::new(r"(?m)^  \x27?/?((?:@[^/@\s\x27]+/)?[^/@\s\x27]+)[@/](\d[^:(\s\x27]*)")?;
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
    let linux = cfg["platform"] == "linux";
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
            for item in fs::read_dir(&p).into_iter().flatten().flatten() {
                let Ok(ty) = item.file_type() else {
                    continue;
                };
                if ty.is_symlink() || !locks && !ty.is_dir() {
                    continue;
                }
                let entry = item.path();
                let s = name(&entry);
                if ty.is_dir() {
                    if linux
                        && (entry == home.join(".local/share/docker")
                            || entry == home.join(".local/share/containers"))
                    {
                        continue;
                    }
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
                        && (!linux && matches!(s, "vendor" | "Pods" | "build" | "dist" | ".gradle")
                            || s.starts_with(".venv"))
                    {
                        continue;
                    }
                    stack.push(entry)
                } else if locks && ty.is_file() {
                    if linux && s != "package-lock.json" {
                        if matches!(s, "pnpm-lock.yaml" | "yarn.lock" | "bun.lock" | "bun.lockb") {
                            other.push(entry.display().to_string())
                        }
                        continue;
                    }
                    if matches!(
                        s,
                        "package-lock.json"
                            | "pnpm-lock.yaml"
                            | "composer.lock"
                            | "uv.lock"
                            | "poetry.lock"
                    ) || s.ends_with(".csproj")
                    {
                        if (if linux {
                            manifest_for(out, &entry, true)
                        } else {
                            manifest(out, &entry)
                        })
                        .is_err()
                            && !linux
                        {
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
    if linux {
        out["npm"]["other_lockfiles"] = json!(other)
    } else {
        out["other_lockfiles"] = json!(other);
    }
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
        for p in directory(&base, true)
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
            out["applications"][p.to_string_lossy().as_ref()] = json!({"id":v["CFBundleIdentifier"].as_str().unwrap_or(""),"version":v["CFBundleShortVersionString"].as_str().unwrap_or("")})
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
            images.push(format!(
                "{}:{} {} {}",
                v["Repository"].as_str().unwrap_or(""),
                v["Tag"].as_str().unwrap_or(""),
                v["Digest"].as_str().unwrap_or(""),
                v["ID"].as_str().unwrap_or("")
            ))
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
    out["persistence"]["local_bin"] = json!(
        directory(&home.join(".local/bin"), true)
            .iter()
            .map(|p| name(p))
            .collect::<Vec<_>>()
    );
    out["persistence"]["authorized_keys"] = json!(
        read(
            "/usr/bin/ssh-keygen",
            &["-lf", &home.join(".ssh/authorized_keys").to_string_lossy()]
        )
        .lines()
        .collect::<Vec<_>>()
    );
    for profile in [
        ".zshrc",
        ".zprofile",
        ".zshenv",
        ".zlogin",
        ".bashrc",
        ".bash_profile",
        ".profile",
    ] {
        let p = home.join(profile);
        if !p.is_symlink() && p.is_file() {
            out["persistence"]["shell_rc_sha256"][profile] = json!(hash(&fs::read(p)?));
        }
    }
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
        directory(home, true)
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
        "linked shell profiles",
        "other users",
        "virtual machine contents",
        "Python interpreter version"
    ]);
    Ok(())
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(
        args.is_empty() || args == ["--compare"],
        "unexpected arguments"
    );
    let t = now(cfg)?;
    let dir = path(cfg, "output")?;
    let home = path(cfg, "home")?;
    let mut out = json!({"generated_at":t.to_rfc3339(),"python":{"packages":{},"locked":{}},"pth_files":[],"nuget":{"packages":{}},"npm":{"packages":{}},"composer":{"packages":{}},"applications":{},"editor_extensions":{},"chrome_extensions":{},"secrets":{}});
    let is_linux = cfg["platform"] == "linux";
    if is_linux {
        linux(&home, &mut out)?;
    } else {
        collect(cfg, &home, &mut out)?;
    }
    packages(cfg, &home, &mut out)?;
    if is_linux {
        for key in [
            "nuget",
            "composer",
            "applications",
            "chrome_extensions",
            "secrets",
        ] {
            out.as_object_mut().unwrap().remove(key);
        }
        out["python"].as_object_mut().unwrap().remove("locked");
    }
    {
        for row in out["pth_files"].as_array_mut().unwrap() {
            let site = row["sitecustomize"] == true;
            row.as_object_mut().unwrap().retain(|k, _| {
                if site {
                    matches!(k.as_str(), "path" | "sha256" | "sitecustomize")
                } else {
                    k != "sitecustomize"
                }
            });
        }
    }
    if !args.is_empty() {
        let mut old = audit::load(&dir.join("latest.json"))?;
        if is_linux {
            for data in [&mut out, &mut old] {
                for family in ["python", "npm"] {
                    for versions in data[family]["packages"]
                        .as_object_mut()
                        .context("packages")?
                        .values_mut()
                    {
                        for locations in versions.as_object_mut().context("versions")?.values_mut()
                        {
                            locations
                                .as_array_mut()
                                .context("locations")?
                                .sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                        }
                    }
                }
                data["npm"]["other_lockfiles"]
                    .as_array_mut()
                    .context("lockfiles")?
                    .sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                data["pth_files"]
                    .as_array_mut()
                    .context("pth")?
                    .sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
            }
            for (name, v) in out["tools"].as_object().context("tools")? {
                if old["tools"][name] != *v {
                    println!("version mismatch {name}")
                }
            }
        }

        for (k, v) in out.as_object().unwrap() {
            if k == "generated_at" {
                continue;
            }
            let size = |v: &Value| {
                v.as_object()
                    .map(|m| m.len())
                    .or_else(|| v.as_array().map(|a| a.len()))
                    .unwrap_or(0)
            };
            println!(
                "{} equal={} old={} new={}",
                k,
                old[k] == *v,
                size(&old[k]),
                size(v)
            );
        }
        return Ok(());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let data = serde_json::to_vec(&out)?;
    atomic(&dir.join(format!("{}.json", t.date_naive())), &data)?;
    atomic(&dir.join("latest.json"), &data)?;
    ensure!(
        fs::read(dir.join("latest.json"))? == data
            && fs::read(dir.join(format!("{}.json", t.date_naive())))? == data,
        "inventory readback mismatch"
    );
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

fn linux(home: &Path, out: &mut Value) -> Result<()> {
    let hostname = read("uname", &["-n"]);
    let kernel = read("uname", &["-r"]);
    ensure!(
        !hostname.is_empty() && !kernel.is_empty(),
        "host data unavailable"
    );
    out["host"] = json!(hostname);
    out["kernel"] = json!({"uname":kernel,"signature":fs::read_to_string("/proc/version_signature").unwrap_or_default().trim()});
    let packages = read("dpkg-query", &["-W", "-f", "${Package}\t${Version}\n"]);
    ensure!(!packages.is_empty(), "missing package inventory");
    for row in packages.lines() {
        if let Some((pkg, version)) = row.split_once('\t') {
            out["dpkg"][pkg] = json!(version)
        }
    }
    for bin in [
        "claude",
        "codex",
        "grok",
        "cursor-agent",
        "gemini",
        "agy",
        "gh",
        "node",
        "npm",
        "bun",
        "uv",
        "google-chrome",
        "docker",
        "op",
        "git",
        "ssh",
        "rclone",
    ] {
        let flag = if bin == "ssh" { "-V" } else { "--version" };
        out["tools"][bin] = json!(read(bin, &[flag]).lines().next());
    }
    // Record the installed distribution without invoking a Python interpreter.
    out["tools"]["python3"] = json!(fs::canonicalize("/usr/bin/python3").ok().and_then(|p| {
        let key = format!("{}-minimal", name(&p));
        let raw = out["dpkg"][key].as_str()?.split('-').next()?;
        Some(format!("Python {raw}"))
    }));

    for d in [
        ".vscode-server/extensions",
        ".vscode/extensions",
        ".cursor/extensions",
        ".cursor-server/extensions",
        ".windsurf/extensions",
    ] {
        let p = home.join(d);
        if p.is_dir() {
            out["editor_extensions"][d] = json!(names(&p))
        }
    }
    let images = read(
        "docker",
        &[
            "--context",
            "rootless",
            "images",
            "--digests",
            "--format",
            "{{json .}}",
        ],
    );
    let mut rows = vec![];
    for row in images.lines() {
        let v: Value = serde_json::from_str(row)?;
        let mut item = json!({});
        for key in ["Repository", "Tag", "Digest", "ID", "CreatedAt"] {
            item[key] = v[key].clone()
        }
        rows.push(item);
    }
    out["docker_images_rootless"] = json!(rows);
    let mut units = fs::read_dir(home.join(".config/systemd/user"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|x| x.path().is_file())
        .map(|x| x.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    units.sort();
    let mut bins = fs::read_dir(home.join(".local/bin"))?
        .flatten()
        .map(|x| x.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    bins.sort();
    let keys = read(
        "ssh-keygen",
        &[
            "-lf",
            home.join(".ssh/authorized_keys").to_str().context("path")?,
        ],
    );
    out["persistence"] = json!({"systemd_user_units":units,"local_bin":bins,"crontab_sha256":hash(read("crontab",&["-l"]).as_bytes()),"shell_rc_sha256":{},"authorized_keys":keys.lines().collect::<Vec<_>>()});
    for name in [".bashrc", ".profile", ".bash_profile"] {
        let p = home.join(name);
        if p.is_file() && !p.is_symlink() {
            out["persistence"]["shell_rc_sha256"][name] = json!(hash(&fs::read(p)?))
        }
    }
    let listen = read("ss", &["-H", "-lntu"]);
    ensure!(!listen.is_empty(), "listener inventory unavailable");
    out["listening"] = json!(listen.lines().collect::<Vec<_>>());
    let mut owned = BTreeSet::new();
    for f in entries(Path::new("/var/lib/dpkg/info")) {
        if name(&f).ends_with(".list") {
            for line in fs::read_to_string(f)
                .unwrap_or_default()
                .lines()
                .filter(|s| s.starts_with("/usr/local/"))
            {
                owned.insert(PathBuf::from(line));
            }
        }
    }
    out["local_exec_unowned"] = json!({});
    for dir in ["/usr/local/bin", "/usr/local/sbin"] {
        for entry in fs::read_dir(dir).into_iter().flatten() {
            let p = entry?.path();
            if p.is_file()
                && !owned.contains(&p)
                && (!p.is_symlink() || p.metadata()?.mode() & 0o111 != 0)
            {
                let mut h = Sha256::new();
                let mut file = match fs::File::open(&p) {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                        out["local_exec_unowned"][p.to_string_lossy().as_ref()] = json!("");
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                std::io::copy(&mut file, &mut h)?;
                out["local_exec_unowned"][p.to_string_lossy().as_ref()] =
                    json!(format!("{:x}", h.finalize()));
            }
        }
    }
    for d in ["/etc/opt/chrome/policies", "/etc/chromium/policies"] {
        out["chrome_policies_dir"][d] = json!(Path::new(d).exists())
    }
    out["browser_extensions"] = json!({});
    for p in entries(&home.join(".config/google-chrome")) {
        for e in entries(&p.join("Extensions"))
            .into_iter()
            .filter(|e| e.is_dir())
        {
            out["browser_extensions"][name(&p)][name(&e)] = json!(
                entries(&e)
                    .iter()
                    .filter(|v| v.is_dir())
                    .map(|v| name(v))
                    .collect::<Vec<_>>()
            );
        }
    }
    let mut gems = vec![];
    for dir in [
        PathBuf::from("/var/lib/gems"),
        PathBuf::from("/usr/share/rubygems-integration"),
        home.join(".local/share/gem/ruby"),
        home.join(".gem/ruby"),
    ] {
        for d in entries(&dir) {
            let specs = d.join("specifications");
            for f in entries(&specs) {
                if name(&f).ends_with(".gemspec") {
                    gems.push(format!("{}:{}", specs.display(), name(&f)))
                }
            }
        }
    }
    gems.sort();
    out["gems"] = json!(gems);
    out["not_collected"] = json!([
        "root の docker イメージ（/srv/compose）",
        "root の crontab",
        "auditd の規則",
        "nft",
        "/etc/sudoers.d"
    ]);
    let global = read("npm", &["ls", "-g", "--depth=0", "--json"]);
    out["npm"]["global"] = json!({});
    if let Ok(v) = serde_json::from_str::<Value>(&global)
        && let Some(deps) = v["dependencies"].as_object()
    {
        for (k, m) in deps {
            out["npm"]["global"][k] = m["version"].clone()
        }
    }
    Ok(())
}
