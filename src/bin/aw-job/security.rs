use super::*;
use chrono::Duration;
use cloud::aws;
use futures_util::{StreamExt, stream};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
type Time = DateTime<FixedOffset>;
fn list<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    v[key].as_array().context("missing result list")
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn short(s: &str) -> &str {
    if s.starts_with("AWS::::Account:") {
        "account"
    } else if s.starts_with("arn:") {
        s.splitn(6, ':').nth(5).unwrap_or("unknown")
    } else {
        s
    }
}
#[derive(Default)]
struct Resource {
    total: [usize; 2],
    fixed: [usize; 2],
    versions: BTreeMap<String, BTreeSet<String>>,
    unfixed: BTreeMap<String, usize>,
}
fn inspector_summary(rows: &[Value]) -> Vec<String> {
    let mut resources = BTreeMap::<String, Resource>::new();
    let mut unknown = 0;
    for v in rows {
        if !matches!(text(&v["status"]), "ACTIVE" | "") {
            continue;
        }
        let i = match text(&v["severity"]) {
            "CRITICAL" => 0,
            "HIGH" => 1,
            _ => continue,
        };
        let r = &v["resources"][0];
        let details = &r["details"];
        let img = &details["awsEcrContainerImage"];
        if details.get("awsEcrContainerImage").is_some()
            || text(&r["type"]).eq_ignore_ascii_case("AWS_ECR_CONTAINER_IMAGE")
        {
            match img["inUseCount"]
                .as_i64()
                .or_else(|| text(&img["inUseCount"]).parse().ok())
            {
                Some(n) if n < 1 => continue,
                None => {
                    unknown += 1;
                    continue;
                }
                _ => (),
            }
        }
        let id = img["repositoryName"]
            .as_str()
            .or_else(|| details["awsEc2Instance"]["instanceId"].as_str())
            .unwrap_or_else(|| short(text(&r["id"])));
        let id = if id.is_empty() {
            "リソース不明"
        } else {
            id.strip_prefix("repository/").unwrap_or(id)
        };
        let entry = resources.entry(id.into()).or_default();
        entry.total[i] += 1;
        let fix = text(&v["fixAvailable"]);
        if matches!(fix, "YES" | "PARTIAL") {
            entry.fixed[i] += 1
        }
        let data = &v["packageVulnerabilityDetails"];
        static CVE: std::sync::LazyLock<Regex> =
            std::sync::LazyLock::new(|| Regex::new(r"CVE-\d{4}-\d+").unwrap());
        let cve = data["vulnerabilityId"]
            .as_str()
            .or_else(|| v["vulnerabilityId"].as_str())
            .or_else(|| {
                ["title", "findingArn"]
                    .into_iter()
                    .find_map(|k| CVE.find(text(&v[k])).map(|m| m.as_str()))
            })
            .unwrap_or_default();
        let fallback = [json!({"name":v["packageName"]})];
        for pkg in data["vulnerablePackages"]
            .as_array()
            .filter(|a| !a.is_empty())
            .map_or(&fallback[..], Vec::as_slice)
        {
            let name = pkg["name"]
                .as_str()
                .unwrap_or("パッケージ不明")
                .trim()
                .to_lowercase()
                .replace('_', "-");
            let target = text(&pkg["fixedInVersion"]);
            if fix == "YES" || fix == "PARTIAL" && !target.is_empty() {
                let key = format!(
                    "{} {name} {}",
                    match text(&pkg["packageManager"]) {
                        "" => "種類不明",
                        "OS" => "OS",
                        _ => "言語",
                    },
                    text(&pkg["version"])
                );
                entry.versions.entry(key).or_default().insert(format!(
                    "{} {}",
                    if target.is_empty() { "?" } else { target },
                    cve
                ));
            } else {
                *entry.unfixed.entry(name).or_default() += 1
            }
        }
    }
    let mut lines = vec![];
    let mut sorted = resources.into_iter().collect::<Vec<_>>();
    sorted.sort_by_key(|(_, v)| std::cmp::Reverse(v.total));
    let cap = (0..=5)
        .rev()
        .find(|limit| {
            sorted
                .iter()
                .map(|(_, v)| {
                    v.versions.len().min(*limit)
                        + usize::from(v.versions.len() > *limit)
                        + usize::from(!v.unfixed.is_empty())
                })
                .sum::<usize>()
                <= 30
        })
        .unwrap_or(0);
    let mut remaining = 30;
    for (name, v) in sorted {
        lines.push(format!(
            "{name} CRITICAL {} HIGH {} 修正版あり {} / {}",
            v.total[0], v.total[1], v.fixed[0], v.fixed[1]
        ));
        let total = v.versions.len();
        let take = cap.min(total).min(remaining);
        remaining -= take;
        for (k, versions) in v.versions.into_iter().take(take) {
            lines.push(format!(
                "  {k} → {}",
                versions.into_iter().collect::<Vec<_>>().join(", ")
            ))
        }
        if total > take && remaining > 0 {
            lines.push(format!("  修正版あり ほか {} パッケージ", total - take));
            remaining -= 1;
        }
        if !v.unfixed.is_empty() && remaining > 0 {
            remaining -= 1;
            lines.push(format!("  修正版なし {:?}", v.unfixed))
        }
    }
    if unknown > 0 {
        lines.push(format!("使用状況不明 {unknown}"))
    }
    if lines.is_empty() {
        lines.push("該当なし".into())
    }
    lines
}
pub fn inspector(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(args.is_empty(), "unexpected arguments");
    let profiles = list(cfg, "profiles")?;
    ensure!(!profiles.is_empty(), "profiles");
    let filter=json!({"findingStatus":[{"comparison":"EQUALS","value":"ACTIVE"}],"severity":[{"comparison":"EQUALS","value":"CRITICAL"},{"comparison":"EQUALS","value":"HIGH"}]}).to_string();
    let rows = remote::block(async {
        Ok(stream::iter(profiles.iter().map(|p| async {
            aws(
                p,
                &["inspector2", "list-findings", "--filter-criteria", &filter],
            )
            .await
        }))
        .buffered(4)
        .collect::<Vec<_>>()
        .await)
    })?;
    println!("SEC_WATCH_DIGEST AWS Inspector ACTIVE CRITICAL/HIGH");
    let mut incomplete = false;
    for (p, r) in profiles.iter().zip(rows) {
        let name = field(p, "name")?;
        match r.and_then(|v| Ok(inspector_summary(list(&v, "findings")?))) {
            Ok(lines) => println!("- {name} {}", lines.join("\n  ")),
            Err(_) => {
                incomplete = true;
                println!("- {name} 取得失敗");
            }
        }
    }
    ensure!(!incomplete, "incomplete Inspector snapshot");
    Ok(())
}
fn rank(v: &Value) -> usize {
    ["CRITICAL", "HIGH", "MEDIUM", "LOW"]
        .iter()
        .position(|k| v["severity"] == *k)
        .unwrap_or(4)
}
fn first<'a>(fields: &[&'a Value]) -> &'a str {
    fields
        .iter()
        .map(|v| text(v))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}
