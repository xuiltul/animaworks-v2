use super::*;
use chrono::{Duration, Timelike};
use futures_util::{StreamExt, stream};
use std::collections::{BTreeMap, BTreeSet};
type Time = DateTime<FixedOffset>;
type Data = BTreeMap<String, Vec<Value>>;
fn rows<'a>(q: &'a Data, k: &str) -> &'a [Value] {
    q.get(k).map_or(&[], Vec::as_slice)
}
fn number(x: &Value) -> Result<u64> {
    if let Some(n) = x.as_u64() {
        return Ok(n);
    }
    let n = x.as_str().context("missing count")?.parse::<f64>()?;
    ensure!(n >= 0. && n.fract() == 0. && n < 1e12, "invalid count");
    Ok(n as u64)
}
fn ts(x: &Value) -> Result<Time> {
    let s = x.as_str().context("timestamp")?;
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Ok(d.with_timezone(&jst()));
    }
    Ok(NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")?
        .and_utc()
        .with_timezone(&jst()))
}
fn window(k: &str, b: Time) -> (&str, Time, Time) {
    let h = Duration::hours(3);
    let a = b - h;
    if k.starts_with("weekly_") {
        return (k, b - Duration::days(7), b);
    }
    if let Some(n) = k.strip_suffix("_prevday") {
        return (n, a - Duration::days(1), b - Duration::days(1));
    }
    if let Some(n) = k.strip_suffix("_prev") {
        return (n, a - h, a);
    }
    if k == "bedrock_today" {
        let d = b - Duration::seconds(1);
        return (
            "bedrock",
            d.date_naive()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_local_timezone(jst())
                .unwrap(),
            b,
        );
    }
    (k, a, b)
}
async fn query(c: &Value, k: &str, end: Time) -> Result<Vec<Value>> {
    let (name, a, b) = window(k, end);
    let spec = &c["queries"][name];
    let body = spec[0].as_str().context("query")?;
    let sql = format!(
        "filter toMillis(@timestamp) >= <START_MS> and toMillis(@timestamp) < <END_MS> | {body}"
    )
    .replace("<START_MS>", &a.timestamp_millis().to_string())
    .replace("<END_MS>", &b.timestamp_millis().to_string());
    let mut args = vec!["logs", "start-query", "--log-group-names"];
    for g in spec[1].as_array().context("groups")? {
        args.push(g.as_str().context("group")?)
    }
    let (s, e) = (a.timestamp().to_string(), b.timestamp().to_string());
    args.extend(["--start-time", &s, "--end-time", &e, "--query-string", &sql]);
    let r = cloud::aws(c, &args).await?;
    let id = field(&r, "queryId")?;
    for _ in 0..45 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let v = cloud::aws(c, &["logs", "get-query-results", "--query-id", id]).await?;
        match field(&v, "status")? {
            "Running" | "Scheduled" => continue,
            "Complete" => {
                return v["results"]
                    .as_array()
                    .context("results")?
                    .iter()
                    .map(|line| {
                        let mut row = json!({});
                        for cell in line.as_array().context("cells")? {
                            let key = field(cell, "field")?;
                            ensure!(row.get(key).is_none(), "duplicate column");
                            row[key] =
                                Value::String(cell["value"].as_str().context("value")?.into());
                        }
                        ensure!(row != json!({}), "empty row");
                        Ok(row)
                    })
                    .collect();
            }
            _ => anyhow::bail!("query failed"),
        }
    }
    anyhow::bail!("poll deadline")
}
fn names(c: &Value) -> Result<Vec<&str>> {
    let mut names = c["queries"]
        .as_object()
        .context("queries")?
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    for key in [
        "bedrock",
        "chartfeedback",
        "query_code",
        "exc",
        "chatwork_403_route",
        "chatwork_403_collision",
        "doc_total",
        "doc_files",
        "primary_promoted",
        "errors",
        "head",
        "direct_ehr",
        "movacal_401",
        "classify",
        "error_total",
        "fax_stages",
        "fax_chatwork_routes",
        "movacal_demand",
        "task_status_404_repeat",
        "chatwork_fail2",
        "monthly_report_svc",
        "flow_each_failed",
        "flow_run_partial",
        "over30_family",
        "sched_unresolved",
        "unified_failed",
        "cooldown_maxretries_error",
        "automation_schedule",
        "ehr_executor",
        "process_start_failed",
    ] {
        ensure!(names.contains(&key), "missing query {key}")
    }
    names.extend([
        "bedrock_today",
        "bedrock_prevday",
        "query_code_prevday",
        "chartfeedback_prev",
        "exc_prev",
        "chatwork_403_route_prev",
        "chatwork_403_collision_prev",
    ]);
    for k in &names {
        let spec = &c["queries"][window(k, now(c)?).0];
        ensure!(
            spec[0].as_str().is_some_and(|s| !s.is_empty())
                && spec[1]
                    .as_array()
                    .is_some_and(|v| !v.is_empty() && v.iter().all(Value::is_string)),
            "invalid query"
        );
    }
    Ok(names)
}
async fn collect(c: &Value, b: Time) -> Result<Data> {
    stream::iter(names(c)?)
        .map(|key| async move {
            let data = match query(c, key, b).await {
                Ok(v) => v,
                Err(_) => query(c, key, b).await.context("incomplete log window")?,
            };
            Ok((key.into(), data))
        })
        .buffer_unordered(5)
        .collect::<Vec<Result<_>>>()
        .await
        .into_iter()
        .collect()
}
fn count(q: &Data, k: &str, col: &str) -> Result<u64> {
    rows(q, k).iter().map(|r| number(&r[col])).sum()
}
// The grouped sum can be absent for a bucket without a parsed exception
// class. Keep its entire count. Only a named phone exception can be pending.
fn exception_count(row: &Value) -> Result<u64> {
    let n = number(&row["n"])?;
    let pending = if row["exc"] == "ZoomPhoneOperationException" {
        number(&row["recording_pending"])?
    } else {
        ensure!(
            row["recording_pending"].is_null() || number(&row["recording_pending"])? == 0,
            "unexpected pending count"
        );
        0
    };
    n.checked_sub(pending).context("pending")
}
fn harm(q: &Data, c: &Value) -> Result<Value> {
    let mut totals = BTreeMap::<String, u64>::new();
    let mut zoom = 0;
    for r in rows(q, "head") {
        let h = r["head"].as_str().unwrap_or_default();
        let e = r["exc"].as_str().unwrap_or_default();
        let n = number(&r["n"])?;
        if e == "ZoomPhoneOperationException" {
            zoom += n;
            continue;
        }
        let label = if h.contains("REDACTED_MESSAGE") {
            "redacted_message"
        } else if h.contains("EXECUTOR_ALERT_CHATWORK_ROOM_ID")
            || h.contains("Direct EHR read timed out")
        {
            continue;
        } else if h.contains("holding stale row") && h.contains("metadata missing") {
            "janitor_zoom_metadata_missing"
        } else if h.contains("redispatch failed") {
            "janitor_zoom_redispatch_failed"
        } else if h.contains("クレデンシャル") || h.contains("MovacalCredential") {
            "movacal_credential_failed"
        } else if h.contains("QueryException") || h.contains("SQLSTATE") {
            "query_exception"
        } else if h.contains("Failed to process file") {
            continue;
        } else if h.contains("Failed to create Chatwork task") {
            "chatwork_task_failed"
        } else if h.contains("ChatworkClient") && h.contains("API error") {
            "chatwork_api_error"
        } else if ["gone away", "Deadlock", "MaxAttemptsExceeded"]
            .iter()
            .any(|p| h.contains(p))
        {
            "sql_or_stall"
        } else {
            "unclassified"
        };
        if c["harm"]
            .as_array()
            .context("harm")?
            .iter()
            .any(|v| v == label)
        {
            *totals.entry(label.into()).or_default() += n
        } else if (label == "redacted_message"
            || label == "unclassified"
                && (h.is_empty()
                    || h.len() > 140
                    || !h
                        .bytes()
                        .all(|v| v.is_ascii_alphanumeric() || b"_ .:/-[];".contains(&v))))
            && e != "DirectEhrReadTimeoutException"
            && c["harm_exc"]
                .as_array()
                .context("exceptions")?
                .iter()
                .any(|v| v == e)
        {
            *totals.entry(format!("{label}:{e}")).or_default() += n
        }
    }
    let mut seen = 0;
    for r in rows(q, "exc") {
        if r["exc"] == "ZoomPhoneOperationException" {
            seen += exception_count(r)?
        }
    }
    if seen.max(zoom) > 0 {
        totals.insert(
            "unclassified:ZoomPhoneOperationException".into(),
            seen.max(zoom),
        );
    }
    Ok(json!(totals))
}
fn routing(q: &Data, c: &Value) -> Result<bool> {
    let mut hit = false;
    for suffix in ["", "_prev"] {
        let mut seen = BTreeSet::new();
        let mut total = 0;
        for r in rows(q, &format!("chatwork_403_route{suffix}")) {
            let route = field(r, "route_bucket")?;
            let n = number(&r["request_buckets"])?;
            let raw = number(&r["raw_event_rows"])?;
            let temp = number(&r["temporary_known_event_rows"])?;
            ensure!(
                seen.insert(route)
                    && matches!(route, "other_route" | "known_route")
                    && n > 0
                    && n <= raw
                    && temp <= raw
                    && (route == "known_route" || temp == 0),
                "ambiguous route"
            );
            total += n;
            hit |= suffix.is_empty() && route == "other_route";
        }
        ensure!(
            count(
                q,
                &format!("chatwork_403_collision{suffix}"),
                "ambiguous_buckets"
            )? == 0,
            "collision"
        );
        hit |= suffix.is_empty() && total > number(&c["route_limit"])?;
    }
    let mut seen = BTreeSet::new();
    for r in rows(q, "direct_ehr") {
        let bin = number(&r["bin_index"])?;
        ensure!(bin < 6 && seen.insert(bin), "invalid bin");
        hit |= number(&r["n"])? > number(&c["direct_limit"])?
    }
    Ok(hit)
}
fn fax(q: &Data) -> Result<(bool, bool)> {
    let mut incomplete = false;
    let mut seen = BTreeSet::new();
    for r in rows(q, "fax_chatwork_routes") {
        let label = field(r, "route_label")?;
        ensure!(
            seen.insert(label) && r.as_object().is_some_and(|obj| obj.len() == 2),
            "invalid route"
        );
        if !matches!(label, "fax500_caller_identified" | "other_route")
            && !label
                .strip_prefix("tasks403_")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
            && number(&r["n"])? != 0
        {
            incomplete = true;
        }
        number(&r["n"])?;
    }
    let mut teams = BTreeMap::new();
    for r in rows(q, "fax_stages") {
        let i = ["received", "uploading", "file_put_enqueued"]
            .iter()
            .position(|k| r["stage_label"] == *k)
            .context("stage")?;
        let slot = &mut teams.entry(field(r, "team_label")?).or_insert([None; 3])[i];
        ensure!(slot.replace(number(&r["n"])?).is_none(), "duplicate stage")
    }
    Ok((
        teams.values().any(|v| {
            v[0].unwrap_or(0) != v[1].unwrap_or(0) || v[1].unwrap_or(0) != v[2].unwrap_or(0)
        }),
        incomplete,
    ))
}
fn promotions(q: &Data, state: &mut Value) -> Result<BTreeMap<u64, Time>> {
    let mut events = vec![];
    for r in rows(q, "primary_promoted") {
        let prev = field(r, "pd_prev").unwrap_or_default().replace(' ', "");
        let ids = if prev.is_empty() {
            vec![]
        } else {
            prev.split(',')
                .map(str::parse::<u64>)
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        events.push((
            ts(&r["@timestamp"])?,
            number(&r["pd_team"])?,
            number(&r["pd_device"])?,
            ids,
        ));
    }
    events.sort_by_key(|e| e.0);
    let mut urgent = BTreeMap::new();
    for (t, team, dev, ids) in events {
        let last = &mut state["primary"][team.to_string()];
        let back = last["urgent"] == true
            && ids.contains(&number(&last["device"])?)
            && last["previous"]
                .as_array()
                .context("previous")?
                .contains(&json!(dev));
        if !back {
            urgent.entry(team).or_insert(t);
        }
        *last = json!({"urgent":!back,"device":dev,"previous":ids});
    }
    Ok(urgent)
}
fn judge(
    q: &Data,
    c: &Value,
    rules: &Value,
    b: Time,
    state: &mut Value,
) -> Result<Vec<&'static str>> {
    let mut hits = vec![];
    let mut flag = |name, hit| {
        if hit {
            hits.push(name)
        }
    };
    let sum = |k, col| count(q, k, col);
    let n = |k| sum(k, "n");
    ensure!(
        n("classify")? == n("error_total")?,
        "classification mismatch"
    );
    let h = harm(q, c)?;
    flag(
        "main",
        routing(q, c)? || h != json!({}) && (state["harm"] != h || state["reported"] != true),
    );
    state["reported"] = json!(h != json!({}));
    state["harm"] = h;
    let (counts, incomplete) = fax(q)?;
    flag("fax_counts", counts);
    flag("fax_evidence", incomplete);
    for row in rows(q, "ehr_executor_timing") {
        let time = number(&row["time_bin"])? as i64 * 600;
        ensure!(
            time < b.timestamp() && time + 600 > b.timestamp() - 10800 && number(&row["n"])? > 0,
            "timing"
        );
    }
    let exc = |k| rows(q, k).iter().map(exception_count).sum::<Result<u64>>();
    let x = &rules["exceptions_surge"];
    flag(
        "exceptions_surge",
        exc("exc")? >= number(&x["min"])? && exc("exc")? >= number(&x["ratio"])? * exc("exc_prev")?,
    );
    for k in [
        "movacal_401",
        "monthly_report_svc",
        "flow_run_partial",
        "cooldown_maxretries_error",
    ] {
        flag(k, n(k)? > 0)
    }
    let mut demand = vec![];
    for row in rows(q, "movacal_demand") {
        demand.push((
            ts(&row["minute_bin"])?,
            number(&row["attempts"])?,
            number(&row["successes"])?,
        ))
    }
    demand.sort();
    let mut first = None;
    for (t, a, s) in demand {
        if s > 0 {
            first = None
        } else if a > 0
            && (t - *first.get_or_insert(t)).num_minutes()
                >= number(&rules["movacal_success_gap_min"])? as i64
        {
            flag("success_gap", true);
            break;
        }
    }
    flag(
        "chatwork_task",
        sum("task_status_404_repeat", "repeated_tasks")?
            + sum("chatwork_fail2", "complete_failed")?
            + sum("chatwork_fail2", "update_failed")?
            > 0,
    );
    for row in rows(q, "over30_family") {
        if number(&row["signatures_over30"])? > 0
            && !rules["over30_known_families"]
                .as_array()
                .context("families")?
                .contains(&row["family"])
        {
            flag("same_error_over30", true);
            break;
        }
    }
    for row in rows(q, "flow_each_failed") {
        if number(&row["n"])? >= number(&rules["flow_each_failed_min"])? {
            flag("flow_each_failed", true);
            break;
        }
    }
    flag(
        "schedule_unresolved",
        sum("sched_unresolved", "schedule_unresolved")?
            + sum("sched_unresolved", "rollback_unresolved")?
            + sum("sched_unresolved", "invalid_published")?
            > 0,
    );
    let unified = sum("unified_failed", "all_endpoints")? + sum("unified_failed", "streaming")? > 0;
    flag("unified_all_failed", unified);
    flag(
        "chartfeedback_429",
        sum("chartfeedback", "not_429")? > 0
            || sum("chartfeedback", "total")?
                > number(&rules["chartfeedback"]["ratio_prev_window"])?
                    * sum("chartfeedback_prev", "total")?,
    );
    let bd = &rules["bedrock_400"];
    let bad = |key| -> Result<u64> {
        rows(q, key)
            .iter()
            .filter(|v| v["status_label"] == "400")
            .map(|v| number(&v["n"]))
            .sum()
    };
    let mut five = 0;
    let mut other = false;
    for row in rows(q, "bedrock") {
        let code = field(row, "status_label")?;
        if code.starts_with('5') {
            five += number(&row["n"])?
        } else if code != "400" {
            other = true
        }
    }
    flag(
        "bedrock_400",
        other
            || bad("bedrock_today")? > number(&bd["daily_max"])?
            || (bad("bedrock")? > number(&bd["window_floor"])?
                && bad("bedrock")?
                    >= number(&bd["ratio_prevday"])? * bad("bedrock_prevday")?.max(1)),
    );
    let streak = if five == 0 {
        0
    } else if state["end"]
        .as_i64()
        .is_some_and(|prev| (b.timestamp() - prev - 10800).abs() <= 300)
    {
        state["streak"].as_u64().unwrap_or(0) + 1
    } else {
        1
    };
    state["end"] = json!(b.timestamp());
    state["streak"] = json!(streak);
    flag(
        "bedrock_5xx",
        five >= number(&rules["bedrock_5xx"]["min_window"])? || streak >= 3 || five > 0 && unified,
    );
    let au = &rules["automation_schedule"];
    let mut issue = n("automation_schedule")? > number(&au["max_per_window"])?;
    for row in rows(q, "automation_schedule") {
        issue |= row["team"] != au["team"];
        for k in ["first_ts", "last_ts"] {
            let time = ts(&row[k])?.format("%H:%M").to_string();
            issue |= time.as_str() < field(au, "jst_from")? || time.as_str() >= field(au, "jst_to")?
        }
    }
    flag("automation_schedule", issue);
    flag(
        "ehr_executor_other_team",
        rows(q, "ehr_executor")
            .iter()
            .any(|v| v["team_label"] != rules["ehr_executor_known_team"]["team"]),
    );
    flag(
        "process_start_failed",
        n("process_start_failed")?
            > sum("process_start_failed", "parallel_rows")?
                .max(sum("process_start_failed", "known_rows")?),
    );
    let qc = &rules["query_40001"];
    let cur = sum("query_code", "code40001")?;
    flag(
        "query_40001",
        cur >= number(&qc["min"])?
            && cur > number(&qc["ratio_prevday"])? * sum("query_code_prevday", "code40001")?,
    );
    Ok(hits)
}
// Task primary keys are opaque strings. Pagination needs exact equality,
// including for numeric IDs too large to round-trip through a float.
fn row_key(id: &Value) -> Result<String> {
    if let Some(value) = id.as_u64() {
        return Ok(value.to_string());
    }
    let key = id.as_str().context("missing row id")?;
    ensure!(
        !key.is_empty()
            && key.len() <= 128
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "invalid row id"
    );
    Ok(key.to_owned())
}
struct Database {
    http: reqwest::Client,
    url: reqwest::Url,
    headers: reqwest::header::HeaderMap,
}
impl Database {
    async fn new(c: &Value) -> Result<Self> {
        let url = reqwest::Url::parse(field(c, "url")?)?;
        ensure!(
            url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
            "database URL"
        );
        let h: BTreeMap<String, String> = remote::edge_headers("AW_V2_USAGE_HEADERS").await?;
        let mut headers = reqwest::header::HeaderMap::new();
        for (k, v) in h {
            headers.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes())?,
                v.parse()?,
            );
        }
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", std::env::var("AW_V2_USAGE_TOKEN")?).parse()?,
        );
        Ok(Self {
            http: remote::client()?,
            url,
            headers,
        })
    }
    async fn get(&self, mut body: Value) -> Result<Vec<Value>> {
        body["limit"] = json!(1000);
        body["order_by"] = json!("id");
        body["order_direction"] = json!("asc");
        let mut all = vec![];
        let mut ids = BTreeSet::new();
        let mut total = None;
        for _ in 0..100 {
            body["offset"] = json!(all.len());
            let v = remote::fetch(
                self.http
                    .post(self.url.clone())
                    .headers(self.headers.clone())
                    .json(&body),
            )
            .await?;
            let expected = number(&v["meta"]["total"])? as usize;
            ensure!(total.get_or_insert(expected) == &expected, "unstable count");
            for row in v["data"].as_array().context("data")? {
                ensure!(ids.insert(row_key(&row["id"])?), "duplicate id");
                all.push(row.clone())
            }
            if all.len() == expected {
                return Ok(all);
            }
            ensure!(
                all.len() < expected && all.len() % 1000 == 0,
                "partial page"
            );
        }
        anyhow::bail!("page limit")
    }
}
fn period(a: Time, b: Time) -> Value {
    json!([a.format("%F %T").to_string(), b.format("%F %T").to_string()])
}
fn document_reason(result: Result<bool>) -> Option<&'static str> {
    match result {
        Ok(false) => None,
        Ok(true) => Some("document_file_job_failed"),
        Err(_) => Some("document_file_job_failed_incomplete"),
    }
}
async fn documents(q: &Data, c: &Value, db: &Database) -> Result<bool> {
    let total = count(q, "doc_total", "n")?;
    ensure!(
        total == count(q, "doc_files", "n")?
            && (rows(q, "doc_files").len() as u64) < number(&c["row_cap"])?,
        "document totals"
    );
    let mut files = BTreeSet::new();
    for row in rows(q, "doc_files") {
        let id = number(&row["patient_label"])?;
        let f = field(row, "file_label")?;
        ensure!(f != "none", "file label");
        files.insert((id, f));
    }
    if total >= number(&c["window_min"])? {
        return Ok(true);
    }
    let min = number(&c["team_min"])?;
    if total < min {
        return Ok(false);
    }
    let ids = files.iter().map(|x| x.0).collect::<BTreeSet<_>>();
    let data = db
        .get(json!({"table":"patients","columns":["id","team_id"],"where_in":{"id":ids}}))
        .await?;
    let mut teams = BTreeMap::new();
    for r in data {
        teams.insert(number(&r["id"])?, number(&r["team_id"])?);
    }
    let mut counts = BTreeMap::new();
    for (id, _) in files {
        *counts
            .entry(teams.get(&id).context("missing team")?)
            .or_insert(0u64) += 1
    }
    Ok(counts.values().any(|&v| v >= min))
}
fn slow(row: &Value) -> Result<bool> {
    let parse =
        |key| -> Result<_> { Ok(NaiveDateTime::parse_from_str(field(row, key)?, "%F %T%.f")?) };
    Ok(row["status"] == "succeeded"
        && parse("updated_at")? - parse("created_at")? > Duration::seconds(120))
}
async fn devices(db: &Database, teams: &Value, b: Time, state: &mut Value) -> Result<bool> {
    let mut hit = false;
    for spec in teams.as_array().context("follow-up")? {
        let t = number(&spec["team"])?;
        let d = number(&spec["device"])?;
        let clinic = field(spec, "clinic")?;
        let (dev,tasks)=tokio::try_join!(
 db.get(json!({"table":"executor_devices","columns":["id","reported_facilities"],"where":{"team_id":t,"id":d}})),
 db.get(json!({"table":"executor_tasks","columns":["id","type","status","error_code","last_lease_device_id","created_at"],"where":{"team_id":t},"where_between":{"created_at":period(b-Duration::hours(3),b)}})))?;
        ensure!(dev.len() == 1 && number(&dev[0]["id"])? == d, "device");
        let mut fac = dev[0]["reported_facilities"].clone();
        if let Some(raw) = fac.as_str() {
            fac = serde_json::from_str(raw)?
        }
        let mut entries = fac.as_array().context("facilities")?.iter().filter(|v| {
            v["clinic_id"] == clinic
                || v["clinic_id"]
                    .as_u64()
                    .is_some_and(|i| i.to_string() == clinic)
        });
        let entry = entries.next().context("clinic")?;
        ensure!(entries.next().is_none(), "duplicate clinic");
        let ok = entry["auth_status"] == "ok";
        let last = &mut state["auth"][format!("{t}/{d}")];
        hit |= last.as_bool().unwrap_or(true) != ok;
        *last = json!(ok);
        let (mut on, mut off) = (false, false);
        for task in tasks {
            let success = task["type"] == "ehr_read" && task["status"] == "succeeded";
            if number(&task["last_lease_device_id"]).ok() == Some(d) {
                on |= success
            } else {
                off |= success || task["error_code"] == "precondition_failed"
            }
        }
        hit |= off && !on;
    }
    Ok(hit)
}
async fn weekly(c: &Value, w: &Value, b: Time, state: &mut Value, db: &Database) -> Result<bool> {
    use chrono::Datelike;
    let day = b.date_naive().to_string();
    if w["enabled"] != true
        || b.weekday() != chrono::Weekday::Mon
        || b.num_seconds_from_midnight() < 2400
        || state["weekly"] == day
    {
        return Ok(false);
    }
    let mut weekly = c.clone();
    for key in ["weekly_docs", "weekly_schedule"] {
        weekly["queries"][key] = json!([w["queries"][&key[7..]], c["queries"]["doc_total"][1]])
    }
    let (docs, schedules) = tokio::try_join!(
        query(&weekly, "weekly_docs", b),
        query(&weekly, "weekly_schedule", b)
    )?;
    let mut ids = BTreeSet::new();
    for (data, is_docs) in [(&docs, true), (&schedules, false)] {
        let mut seen = BTreeSet::new();
        for row in data {
            let t = number(&row["tm"])?;
            ensure!(t > 0 && seen.insert(t), "invalid team");
            ids.insert(t);
            if is_docs {
                ensure!(
                    number(&row["runs"])? > 0
                        && number(&row["processed"])? == 0
                        && number(&row["skipped"])? > 0,
                    "docs aggregate"
                )
            } else {
                ensure!(
                    number(&row["n"])? > 0
                        && (row["valid"].is_null()
                            || row["valid"] == ""
                            || number(&row["valid"])? == 0),
                    "schedule aggregate"
                )
            }
        }
    }
    let mut known = 0;
    for batch in ids.into_iter().collect::<Vec<_>>().chunks(500) {
        let teams = db
            .get(json!({"table":"teams","columns":["id","ehr_vendor"],"where_in":{"id":batch}}))
            .await?;
        ensure!(teams.len() == batch.len(), "vendors");
        for t in teams {
            let id = number(&t["id"])?;
            ensure!(batch.contains(&id), "team");
            if field(&t, "ehr_vendor")?.eq_ignore_ascii_case(field(c, "known_vendor")?)
                && docs.iter().any(|d| number(&d["tm"]).ok() == Some(id))
            {
                known += 1
            }
        }
    }
    state["weekly"] = json!(day);
    state["known"] = json!(known);
    Ok(!docs.is_empty() || !schedules.is_empty())
}
async fn check(c: &Value, b: Time, dry: bool) -> Result<(Vec<&str>, String)> {
    let db = Database::new(c).await?;
    let rules = audit::load(&path(c, "rules")?)?;
    let p = path(c, "state")?;
    let _lock = if dry {
        None
    } else {
        let f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(p.with_extension("lock"))?;
        f.try_lock()?;
        Some(f)
    };
    let mut state = audit::load(&p)?;
    ensure!(
        state.is_object() && (c.get("history").is_none() || state["end"].is_i64()),
        "missing initial state"
    );
    ensure!(
        dry || state["end"].as_i64().is_none_or(|t| t < b.timestamp()),
        "duplicate run"
    );
    let wait=db.get(json!({"table":"executor_tasks","columns":["id","status","created_at","updated_at"],"where":{"team_id":number(&c["wait_team"])?},"where_between":{"created_at":period(b-Duration::hours(3),b)}}));
    let (q, tasks) = tokio::try_join!(async { collect(c, b).await.context("logs") }, async {
        wait.await.context("wait_query")
    })?;
    let mut hits = judge(&q, c, &rules, b, &mut state).context("judgement")?;
    let mut late = 0;
    for row in tasks {
        late += u64::from(slow(&row).context("wait_timing")?)
    }
    if late >= number(&c["wait_limit"])? {
        hits.push("wait120")
    }
    let urgent = promotions(&q, &mut state)?;
    let mut failed = 0;
    for (team, since) in &urgent {
        let (dev,bad)=tokio::try_join!(db.get(json!({"table":"executor_devices","columns":["id","is_primary"],"where":{"team_id":team}})),
 db.get(json!({"table":"executor_tasks","columns":["id","error_code"],"where":{"team_id":team,"status":"failed"},"where_between":{"updated_at":period(*since,b)}})))?;
        ensure!(!dev.is_empty(), "missing devices");
        failed += bad.len();
    }
    if !urgent.is_empty() {
        hits.push("primary_promoted")
    }
    let (doc, follow) = tokio::join!(
        documents(&q, c, &db),
        devices(&db, &rules["primary_followup"]["teams"], b, &mut state)
    );
    if let Some(reason) = document_reason(doc) {
        hits.push(reason)
    }
    if follow.context("device_followup")? {
        hits.push("primary_followup")
    }
    if !dry && weekly(c, &rules["weekly_skip"], b, &mut state, &db).await? {
        hits.push("weekly_skip")
    }
    state["hits"] = json!(hits);
    let hits = standing(c, hits, dry)?;
    let summary = format!(
        "COUNT queries={} errors={} wait120={} documents={} promoted={} failures={}",
        q.len(),
        count(&q, "errors", "n")?,
        late,
        count(&q, "doc_total", "n")?,
        urgent.len(),
        failed
    );
    if !dry {
        let bytes = serde_json::to_vec(&state)?;
        if c.get("history").is_some() {
            let dir = path(c, "history")?.join(b.format("%Y%m%d-%H%M").to_string());
            fs::create_dir(&dir)?;
            let report = format!(
                "{}\n{summary}\nRUN_DIR {}\n",
                header(c, b, &hits)?,
                dir.display()
            );
            publish(&dir.join("summary.txt"), report.as_bytes(), false)?;
            let mut results = json!({});
            // Retain only aggregate fields needed for the next scheduled comparison.
            for key in ["bedrock", "fax_chatwork_routes", "fax_stages"] {
                results[key] =
                    json!({"status":"Complete","rows":q.get(key).context("missing history")?});
            }
            let evidence = json!({"window_jst":period(b-Duration::hours(3),b),"results":results,"state":state});
            let file = dir.join("extra.json");
            publish(&file, &serde_json::to_vec(&evidence)?, false)?;
            ensure!(
                audit::load(&file)? == evidence
                    && fs::read(dir.join("summary.txt"))? == report.as_bytes(),
                "history mismatch"
            );
        }
        atomic(&p, &bytes)?;
        ensure!(fs::read(&p)? == bytes, "backend state mismatch");
    }
    Ok((hits, summary))
}
// Reasons the job owner raises on every scheduled window (for example a
// manual review that must run even when no rule fires), like the shell
// wrapper did after the rules: shown in the header (stdout and the saved
// summary) but never stored as judged hits. Dry runs stay as judged.
fn standing<'a>(c: &'a Value, mut hits: Vec<&'a str>, dry: bool) -> Result<Vec<&'a str>> {
    let Some(list) = c.get("standing") else {
        return Ok(hits);
    };
    for reason in list.as_array().context("standing")? {
        let reason = reason.as_str().context("standing")?;
        ensure!(
            !reason.is_empty()
                && reason
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "invalid standing reason"
        );
        if !dry && !hits.contains(&reason) {
            hits.push(reason)
        }
    }
    Ok(hits)
}
fn header(c: &Value, b: Time, hits: &[&str]) -> Result<String> {
    let prefix = field(c, "prefix")?;
    let window = format!(
        "{}..{}",
        (b - Duration::hours(3)).format("%FT%R%:z"),
        b.format("%FT%R%:z")
    );
    if hits.is_empty() {
        Ok(format!("{prefix}_QUIET window={window}"))
    } else {
        Ok(format!(
            "{prefix}_ATTENTION window={window} reasons={}",
            hits.join(",")
        ))
    }
}
pub fn run(args: &[String], c: &Value) -> Result<()> {
    if args == ["--replay-extra"] {
        let s = audit::load(&path(c, "fixture")?)?;
        let mut q = Data::new();
        for (key, data) in s["results"].as_object().context("missing aggregates")? {
            ensure!(data["status"] == "Complete", "incomplete aggregates");
            q.insert(
                key.clone(),
                data["rows"].as_array().context("rows")?.clone(),
            );
        }
        for k in [
            "fax_chatwork_routes",
            "fax_stages",
            "bedrock",
            "ehr_executor_timing",
        ] {
            ensure!(q.contains_key(k), "missing aggregate");
        }
        let hits = judge(
            &q,
            c,
            &audit::load(&path(c, "rules")?)?,
            now(c)?,
            &mut c.get("prior").cloned().unwrap_or_else(|| json!({})),
        )?;
        println!(
            "REPLAY_EXTRA aggregates={} hits={}",
            q.len(),
            hits.join(",")
        );
        return Ok(());
    }
    if args == ["--check-rules"] {
        let mut state = json!({});
        let rules = audit::load(&path(c, "rules")?)?;
        let mut data = Data::new();
        let b = now(c)?;
        let empty = judge(&data, c, &rules, b, &mut state)?;
        ensure!(empty.is_empty(), "unexpected empty-window alert");
        data.insert("bedrock".into(), vec![json!({"status_label":"503","n":1})]);
        data.insert(
            "unified_failed".into(),
            vec![json!({"all_endpoints":1,"streaming":0})],
        );
        let hits = judge(&data, c, &rules, b + Duration::hours(3), &mut state)?;
        ensure!(
            hits.contains(&"bedrock_5xx") && hits.contains(&"unified_all_failed"),
            "missed combined alert"
        );
        println!("BACKEND_RULES_OK queries={}", names(c)?.len());
        return Ok(());
    }

    ensure!(
        args.is_empty() || args == ["--dry-run"],
        "backend [--dry-run]"
    );
    let b = now(c)?.with_second(0).unwrap().with_nanosecond(0).unwrap();
    let dry = !args.is_empty();
    standing(c, vec![], dry)?;
    match remote::block(check(c, b, dry)) {
        Ok((h, summary)) => {
            println!("{}\n{summary}", header(c, b, &h)?);
            if args.is_empty() && c.get("history").is_some() {
                println!(
                    "RUN_DIR {}",
                    path(c, "history")?
                        .join(b.format("%Y%m%d-%H%M").to_string())
                        .display()
                );
            }
        }
        Err(e) => {
            let stage = match e.to_string().as_str() {
                "logs" => "logs",
                "wait_query" => "wait_query",
                "judgement" => "judgement",
                "wait_timing" => "wait_timing",
                "device_followup" => "device_followup",
                _ => "other",
            };
            eprintln!("backend stage={stage}");
            println!("{}", header(c, b, &standing(c, vec!["incomplete"], dry)?)?);
            anyhow::bail!("incomplete backend evidence")
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unresolved_fax_is_an_alert_not_a_delivery_result() -> Result<()> {
        let mut q = Data::new();
        q.insert(
            "fax_chatwork_routes".into(),
            vec![json!({"route_label":"route_unknown","n":1})],
        );
        assert_eq!(fax(&q)?, (false, true));
        q.insert(
            "fax_stages".into(),
            vec![json!({"stage_label":"received","team_label":"1","n":1})],
        );
        assert_eq!(fax(&q)?, (true, true));
        Ok(())
    }
    #[test]
    fn document_threshold_and_incomplete_are_distinct() -> Result<()> {
        let db = Database {
            http: remote::client()?,
            url: reqwest::Url::parse("https://example.org")?,
            headers: Default::default(),
        };
        let cfg = json!({"row_cap":1000,"window_min":5,"team_min":3});
        let mut q = Data::new();
        q.insert("doc_total".into(), vec![json!({"n":16})]);
        q.insert(
            "doc_files".into(),
            vec![json!({"n":16,"patient_label":"42","file_label":"0001"})],
        );
        assert_eq!(
            document_reason(remote::block(documents(&q, &cfg, &db))),
            Some("document_file_job_failed")
        );
        q.clear();
        q.insert("doc_total".into(), vec![json!({"n":1001})]);
        assert_eq!(
            document_reason(remote::block(documents(&q, &cfg, &db))),
            Some("document_file_job_failed_incomplete")
        );
        Ok(())
    }
    #[test]
    fn standing_reasons_wake_quiet_scheduled_windows_only() -> Result<()> {
        let b = parse_time("2026-12-20T15:40:00+09:00")?;
        let mut c = json!({"prefix":"AIS_BE"});
        let quiet = "AIS_BE_QUIET window=2026-12-20T12:40+09:00..2026-12-20T15:40+09:00";
        assert_eq!(header(&c, b, &standing(&c, vec![], false)?)?, quiet);
        c["standing"] = json!(["no_primary_review"]);
        assert_eq!(
            header(&c, b, &standing(&c, vec![], false)?)?,
            "AIS_BE_ATTENTION window=2026-12-20T12:40+09:00..2026-12-20T15:40+09:00 reasons=no_primary_review"
        );
        assert_eq!(
            standing(&c, vec!["wait120", "no_primary_review"], false)?,
            ["wait120", "no_primary_review"]
        );
        assert_eq!(
            standing(&c, vec!["incomplete"], false)?,
            ["incomplete", "no_primary_review"]
        );
        assert_eq!(header(&c, b, &standing(&c, vec![], true)?)?, quiet);
        for bad in [
            json!(["no primary"]),
            json!([""]),
            json!("no_primary_review"),
            json!([1]),
        ] {
            c["standing"] = bad;
            assert!(standing(&c, vec![], false).is_err());
        }
        Ok(())
    }
    #[test]
    fn boundary() {
        let t = parse_time("2025-01-02T00:00:00+09:00").unwrap();
        assert_eq!(window("bedrock_today", t).1, t - Duration::days(1));
        assert_eq!(window("exc_prev", t).2, t - Duration::hours(3));
        assert_eq!(window("weekly_docs", t).1, t - Duration::days(7));
        assert!(number(&json!("1.5")).is_err());
        let mut v = json!({"status":"succeeded","created_at":"2025-01-01 00:00:00","updated_at":"2025-01-01 00:02:00"});
        assert!(!slow(&v).unwrap());
        v["updated_at"] = json!("2025-01-01 00:02:01");
        assert!(slow(&v).unwrap());
    }
    #[test]
    fn incomplete_routes_are_never_quiet() {
        let c = json!({"direct_limit":9,"route_limit":40});
        let mut q = Data::new();
        q.insert("direct_ehr".into(), vec![json!({"n":"9","bin_index":"0"})]);
        assert!(!routing(&q, &c).unwrap());
        q.get_mut("direct_ehr").unwrap()[0]["n"] = json!(10);
        assert!(routing(&q, &c).unwrap());
        q.insert(
            "chatwork_403_collision_prev".into(),
            vec![json!({"ambiguous_buckets":1})],
        );
        assert!(routing(&q, &c).is_err());
    }
    #[test]
    fn restoration_does_not_hide_next_promotion() {
        let mut state = json!({});
        let mut q = Data::new();
        for (old, new, expected) in [(1, 2, 1), (2, 1, 0), (1, 2, 1)] {
            q.insert("primary_promoted".into(),vec![json!({"@timestamp":"2025-01-02 00:00:00","pd_team":"1","pd_device":new,"pd_prev":old.to_string()})]);
            assert_eq!(promotions(&q, &mut state).unwrap().len(), expected);
        }
    }
}
#[test]
fn opaque_task_identifiers_remain_distinct_across_pages() -> Result<()> {
    let mut seen = BTreeSet::new();
    for id in [
        json!("01ARZ3NDEKTSV4RRFFQ69G5FAV"),
        json!("01ARZ3NDEKTSV4RRFFQ69G5FAW"),
        json!(9007199254740992u64),
        json!(9007199254740993u64),
    ] {
        assert!(seen.insert(row_key(&id)?));
        assert!(!seen.insert(row_key(&id)?));
    }
    assert!(!seen.insert(row_key(&json!("9007199254740993"))?));
    for bad in [
        json!(""),
        json!(null),
        json!({}),
        json!("bad id"),
        json!(1.5),
    ] {
        assert!(row_key(&bad).is_err())
    }
    Ok(())
}
#[test]
fn sparse_exceptions_count_without_hiding_missing_evidence() -> Result<()> {
    assert_eq!(exception_count(&json!({"n":"2"}))?, 2);
    assert_eq!(
        exception_count(
            &json!({"n":"4","exc":"ZoomPhoneOperationException","recording_pending":"3"})
        )?,
        1
    );
    for bad in [
        json!({"n":"2","exc":"ZoomPhoneOperationException"}),
        json!({"n":"1","exc":"ZoomPhoneOperationException","recording_pending":"2"}),
        json!({"n":"1","recording_pending":"1"}),
        json!({"exc":"other"}),
    ] {
        assert!(exception_count(&bad).is_err())
    }
    Ok(())
}
