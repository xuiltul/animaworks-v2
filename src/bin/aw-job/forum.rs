use super::*;
use chrono::NaiveDate;
fn check(cfg: &Value, posts: &[Value], state: &mut Value) -> Result<Vec<String>> {
    let t = now(cfg)?;
    let today = t.date_naive();
    let staff = cfg["staff"].as_array().context("staff")?;
    ensure!(
        !staff.is_empty() && staff.iter().all(Value::is_u64),
        "staff ids"
    );
    let first = state["last_run"].is_null();
    let (mut new, mut changed, mut needs, mut reported) = (0, 0, 0, 0);
    let mut lines = vec![];
    for p in posts {
        let id = p["id"].as_u64().context("post id")?.to_string();
        let old = &state["seen"][&id];
        let comments = p["comments"].as_array().context("comments")?;
        let count = p["comments_count"]
            .as_u64()
            .unwrap_or(comments.len() as u64);
        ensure!(count == comments.len() as u64, "incomplete comments");
        let last = comments
            .iter()
            .map(|c| Ok((parse_time(field(c, "created_at")?)?, c)))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max_by_key(|v| v.0);
        let waiting = !staff.contains(&p["user"]["id"])
            && last.is_none_or(|(_, c)| {
                c["commenter_type"] != "Admin" && !staff.contains(&c["commenter"]["id"])
            });
        let days = (t - parse_time(field(p, "created_at")?)?).num_days();
        let fresh = old.is_null() && (!first || days <= 14);
        let updated = !old.is_null() && count > old["comments_count"].as_u64().unwrap_or_default();
        let previous = old["last_reminded"].as_str().unwrap_or("");
        let due = previous.is_empty()
            || (today - NaiveDate::parse_from_str(previous, "%F")?).num_days() >= 7;
        let remind = waiting && (fresh || updated || due);
        new += i32::from(fresh);
        changed += i32::from(updated);
        needs += i32::from(waiting);
        reported += i32::from(remind);
        if remind || fresh || updated {
            lines.push(format!("#{id} new={fresh} comments={count} updated={updated} needs_reply={waiting} days={days}"))
        }
        state["seen"][&id] = json!({"comments_count":count,"status":p["status_label"],"last_reminded":if remind{today.to_string()}else{previous.to_owned()},"last_seen":t.to_rfc3339()})
    }
    state["last_run"] = json!(t.to_rfc3339());
    if !lines.is_empty() {
        lines.insert(0,format!("FORUM_WATCH: new_posts={new} new_comments={changed} needs_reply_total={needs} reported_now={reported} (as of {})",t.to_rfc3339()))
    }
    Ok(lines)
}
async fn collect(cfg: &Value) -> Result<Vec<Value>> {
    let url = reqwest::Url::parse(field(cfg, "url")?)?;
    ensure!(
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
        "invalid endpoint"
    );
    let token = std::env::var("AW_V2_FORUM_TOKEN")?;
    let http = remote::client()?;
    let headers = remote::edge_headers("").await?;
    let mut posts = vec![];
    for n in 1..=100 {
        let mut req = http
            .get(url.clone())
            .bearer_auth(&token)
            .header("Accept", "application/json");
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let data = remote::fetch(req.query(&[
            ("status", "open,in_progress"),
            ("include", "user,team,comments"),
            ("per_page", "100"),
            ("page", &n.to_string()),
        ]))
        .await?;
        posts.extend(data["data"].as_array().context("posts")?.iter().cloned());
        if n >= data["meta"]["last_page"].as_u64().unwrap_or(1) {
            return Ok(posts);
        }
    }
    anyhow::bail!("pagination limit")
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    ensure!(
        args.is_empty() || args == ["--dry-run"],
        "unexpected arguments"
    );
    let p = path(cfg, "state")?;
    let mut state = audit::load(&p)?;
    let posts = remote::block(collect(cfg))?;
    let lines = check(cfg, &posts, &mut state)?;
    if args.is_empty() {
        atomic(&p, &serde_json::to_vec(&state)?)?
    }
    for line in lines {
        println!("{line}")
    }
    Ok(())
}
#[test]
fn reminder_window_and_staff() -> Result<()> {
    let mut cfg = json!({"staff":[1],"as_of":"2026-02-10T09:00:00+09:00"});
    let mut posts = [
        json!({"id":1,"created_at":"2026-01-01T12:00:00Z","user":{"id":2},"content":"private","comments":[]}),
    ];
    let mut state = json!({});
    assert!(check(&cfg, &posts, &mut state)?[0].contains("new_posts=0"));
    assert!(check(&cfg, &posts, &mut state)?.is_empty());
    cfg["as_of"] = json!("2026-02-17T01:00:00+09:00");
    assert!(!check(&cfg, &posts, &mut state)?.is_empty());
    posts[0]["comments"] = json!([{"commenter_type":"Admin","created_at":"2026-02-16T12:00:00Z"}]);
    assert!(check(&cfg, &posts, &mut state)?[0].contains("needs_reply_total=0"));
    assert!(!state.to_string().contains("private"));
    Ok(())
}