fn control(v: &Value) -> &str {
    first(&[
        &v["Compliance"]["SecurityControlId"],
        &v["Compliance"]["ControlId"],
        &v["SecurityControlId"],
        &v["ControlId"],
    ])
}
fn resources(v: &Value) -> Vec<&str> {
    let mut ids: Vec<_> = v["Resources"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| first(&[r, &r["Id"], &r["ResourceId"], &r["Arn"]]))
        .filter(|s| !s.is_empty())
        .collect();
    let fallback = first(&[&v["ResourceId"], &v["ResourceArn"]]);
    if !fallback.is_empty() {
        ids.push(fallback);
    }
    ids
}
fn key_for(v: &Value) -> Option<String> {
    let ctl = control(v);
    if ctl.is_empty() && text(&v["Compliance"]["Status"]).is_empty() {
        return v["Id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(|id| format!("fnd|{id}"));
    }
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r"(:task-definition/[^:/]+):\d+$|(snapshot:rds:.+?)-\d{4}-\d{2}-\d{2}-\d{2}-\d{2}$",
        )
        .unwrap()
    });
    let id = resources(v).first().copied().unwrap_or_default();
    Some(format!(
        "ctl|{}|{}",
        if ctl.is_empty() { "?" } else { ctl },
        RE.replace(id, "$1$2")
    ))
}
fn workflow(v: &Value) -> String {
    first(&[&v["Workflow"]["Status"], &v["WorkflowStatus"]]).to_ascii_uppercase()
}
fn entry(v: &Value) -> Option<(String, Value)> {
    let fields = &v["ProductFields"];
    let product = first(&[
        &v["ProductName"],
        &fields["aws/securityhub/ProductName"],
        &fields["ProductName"],
        &fields["productName"],
    ]);
    if ["guardduty", "inspector"]
        .iter()
        .any(|k| product.to_lowercase().contains(k))
        || !matches!(
            text(&v["RecordState"]).to_ascii_uppercase().as_str(),
            "ACTIVE" | ""
        )
    {
        return None;
    }
    let status = workflow(v);
    let hidden = match status.as_str() {
        "NEW" | "NOTIFIED" | "" => false,
        "RESOLVED" | "SUPPRESSED" => true,
        _ => return None,
    };
    let key = key_for(v)?;
    let mut severity = first(&[&v["Severity"]["Label"], &v["SeverityLabel"]]).to_ascii_uppercase();
    if severity.is_empty() {
        severity = "INFORMATIONAL".into()
    }
    let kind = if key.starts_with("ctl|") {
        if !text(&v["Compliance"]["Status"]).eq_ignore_ascii_case("FAILED") {
            return None;
        }
        "control"
    } else {
        if severity == "INFORMATIONAL" || status == "RESOLVED" {
            return None;
        }
        "finding"
    };
    let ids = resources(v);
    let resource = match ids.first().copied().unwrap_or_default() {
        "" => "対象リソース不明",
        s if s.starts_with("AWS::::Account:") => "アカウント全体",
        s => short(s),
    };
    let ctl = control(v);
    Some((
        key,
        json!({"kind":kind,"severity":severity,"product":product,"resource":resource,"control":(!ctl.is_empty()).then_some(ctl),"title":text(&v["Title"]).chars().take(140).collect::<String>(),"state":if hidden{"suppressed"}else{"active"},"workflow":status,"ids":ids}),
    ))
}
fn gone_reason(key: &str, rows: &[Value], disabled: bool) -> &'static str {
    let mut seen = false;
    let mut states = BTreeSet::new();
    let mut checks = BTreeSet::new();
    for row in rows.iter().filter(|r| key_for(r).as_deref() == Some(key)) {
        seen = true;
        if row["RecordState"] == "ACTIVE" {
            states.insert(workflow(row));
            checks.insert(text(&row["Compliance"]["Status"]));
        }
    }
    if checks.contains("PASSED") {
        "解消"
    } else if states.contains("SUPPRESSED") {
        "抑制"
    } else if states.contains("RESOLVED") {
        "解決済みに変更（修正は確認できない）"
    } else if disabled {
        "無効化"
    } else if checks.contains("WARNING") || checks.contains("NOT_AVAILABLE") {
        "評価できず"
    } else if seen && states.is_empty() {
        "リソース削除"
    } else {
        "理由不明で消えた"
    }
}
fn gone(old: &Value, current: &Value) -> Vec<String> {
    let Ok(run) = parse_time(text(&old["last_run"])) else {
        return vec![];
    };
    old["items"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, v)| {
            current["items"][*k].is_null()
                && v["state"] != "suppressed"
                && parse_time(text(&v["last_seen"])).is_ok_and(|t| (run - t).num_seconds() == 0)
        })
        .map(|(k, _)| k.clone())
        .collect()
}
async fn lookup(p: &Value, key: String, disabled: bool) -> Result<(String, &'static str)> {
    let filter = if let Some(id) = key.strip_prefix("fnd|") {
        json!({"Id":[{"Value":id,"Comparison":"EQUALS"}]})
    } else if let Some((ctl, id)) = key
        .strip_prefix("ctl|")
        .and_then(|s| s.split_once('|'))
        .filter(|(c, id)| *c != "?" && !id.is_empty())
    {
        json!({"ComplianceSecurityControlId":[{"Value":ctl,"Comparison":"EQUALS"}],"ResourceId":[{"Value":id,"Comparison":"PREFIX"}]})
    } else {
        return Ok((key, "理由不明で消えた"));
    };
    let rows = aws(
        p,
        &[
            "securityhub",
            "get-findings",
            "--filters",
            &filter.to_string(),
        ],
    )
    .await?;
    ensure!(rows["NextToken"].is_null(), "partial findings");
    let reason = gone_reason(&key, list(&rows, "Findings")?, disabled);
    Ok((key, reason))
}

