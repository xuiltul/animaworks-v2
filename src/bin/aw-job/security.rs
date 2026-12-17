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
fn entry(v: &Value) -> Option<(String, Value)> {
    let product = v["ProductName"]
        .as_str()
        .or_else(|| v["ProductFields"]["aws/securityhub/ProductName"].as_str())
        .unwrap_or("");
    if ["inspector", "guardduty"]
        .iter()
        .any(|k| product.to_lowercase().contains(k))
        || v["RecordState"] != "ACTIVE"
    {
        return None;
    }
    let compliance = &v["Compliance"];
    let control = [
        &compliance["SecurityControlId"],
        &compliance["ControlId"],
        &v["SecurityControlId"],
        &v["ControlId"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .unwrap_or("");
    let resource = text(&v["Resources"][0]["Id"]);
    let severity = v["Severity"]["Label"].as_str().unwrap_or("INFORMATIONAL");
    let workflow = text(&v["Workflow"]["Status"]);
    let hidden = matches!(workflow, "SUPPRESSED" | "RESOLVED");
    let (k, kind) = if !control.is_empty() || compliance["Status"].is_string() {
        if compliance["Status"] != "FAILED" {
            return None;
        }
        static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
            Regex::new(
                r"(:task-definition/[^:/]+):\d+$|(snapshot:rds:.+?)-\d{4}-\d{2}-\d{2}-\d{2}-\d{2}$",
            )
            .unwrap()
        });
        (
            format!(
                "ctl|{}|{}",
                if control.is_empty() { "?" } else { control },
                RE.replace(resource, "$1$2")
            ),
            "control",
        )
    } else {
        if severity == "INFORMATIONAL" || workflow == "RESOLVED" {
            return None;
        }
        (format!("fnd|{}", v["Id"].as_str()?), "finding")
    };
    Some((
        k,
        json!({"kind":kind,"severity":severity,"product":product,"resource":short(resource),"control":control,"title":"","state":if hidden{"suppressed"}else{"active"}}),
    ))
}
async fn hub_data(p: &Value) -> Result<Value> {
    let filter=json!({"RecordState":[{"Comparison":"EQUALS","Value":"ACTIVE"}],"ProductName":[{"Comparison":"NOT_EQUALS","Value":"GuardDuty"},{"Comparison":"NOT_EQUALS","Value":"Inspector"}]}).to_string();
    let find = ["securityhub", "get-findings", "--filters", &filter];
    let (_, s, r, f) = tokio::try_join!(
        aws(p, &["securityhub", "describe-hub"]),
        aws(p, &["securityhub", "get-enabled-standards"]),
        aws(p, &["securityhub", "list-automation-rules"]),
        aws(p, &find)
    )?;
    let mut out = json!({"standards":[],"controls":{},"rules":{},"items":{}});
    let mut standards = BTreeSet::new();
    for sub in list(&s, "StandardsSubscriptions")? {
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
    for rule in list(&r, "AutomationRulesMetadata")? {
        out["rules"][field(rule, "RuleArn")?] = json!({"name":rule["RuleName"],"status":rule["RuleStatus"],"updated_at":rule["UpdatedAt"]})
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
    Ok(out)
}
fn delta(cfg: &Value, old: &Value, current: &mut Value, t: Time) -> Result<Vec<String>> {
    let mut changes = vec![];
    let baseline = !old["items"].is_object();
    let stamp = t.with_timezone(&Utc).format("%FT%TZ").to_string();
    let accepted = list(cfg, "accepted")?;
    for k in ["standards", "controls", "rules"] {
        if old[k] != current[k] && !old[k].is_null() {
            changes.push(format!("~ {k} 変更"))
        }
    }
    let items = current["items"].as_object_mut().context("items")?;
    let recent = |x: &Value, days| {
        parse_time(text(&x["last_seen"])).is_ok_and(|d| t - d <= Duration::days(days))
    };
    for (key, v) in items.iter_mut() {
        let prev = &old["items"][key];
        let known = recent(prev, 14);
        let ctl = text(&v["control"]);
        let target = key.splitn(3, '|').nth(2).unwrap_or("");
        let accepted = accepted
            .iter()
            .any(|x| x == ctl || text(x) == format!("{ctl}:{target}"));
        let alert = if baseline {
            rank(v) < 2
        } else if v["state"] == "suppressed" {
            !accepted && (!known || prev["state"] != "suppressed")
        } else {
            !known || rank(v) < rank(prev)
        };
        if alert {
            changes.push(format!(
                "{} {} {} {}",
                if v["state"] == "suppressed" {
                    "~ 抑制"
                } else {
                    "+"
                },
                text(&v["severity"]),
                ctl,
                text(&v["resource"])
            ))
        }
        v["last_seen"] = json!(stamp);
        v["first_seen"] = if known && prev["first_seen"].is_string() {
            prev["first_seen"].clone()
        } else {
            json!(stamp)
        };
    }
    let count = items.len();
    for (key, v) in old["items"].as_object().into_iter().flatten() {
        if items.contains_key(key) {
            continue;
        }
        if v["last_seen"] == old["last_run"] && v["state"] != "suppressed" {
            changes.push(format!(
                "~ 一覧から消失・要確認 {} {}",
                text(&v["control"]),
                text(&v["resource"])
            ))
        }
        if recent(v, 45) {
            items.insert(key.clone(), v.clone());
        }
    }
    current["last_run"] = json!(stamp);
    if baseline {
        changes.insert(0, format!("初回 {count} 件"))
    }
    Ok(changes)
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
        Ok(stream::iter(profiles.iter().map(hub_data))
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
                } else if !changes.is_empty() {
                    level = level.max(1)
                }
                if !changes.is_empty() {
                    lines.push(format!("{name} 差分 {} 件", changes.len()));
                    lines.extend(changes.into_iter().take(45))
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
    println!("SECHUB_{} {} JST", labels[level], t.format("%F %R"));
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
    assert!(delta(&cfg, &old, &mut new, t + Duration::days(1))?[0].contains("抑制"));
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
