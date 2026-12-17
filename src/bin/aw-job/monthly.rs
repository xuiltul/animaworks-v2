use super::*;
use chrono::Datelike;
use futures_util::{StreamExt, TryStreamExt, stream};
use remote::{bytes, fetch};
type Rows = Vec<Vec<String>>;
fn decode(data: &[u8]) -> Result<Rows> {
    let (text, _, bad) = encoding_rs::SHIFT_JIS.decode(data);
    ensure!(!bad, "invalid encoding");
    let mut csv = csv::ReaderBuilder::new()
        .flexible(true)
        .has_headers(false)
        .from_reader(text.as_bytes());
    let mut rows = vec![];
    for record in csv.records() {
        rows.push(record?.iter().map(str::to_owned).collect())
    }
    ensure!(!rows.is_empty(), "empty CSV");
    Ok(rows)
}
struct Source<'a> {
    http: reqwest::Client,
    base: &'a str,
    token: String,
    month: &'a str,
}
impl Source<'_> {
    async fn group(&self, group: &Value, titles: &[Value]) -> Result<[Rows; 2]> {
        let name = field(group, "name")?;
        let id = group["id"].as_u64().context("group")?;
        let ids=fetch(self.http.post(format!("{}/db/query",self.base)).bearer_auth(&self.token).json(&json!({"table":"teams","columns":["id"],"where":{"corporation_id":id},"order_by":"id","limit":200}))).await?;
        let teams = ids["data"].as_array().context("teams")?;
        ensure!(teams.len() < 200, "team limit");
        let mut requests = vec![(0, None), (1, None), (2, None), (3, None), (4, None)];
        for v in teams {
            requests.push((5, Some(v["id"].as_u64().context("team")?)))
        }
        let mut results=stream::iter(requests.into_iter().map(|(i,team)|async move{
 let body=json!({"month":self.month,"corporation_id":id,"group_by":if matches!(i,0|1|4){"corporation"}else{"team"}});
 let mut req=self.http.get(format!("{}/usage/monthly-csv",self.base)).bearer_auth(&self.token).query(&body);
 match i{
 1=>req=req.query(&[("breakdown","team")]),
 3=>req=req.query(&[("output_format","clinic_recording")]),
 4|5=>req=req.query(&[("output_format","daily")]),
 _=>()
 }
 if let Some(n)=team{req=req.query(&[("team_id",n)])}
 let title=titles[i].as_str().context("section")?.replace("{team_id}",&team.unwrap_or_default().to_string());
 let mut rows=vec![vec![format!("■ {name} {title}")]];
 rows.extend(decode(&bytes(req).await?)?);rows.push(vec![]);
 Ok::<_,anyhow::Error>((usize::from(i>=4),rows))
 })).buffered(4);
        let mut out = [vec![], vec![]];
        while let Some((tab, rows)) = results.try_next().await? {
            out[tab].extend(rows)
        }
        Ok(out)
    }
}
fn batch(tabs: &[String; 2], rows: &[Rows; 2], mut taken: Vec<u64>) -> Result<Value> {
    let mut requests = vec![];
    for (i, title) in tabs.iter().enumerate() {
        let id = (1..i32::MAX as u64)
            .find(|n| !taken.contains(n))
            .context("sheet ids")?;
        taken.push(id);
        let cols = rows[i].iter().map(Vec::len).max().unwrap_or(0);
        ensure!(cols > 0, "empty sheet");
        requests.push(json!({"addSheet":{"properties":{"sheetId":id,"title":title,"gridProperties":{"rowCount":rows[i].len().max(1000),"columnCount":cols.max(26)}}}}));
        let cells=rows[i].iter().map(|r|json!({"values":r.iter().map(|s|json!({"userEnteredValue":{"stringValue":s}})).collect::<Vec<_>>()})).collect::<Vec<_>>();
        requests.push(json!({"updateCells":{"start":{"sheetId":id,"rowIndex":0,"columnIndex":0},"rows":cells,"fields":"userEnteredValue"}}))
    }
    Ok(json!({"requests":requests}))
}
fn existing_tabs(existing: &Value, tabs: &[String; 2]) -> Result<(Vec<u64>, bool)> {
    let mut taken = vec![];
    let mut seen = [false; 2];
    for sh in existing["sheets"].as_array().context("sheets")? {
        let p = &sh["properties"];
        let id = p["sheetId"].as_u64().context("id")?;
        ensure!(!taken.contains(&id), "duplicate sheet id");
        taken.push(id);
        let name = field(p, "title")?;
        if let Some(i) = tabs.iter().position(|s| s == name) {
            ensure!(!seen[i], "duplicate monthly tab");
            seen[i] = true;
        }
    }
    ensure!(seen[0] == seen[1], "partial report exists");
    Ok((taken, seen[0]))
}
async fn export(cfg: &Value, month: &str, apply: bool) -> Result<String> {
    let id = github::valid(field(cfg, "sheet")?)?;
    let endpoint = format!("https://sheets.googleapis.com/v4/spreadsheets/{id}");
    let tabs = [format!("{month} 月次"), format!("{month} 日別")];
    let http = remote::client()?;
    let mut taken = vec![];
    let mut exists = false;
    let token = if apply {
        google::token("AW_V2_SHEETS_TOKEN").await?
    } else {
        String::new()
    };
    if apply {
        let existing = fetch(
            http.get(&endpoint)
                .query(&[("fields", "sheets.properties(title,sheetId)")])
                .bearer_auth(&token),
        )
        .await?;
        (taken, exists) = existing_tabs(&existing, &tabs)?;
    }
    let base = field(cfg, "base_url")?.trim_end_matches('/');
    let url = reqwest::Url::parse(base)?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "invalid API"
    );
    let source = Source {
        http: http.clone(),
        base,
        month,
        token: std::env::var("AW_V2_USAGE_TOKEN")?,
    };
    let titles = cfg["titles"].as_array().context("titles")?;
    ensure!(titles.len() == 6, "section count");
    let groups = cfg["groups"].as_array().context("groups")?;
    ensure!(!groups.is_empty(), "groups");
    let mut result = stream::iter(groups.iter().map(|g| source.group(g, titles))).buffered(2);
    let mut rows = [vec![], vec![]];
    while let Some([a, b]) = result.try_next().await? {
        rows[0].extend(a);
        rows[1].extend(b)
    }
    if apply && !exists {
        let payload = batch(&tabs, &rows, taken)?;
        let receipt = fetch(
            http.post(format!("{endpoint}:batchUpdate"))
                .bearer_auth(&token)
                .json(&payload),
        )
        .await?;
        validate_receipt(&payload, &receipt)?;
    }
    if apply {
        // Never retry a write when the provider response is ambiguous.
        let saved = fetch(
            http.get(format!("{endpoint}/values:batchGet"))
                .query(&[
                    ("ranges", format!("\x27{}\x27", tabs[0])),
                    ("ranges", format!("\x27{}\x27", tabs[1])),
                ])
                .bearer_auth(&token),
        )
        .await?;
        verify_saved(&rows, &saved)?;
        if exists {
            return Ok(format!(
                "USAGE_SHEET_SKIP {month} already written and verified monthly={} daily={}",
                rows[0].len(),
                rows[1].len()
            ));
        }
    }
    Ok(format!(
        "USAGE_SHEET_OK {}{month} monthly={} daily={}",
        if apply { "" } else { "dry-run " },
        rows[0].len(),
        rows[1].len()
    ))
}
fn verify_saved(rows: &[Rows; 2], saved: &Value) -> Result<()> {
    let ranges = saved["valueRanges"]
        .as_array()
        .context("missing readback")?;
    ensure!(ranges.len() == 2, "missing tab");
    for (expected, range) in rows.iter().zip(ranges) {
        let mut actual: Rows = serde_json::from_value(range["values"].clone())?;
        let mut expected = expected.clone();
        for tab in [&mut expected, &mut actual] {
            for row in tab.iter_mut() {
                while row.last().is_some_and(String::is_empty) {
                    row.pop();
                }
            }
            while tab.last().is_some_and(Vec::is_empty) {
                tab.pop();
            }
        }
        ensure!(
            !expected.is_empty() && actual == expected,
            "monthly cell readback mismatch"
        );
    }
    Ok(())
}
fn validate_receipt(payload: &Value, receipt: &Value) -> Result<()> {
    let requests = payload["requests"].as_array().context("batch")?;
    let replies = receipt["replies"].as_array().context("unconfirmed batch")?;
    ensure!(
        requests.len() == 4 && replies.len() == requests.len(),
        "incomplete batch"
    );
    for i in [0, 2] {
        let expected = &requests[i]["addSheet"]["properties"];
        let actual = &replies[i]["addSheet"]["properties"];
        ensure!(
            expected["sheetId"].is_u64()
                && expected["title"].is_string()
                && actual["sheetId"] == expected["sheetId"]
                && actual["title"] == expected["title"],
            "tab mismatch"
        );
    }
    Ok(())
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    let apply = args == ["--apply"];
    ensure!(
        args.is_empty() || args == ["--dry-run"] || apply,
        "unexpected arguments"
    );
    ensure!(
        !apply || (cfg.get("as_of").is_none() && cfg.get("fixture").is_none()),
        "live clock required"
    );
    let month = now(cfg)?
        .date_naive()
        .with_day(1)
        .and_then(|d| d.pred_opt())
        .context("previous month")?
        .format("%Y-%m")
        .to_string();
    match remote::block(export(cfg, &month, apply)) {
        Ok(msg) => println!("{msg}"),
        Err(_) => {
            println!("USAGE_SHEET_ALERT {month} 取得または書き込みの確認が必要です");
            anyhow::bail!("monthly export incomplete")
        }
    }
    Ok(())
}
#[test]
fn literal_csv_and_unique_ids() -> Result<()> {
    let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode("日付,件数\r\n1,2\r\n=1+1\r\n");
    let r = decode(&bytes)?;
    assert_eq!(r[0][0], "日付");
    let data = batch(&["A".into(), "B".into()], &[r.clone(), r], vec![1, 3])?;
    let req = &data["requests"];
    let mut reply = json!({"replies":[req[0],{},req[2],{}]});
    validate_receipt(&data, &reply)?;
    reply["replies"][2]["addSheet"]["properties"]["title"] = json!("wrong");
    assert!(validate_receipt(&data, &reply).is_err());
    assert_eq!(req[0]["addSheet"]["properties"]["sheetId"], 2);
    assert_eq!(req[2]["addSheet"]["properties"]["sheetId"], 4);
    assert_eq!(
        req[1]["updateCells"]["rows"][2]["values"][0]["userEnteredValue"]["stringValue"],
        "=1+1"
    );
    Ok(())
}
#[test]
fn sheet_readback_requires_every_cell() -> Result<()> {
    let rows = [
        vec![vec!["x".into(), "".into()], vec![]],
        vec![vec!["y".into()]],
    ];
    let mut data = json!({"valueRanges":[{"values":[["x"]]},{"values":[["y"]]}]});
    verify_saved(&rows, &data)?;
    data["valueRanges"][0]["values"][0][0] = json!("other");
    assert!(verify_saved(&rows, &data).is_err());
    Ok(())
}
#[test]
fn both_distinct_tabs_are_required_for_readonly_reconciliation() -> Result<()> {
    let tabs = ["Monthly".into(), "Daily".into()];
    let mut data = json!({"sheets":[{"properties":{"title":"Archive","sheetId":0}}]});
    assert!(!existing_tabs(&data, &tabs)?.1);
    data["sheets"]
        .as_array_mut()
        .unwrap()
        .push(json!({"properties":{"title":"Monthly","sheetId":1}}));
    assert!(existing_tabs(&data, &tabs).is_err());
    data["sheets"]
        .as_array_mut()
        .unwrap()
        .push(json!({"properties":{"title":"Monthly","sheetId":2}}));
    assert!(existing_tabs(&data, &tabs).is_err());
    data["sheets"][2]["properties"]["title"] = json!("Daily");
    assert!(existing_tabs(&data, &tabs)?.1);
    data["sheets"][2]["properties"]["sheetId"] = json!(1);
    assert!(existing_tabs(&data, &tabs).is_err());
    Ok(())
}