async fn hub_data(p: &Value, old: &Value) -> Result<Value> {
    let filter=json!({"RecordState":[{"Comparison":"EQUALS","Value":"ACTIVE"}],"ProductName":[{"Comparison":"NOT_EQUALS","Value":"GuardDuty"},{"Comparison":"NOT_EQUALS","Value":"Inspector"}]}).to_string();
    let find = ["securityhub", "get-findings", "--filters", &filter];
    let (_, s, r, f) = tokio::try_join!(
        aws(p, &["securityhub", "describe-hub"]),
        aws(p, &["securityhub", "get-enabled-standards"]),
        aws(p, &["securityhub", "list-automation-rules"]),
        aws(p, &find)
    )?;
    let mut out = json!({"standards":[],"controls":{},"rules":{},"items":{}});
    for data in [&s, &r, &f] {
        ensure!(data["NextToken"].is_null(), "partial snapshot");
    }
    let mut pending = false;
    let mut standards = BTreeSet::new();
    for sub in list(&s, "StandardsSubscriptions")? {
        if sub["StandardsStatus"] == "PENDING" {
            pending = true;
            standards.insert(field(sub, "StandardsArn")?);
            continue;
        }
        ensure!(sub["StandardsStatus"] == "READY", "standard unavailable");
        standards.insert(field(sub, "StandardsArn")?);
        let controls = aws(
            p,
            &[
                "securityhub",
                "describe-standards-controls",
                "--standards-subscription-arn",
                field(sub, "StandardsSubscriptionArn")?,
            ],
        )
        .await?;
        ensure!(controls["NextToken"].is_null(), "partial controls");
        let values = list(&controls, "Controls")?;
        ensure!(!values.is_empty(), "missing controls");
        for c in values {
            if c["ControlStatus"] == "DISABLED" {
                out["controls"][field(c, "ControlId")?] = json!(
                    text(&c["DisabledReason"])
                        .chars()
                        .take(120)
                        .collect::<String>()
                )
            }
        }
    }
    ensure!(!standards.is_empty(), "no standards");
    out["standards"] = json!(standards);
    if pending {
        if old["controls"].is_object() {
            out["controls"] = old["controls"].clone()
        } else {
            out.as_object_mut().unwrap().remove("controls");
        }
    }
    for rule in list(&r, "AutomationRulesMetadata")? {
        let arn = field(rule, "RuleArn")?;
        let name = first(&[&rule["RuleName"]]);
        let name = if name.is_empty() {
            arn.rsplit("/").next().unwrap_or_default()
        } else {
            name
        };
        out["rules"][arn] = json!({"name":name.chars().take(80).collect::<String>(),"status":text(&rule["RuleStatus"]),"updated_at":text(&rule["UpdatedAt"])})
    }
    for finding in list(&f, "Findings")? {
        if let Some((key, item)) = entry(finding) {
            let prev = &out["items"][&key];
            if prev.is_null()
                || prev["state"] == "suppressed" && item["state"] == "active"
                || prev["state"] == item["state"] && rank(&item) < rank(prev)
            {
                out["items"][key] = item
            }
        }
    }

    let keys = gone(old, &out);
    let checks = stream::iter(keys.iter().take(100).map(|k| {
        lookup(
            p,
            k.clone(),
            !out["controls"][text(&old["items"][k]["control"])].is_null(),
        )
    }))
    .buffered(4)
    .collect::<Vec<_>>()
    .await;
    for check in checks {
        let (key, reason) = check?;
        out["gone"][key] = json!(reason);
    }
    for k in keys.iter().skip(100) {
        out["gone"][k] = json!("理由未確認（数が多い）")
    }
    Ok(out)
}
#[derive(Default)]
struct Digest {
    causes: Vec<String>,
    weak: Vec<String>,
    news: Vec<(usize, String)>,
    summary: String,
}
impl Digest {
    fn alerts(&self) -> bool {
        !self.causes.is_empty() || !self.weak.is_empty() || !self.news.is_empty()
    }
}
fn delta(cfg: &Value, old: &Value, current: &mut Value, t: Time) -> Result<Digest> {
    let mut d = Digest::default();
    let baseline = !old["items"].is_object();
    let tracking = old["controls"].is_object() && old["rules"].is_object();
    let stamp = t.with_timezone(&Utc).format("%FT%TZ").to_string();
    let accepted = list(cfg, "accepted")?;
    let allowed = |ctl: &str, ids: &[Value]| {
        !ctl.is_empty()
            && accepted.iter().any(|a| {
                a == ctl
                    || ids
                        .iter()
                        .any(|id| text(a) == format!("{ctl}:{}", text(id)))
            })
    };
    for arn in old["standards"].as_array().into_iter().flatten() {
        if !list(current, "standards")?.contains(arn) {
            d.causes.push(format!("~ 基準の解除 {}", text(arn)))
        }
    }
    let mut disabled = BTreeMap::<String, usize>::new();
    for (ctl, _) in current["controls"].as_object().into_iter().flatten() {
        if baseline || tracking && old["controls"][ctl].is_null() {
            disabled.insert(ctl.clone(), 0);
        }
    }
    if tracking || baseline {
        for (arn, r) in current["rules"].as_object().into_iter().flatten() {
            let prev = &old["rules"][arn];
            if r != prev {
                d.causes.push(format!(
                    "~ 自動化ルール {} {}（{}）",
                    if prev.is_null() { "追加" } else { "変更" },
                    text(&r["name"]),
                    text(&r["status"])
                ))
            }
        }
        for (arn, r) in old["rules"].as_object().into_iter().flatten() {
            if current["rules"][arn].is_null() {
                d.causes
                    .push(format!("~ 自動化ルール 削除 {}", text(&r["name"])))
            }
        }
    }
    let mut fixed = 0;
    let mut other = 0;
    let reasons = current
        .as_object_mut()
        .context("profile")?
        .remove("gone")
        .unwrap_or_default();
    for k in gone(old, current) {
        let prev = &old["items"][&k];
        let ctl = text(&prev["control"]);
        let ids = k
            .splitn(3, '|')
            .nth(2)
            .map(|s| vec![json!(s)])
            .unwrap_or_default();
        match field(&reasons, &k)? {
            "解消" => fixed += 1,
            "評価できず" | "リソース削除" | "理由未確認（数が多い）" => {
                other += 1
            }
            "無効化" => *disabled.entry(ctl.into()).or_default() += 1,
            reason if !allowed(ctl, &ids) => d.weak.push(format!(
                "~ {reason} {} {ctl} {}",
                text(&prev["severity"]),
                text(&prev["resource"])
            )),
            _ => (),
        }
    }
    for (ctl, n) in disabled {
        if baseline || !allowed(&ctl, &[]) {
            d.causes.push(format!(
                "~ 無効化 {ctl}（{}）消えた指摘 {n}件",
                text(&current["controls"][&ctl])
            ))
        }
    }
    if other >= 20 {
        d.causes.push(format!(
            "~ 一度に {other} 件の指摘が消えた。AWS Config の停止や基準の解除の可能性"
        ))
    }
    let items = current["items"].as_object_mut().context("items")?;
    let recent = |x: &Value, days| {
        parse_time(text(&x["last_seen"])).is_ok_and(|last| t - last <= Duration::days(days))
    };
    let mut totals = [0usize; 3];
    let mut quiet = 0;
    for (key, v) in items.iter_mut() {
        let prev = &old["items"][key];
        let known = recent(prev, 14);
        let map = v.as_object_mut().context("finding")?;
        let ids = map.remove("ids").unwrap_or_default();
        let status = map.remove("workflow").unwrap_or_default();
        let ctl = text(&v["control"]);
        let accepted = allowed(ctl, ids.as_array().map(Vec::as_slice).unwrap_or_default());
        let line = format!(
            "{} {} {}",
            text(&v["severity"]),
            if ctl.is_empty() {
                text(&v["title"])
            } else {
                ctl
            },
            text(&v["resource"])
        );
        if v["state"] == "suppressed" {
            totals[2] += 1;
            if baseline
                || !accepted
                    && (tracking || !prev.is_null())
                    && (!known || prev["state"] != "suppressed")
            {
                d.weak.push(format!(
                    "~ {} {line}",
                    if status == "RESOLVED" {
                        "FAILED のまま解決済みに変更"
                    } else {
                        "抑制"
                    }
                ))
            }
        } else {
            totals[usize::from(v["kind"] == "finding")] += 1;
            if !prev.is_null() && !accepted && rank(v) > rank(prev) {
                d.weak.push(format!(
                    "~ 重大度の引き下げ {}→ {line}",
                    text(&prev["severity"])
                ))
            }
            if (baseline && rank(v) < 2) || (!baseline && !known && !accepted && rank(v) < 3) {
                d.news.push((rank(v), format!("+ {line}")))
            } else if !known {
                quiet += 1
            }
        }
        v["last_seen"] = json!(stamp);
        v["first_seen"] = if known && prev["first_seen"].is_string() {
            prev["first_seen"].clone()
        } else {
            json!(stamp)
        };
    }
    for (k, v) in old["items"].as_object().into_iter().flatten() {
        if !items.contains_key(k) && recent(v, 45) {
            items.insert(k.clone(), v.clone());
        }
    }
    current["last_run"] = json!(stamp);
    d.summary = format!(
        "FAILED {}件・ほかの製品の検知 {}件・抑制 {}件 新規 {}件（ほかLOW以下・承認済み {quiet}件） 解消 {fixed}件 消滅など {other}件",
        totals[0],
        totals[1],
        totals[2],
        d.news.len()
    );
    d.news.sort();
    Ok(d)
}

