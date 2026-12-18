// Read-only repository and task-board observations. Never change a pull request.
use super::*;
use github::{gh, valid};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::collections::BTreeSet;

#[derive(Default)]
struct Groups(Vec<(String, Vec<String>)>);
impl Groups {
    fn add(&mut self, label: &str, n: String) {
        if let Some(g) = self.0.iter_mut().find(|x| x.0 == label) {
            g.1.push(n)
        } else {
            self.0.push((label.into(), vec![n]))
        }
    }
    fn render(self) -> String {
        self.0
            .into_iter()
            .map(|(k, v)| format!("{k} {}", v.join(",")))
            .collect::<Vec<_>>()
            .join(" ")
    }
}
fn list(repo: &str, fields: &str) -> Result<Vec<Value>> {
    let v = gh(&[
        "pr", "list", "-R", repo, "--draft", "--limit", "500", "--json", fields,
    ])?;
    let rows = v.as_array().context("draft list")?;
    ensure!(rows.len() < 500, "draft enumeration capped");
    Ok(rows.clone())
}
fn flags(c: &Value, repo: &str, p: &Value) -> Result<Vec<&'static str>> {
    let mut out = vec![];
    if p["mergeStateStatus"] == "DIRTY" {
        out.push("競合")
    }
    let ignored = c["ignored_checks"][repo].as_array();
    if p["statusCheckRollup"]
        .as_array()
        .context("checks")?
        .iter()
        .any(|x| {
            let status = x.get("conclusion").unwrap_or(&x["state"]).as_str();
            matches!(status, Some("ERROR" | "FAILURE" | "TIMED_OUT"))
                && !ignored.is_some_and(|names| {
                    names.iter().any(|prefix| {
                        prefix.as_str().is_some_and(|s| {
                            !s.is_empty() && x["name"].as_str().is_some_and(|n| n.starts_with(s))
                        })
                    })
                })
        })
    {
        out.push("CI")
    }
    if p["reviewDecision"] == "CHANGES_REQUESTED" {
        out.push("変更要求")
    }
    let holds = c["hold_labels"].as_array().context("hold labels")?;
    if p["labels"]
        .as_array()
        .context("labels")?
        .iter()
        .any(|l| holds.contains(&l["name"]))
    {
        out.push("判断")
    }
    Ok(out)
}
fn progress(c: &Value, db: &Connection, prev: &Value, t: i64) -> Result<(Value, String)> {
    let mut active = vec![];
    let mut waits = vec![];
    {
        let mut stmt=db.prepare("SELECT task_id, ready OR coalesce(current_attempt,'') NOT IN ('',0),json_extract(entry_json,'$.meta.waiting_for.kind') FROM tasks WHERE anima=? AND archived=0 AND json_extract(entry_json,'$.status') IN ('pending','in_progress')")?;
        let mut rows = stmt.query([field(c, "worker")?])?;
        while let Some(r) = rows.next()? {
            let k = r.get::<_, String>(0)?;
            if r.get::<_, bool>(1)? {
                active.push(k)
            } else if matches!(
                r.get::<_, Option<String>>(2)?.as_deref(),
                Some("external" | "message")
            ) {
                waits.push(k)
            }
        }
    }
    waits.sort();
    let mut items = json!({});
    let mut lines = vec![];
    for (repo, pulls) in reviews::projects(c, |r| {
        Ok((
            r.to_owned(),
            list(
                &format!("{}/{r}", field(c, "organization")?),
                "number,headRefOid,createdAt,mergeStateStatus,reviewDecision,labels,statusCheckRollup",
            )?,
        ))
    })? {
        let mut groups = Groups::default();
        for p in &pulls {
            let n = p["number"].as_u64().context("number")?;
            let key = format!("{repo}#{n}");
            let old = &prev["items"][&key];
            let labels = flags(c, &repo, p)?;
            let sig = json!([field(p, "headRefOid")?, labels]);
            let since = if old["sig"] == sig {
                old["since"].as_i64().context("since")?
            } else {
                t
            };
            let dirty = (p["mergeStateStatus"] == "DIRTY")
                .then(|| old["dirty_since"].as_i64().unwrap_or(t));
            items[&key] = json!({"sig":sig,"since":since,"dirty_since":dirty});
            if labels.is_empty() && t - parse_time(field(p, "createdAt")?)?.timestamp() < 3600 {
                continue;
            }
            let name = if labels.is_empty() {
                "担当・検証確認".into()
            } else {
                labels.join("/")
            };
            let star = if dirty.is_some_and(|x| t - x >= 172800) || t - since >= 86400 {
                "★"
            } else {
                ""
            };
            groups.add(&name, format!("{n}{star}"));
        }
        lines.push(format!("{repo} {}件 {}", pulls.len(), groups.render()));
    }
    let changed = items != prev["items"] || json!(waits) != prev["waits"];
    let last = prev["last"].as_i64().unwrap_or(0);
    let signal = (!items.as_object().unwrap().is_empty() || !waits.is_empty())
        && (changed
            || (!waits.is_empty() && active.len() < 8 && t - last >= 3600)
            || t - last >= 21600);
    let msg = if signal {
        format!(
            "{}投入/実行 {} 外部・返信待ち {} ★同一状態24hまたは競合48h。前回から差分 {}\n{}",
            field(c, "worker")?,
            active.len(),
            waits.len(),
            if changed { "True" } else { "False" },
            lines.join("\n")
        )
    } else {
        "DRAFT_QUIET".into()
    };
    Ok((
        json!({"items":items,"waits":waits,"active":active,"checked":t,"last":if signal{t}else{last}}),
        msg,
    ))
}
fn ticket<'a>(c: &Value, p: &'a Value) -> Result<Option<&'a Value>> {
    let name = valid(field(c, "worker")?)?;
    let re = regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(name)))?;
    let other = field(c, "other_reviewer")?.to_lowercase();
    let login = field(c, "reviewer")?;
    let head = field(p, "headRefOid")?;
    Ok(p["reviews"]["nodes"]
        .as_array()
        .context("reviews")?
        .iter()
        .rev()
        .find(|r| {
            let text = r["body"].as_str().unwrap_or("");
            r["commit"]["oid"] == head
                && r["author"]["login"] == login
                && matches!(r["state"].as_str(), Some("APPROVED" | "CHANGES_REQUESTED"))
                && !text
                    .chars()
                    .take(80)
                    .collect::<String>()
                    .to_lowercase()
                    .contains(&other)
                && re.is_match(&text.chars().take(120).collect::<String>())
        }))
}
fn cohort(c: &Value, db: &Connection, old: &Value, t: &str) -> Result<(Value, String)> {
    let repo = github::repo(c)?;
    let mut nums = BTreeSet::new();
    for map in [&old["prs"], &c["mapping"], &c["include"]] {
        if let Some(m) = map.as_object() {
            for k in m.keys() {
                nums.insert(k.parse::<u64>()?);
            }
        }
    }
    for p in list(&repo, "number,headRefOid")? {
        nums.insert(p["number"].as_u64().context("number")?);
    }
    let mut out = json!({});
    let mut groups = Groups::default();
    let mut changed = vec![];
    let numbers = nums.into_iter().collect::<Vec<_>>();
    for chunk in numbers.chunks(25) {
        let mut query = format!(
            "query{{repository(owner:\"{}\",name:\"{}\"){{",
            field(c, "organization")?,
            field(c, "project")?
        );
        for n in chunk {
            query += &format!(
                "p{n}:pullRequest(number:{n}){{state isDraft headRefOid mergeable reviews(last:50){{nodes{{state author{{login}} body url commit{{oid}}}}}}}} "
            );
        }
        query += "}}";
        let data = gh(&["api", "graphql", "-f", &format!("query={query}")])?;
        ensure!(data.get("errors").is_none(), "incomplete cohort");
        for number in chunk {
            let n = number.to_string();
            let p = &data["data"]["repository"][format!("p{n}")];
            let head = field(p, "headRefOid")?;
            let state = field(p, "state")?;
            let draft = p["isDraft"].as_bool().context("draft")?;
            let target = c["mapping"][&n].as_str();
            let task=db.query_row("SELECT json_extract(entry_json,'$.status'),ready OR coalesce(current_attempt,'') NOT IN ('',0) FROM tasks WHERE anima=? AND task_id=?",rusqlite::params![field(c,"worker")?,target],|r|Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?))).optional()?;
            let r = ticket(c, p)?.unwrap_or(&Value::Null);
            let test = &c["tested"][&n];
            let mut vote = r["state"].clone();
            let label = if !r.is_null() {
                "証跡要照合"
            } else if state != "OPEN" {
                "統合・移行先確認"
            } else if test[0] == head {
                vote = json!(format!(
                    "R4 PASS {}",
                    test[1].as_str().context("test count")?
                ));
                "R4テストのみ合格"
            } else if p["mergeable"] == "CONFLICTING" {
                "競合"
            } else if task.as_ref().is_some_and(|x| x.1) {
                "実行中"
            } else if task.is_none() {
                "元ID確認"
            } else {
                "要再開条件確認"
            };
            let prev = &old["prs"][&n];
            let since = if prev["head"] == head && prev["label"] == label {
                field(prev, "since")?
            } else {
                t
            };
            let v = json!({"head":head,"draft":draft,"state":state,"label":label,"task":target,"task_state":task.map(|x|x.0),"review":r["url"],"vote":vote,"since":since});
            if &v != prev {
                changed.push(n.clone())
            }
            out[&n] = v;
            groups.add(label, n);
        }
    }
    let diff = if changed.is_empty() {
        "なし".into()
    } else {
        changed.join(",")
    };
    let msg = format!(
        "app全Draft追跡 {} 件 {}\n変化 {diff} 詳細 {}",
        numbers.len(),
        groups.render(),
        field(c, "display")?
    );
    Ok((json!({"checked":t,"prs":out}), msg))
}
pub fn run(c: &Value, path: &Path, mode: &str) -> Result<()> {
    let lock_path = path.with_extension("lock");
    ensure!(
        !lock_path.is_symlink() && !path.is_symlink(),
        "invalid state"
    );
    let lock = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(lock_path)?;
    lock.try_lock()?;
    let old = if path.try_exists()? {
        audit::load(path)?
    } else {
        json!({})
    };
    let db = Connection::open_with_flags(
        super::path(c, "database")?,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let t = now(c)?;
    let (next, msg) = if mode == "drafts" {
        progress(c, &db, &old, t.timestamp())?
    } else {
        cohort(c, &db, &old, &t.to_rfc3339())?
    };
    ensure!(
        !path.try_exists()? || audit::load(path)? == old,
        "state changed"
    );
    atomic(path, &serde_json::to_vec(&next)?)?;
    ensure!(audit::load(path)? == next, "state verification failed");
    println!("{msg}");
    Ok(())
}
#[test]
fn exact_review_and_exclusions() -> Result<()> {
    let c = json!({"worker":"worker","other_reviewer":"peer","reviewer":"bot","ignored_checks":{"project":["optional "]},"hold_labels":["wait"]});
    let mut p = json!({"headRefOid":"abcd","reviews":{"nodes":[{"author":{"login":"bot"},"commit":{"oid":"abcd"},"state":"APPROVED","body":"worker"}]},"labels":[{"name":"wait"}],"statusCheckRollup":[{"conclusion":"FAILURE","name":"optional test"}]});
    assert!(ticket(&c, &p)?.is_some());
    assert_eq!(flags(&c, "project", &p)?, vec!["判断"]);
    p["headRefOid"] = json!("efgh");
    assert!(ticket(&c, &p)?.is_none());
    p["reviews"]["nodes"][0]["commit"]["oid"] = json!("efgh");
    p["reviews"]["nodes"][0]["body"] = json!("peer worker");
    assert!(ticket(&c, &p)?.is_none());
    assert_eq!(flags(&c, "other", &p)?, vec!["CI", "判断"]);
    Ok(())
}