pub fn hub(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(
        args.is_empty() || args == ["--dry-run"],
        "unexpected arguments"
    );
    let t = now(cfg)?;
    let file = path(cfg, "state")?;
    let mut state = audit::load(&file)?;
    let profiles = list(cfg, "profiles")?;
    ensure!(!profiles.is_empty(), "profiles");
    let rows = remote::block(async {
        Ok(stream::iter(
            profiles
                .iter()
                .map(|p| hub_data(p, &state["profiles"][text(&p["name"])])),
        )
        .buffered(4)
        .collect::<Vec<_>>()
        .await)
    })?;
    let labels = ["OK", "DIGEST", "BASELINE", "ERROR"];
    let mut level = 0;
    let mut lines = vec![];
    for (p, r) in profiles.iter().zip(rows) {
        let name = field(p, "name")?;
        match r {
            Ok(mut data) => {
                let prev = &state["profiles"][name];
                let changes = delta(cfg, prev, &mut data, t)?;
                if !prev["items"].is_object() {
                    level = level.max(2)
                } else if changes.alerts() {
                    level = level.max(1)
                }
                lines.push(format!("- {name} {}", changes.summary));
                lines.extend(changes.causes);
                let n = changes.weak.len();
                lines.extend(changes.weak.into_iter().take(15));
                if n > 15 {
                    lines.push(format!("~ ほか {} 件（get-findings で確認）", n - 15))
                }
                let n = changes.news.len();
                lines.extend(changes.news.into_iter().take(45).map(|(_, line)| line));
                if n > 45 {
                    lines.push(format!("ほか {} 件（get-findings で確認）", n - 45))
                }
                state["profiles"][name] = data
            }
            Err(_) => {
                level = 3;
                lines.push(format!("! {name} 取得失敗・前回状態を維持"))
            }
        }
    }
    if args.is_empty() {
        atomic(&file, &serde_json::to_vec(&state)?)?
    }
    if level == 0 {
        println!("SECHUB_OK {} JST {}", t.format("%F %R"), lines.join(" / "));
        return Ok(());
    }
    println!(
        "SECHUB_{} AWS Security Hub {} {} JST",
        labels[level],
        if level == 2 {
            "現状の基準取り"
        } else {
            "日次差分"
        },
        t.format("%F %R")
    );
    if !lines.is_empty() {
        println!("{}", lines.join("\n"))
    }
    Ok(())
}
#[test]
fn hidden_is_not_fixed() -> Result<()> {
    let cfg = json!({"accepted":[]});
    let t = parse_time("2026-01-01T03:00:00Z")?;
    let mut f = json!({"RecordState":"ACTIVE","Workflow":{"Status":"NEW"},"Resources":[{"Id":"arn:aws:ecs:region:account:task-definition/test:2"}],"Compliance":{"SecurityControlId":"test","Status":"FAILED"},"Severity":{"Label":"HIGH"}});
    let (key, item) = entry(&f).unwrap();
    assert!(key.ends_with("/test"));
    let mut old = json!({"items":{key.clone():item}});
    delta(&cfg, &Value::Null, &mut old, t)?;
    f["Workflow"]["Status"] = json!("SUPPRESSED");
    let mut new = json!({"items":{key:entry(&f).unwrap().1}});
    assert!(delta(&cfg, &old, &mut new, t + Duration::days(1))?.weak[0].contains("抑制"));
    let row = json!({"severity":"CRITICAL","resources":[{"details":{"awsEcrContainerImage":{"inUseCount":0}}}]});
    assert_eq!(inspector_summary(&[row]), ["該当なし"]);
    Ok(())
}
#[test]
fn active_image_and_partial_fixes() {
    let row = json!({"status":"ACTIVE","severity":"HIGH","fixAvailable":"PARTIAL","resources":[{"details":{"awsEcrContainerImage":{"repositoryName":"sample","inUseCount":1}}}],"title":"CVE-2026-1234","packageVulnerabilityDetails":{"vulnerablePackages":[{"name":"Example_Pkg","fixedInVersion":"2"},{"name":"unfixed"}]}});
    let unknown = json!({"severity":"HIGH","resources":[{"type":"AWS_ECR_CONTAINER_IMAGE"}]});
    let out = inspector_summary(&[row, unknown]).join("\n");
    for marker in [
        "HIGH 1",
        "example-pkg",
        "unfixed",
        "CVE-2026-1234",
        "使用状況不明 1",
    ] {
        assert!(out.contains(marker));
    }
}
#[test]
fn disappearance_requires_matching_evidence() {
    let k = "ctl|Sample|example";
    let mut row = json!({"RecordState":"ACTIVE","Compliance":{"SecurityControlId":"Sample","Status":"PASSED"},"Resources":[{"Id":"example-other"}]});
    assert_eq!(gone_reason(k, &[row.clone()], false), "理由不明で消えた");
    row["Resources"][0]["Id"] = json!("example");
    assert_eq!(gone_reason(k, &[row.clone()], false), "解消");
    row["Compliance"]["Status"] = json!("WARNING");
    assert_eq!(gone_reason(k, &[row.clone()], false), "評価できず");
    assert_eq!(gone_reason(k, &[row.clone()], true), "無効化");
    row["Workflow"] = json!({"Status":"RESOLVED"});
    assert!(gone_reason(k, &[row.clone()], false).contains("確認できない"));
    row["RecordState"] = json!("ARCHIVED");
    assert_eq!(gone_reason(k, &[row], false), "リソース削除");
}
#[test]
fn digest_tracks_weakening_and_fails_closed_on_partial_data() -> Result<()> {
    let t = parse_time("2026-01-01T03:00:00Z")?;
    let cfg = json!({"accepted":["Sample:allowed"]});
    let mut old = json!({"items":{},"controls":{},"rules":{}});
    let mut next = old.clone();
    for i in 0..21 {
        let key = format!("fnd|{i}");
        old["items"][&key] = json!({"state":"active","severity":"HIGH"});
        next["gone"][key] = json!("リソース削除");
    }
    delta(&cfg, &Value::Null, &mut old, t)?;
    let mut partial = next.clone();
    partial["gone"].as_object_mut().unwrap().remove("fnd|1");
    assert!(delta(&cfg, &old, &mut partial, t).is_err());
    next["items"]["fnd|0"] = json!({"severity":"LOW","state":"active"});
    let d = delta(&cfg, &old, &mut next, t + Duration::days(1))?;
    assert!(d.causes[0].contains("20 件"));
    assert!(d.weak[0].contains("引き下げ"));
    assert_eq!(next["items"].as_object().unwrap().len(), 21);
    assert!(gone(&next, &next).is_empty());
    let mut fresh = json!({"items":{},"controls":{},"rules":{}});
    let prev = fresh.clone();
    for (name, sev) in [
        ("allowed", "HIGH"),
        ("other", "LOW"),
        ("priority", "MEDIUM"),
    ] {
        let (key,v)=entry(&json!({"Compliance":{"SecurityControlId":"Sample","Status":"FAILED"},"Resources":[{"Id":name}],"SeverityLabel":sev})).unwrap();
        fresh["items"][key] = v;
    }
    let d = delta(&cfg, &prev, &mut fresh, t)?;
    assert_eq!(d.news.len(), 1);
    assert!(d.news[0].1.contains("priority"));
    Ok(())
}
