// Reproduce the existing read-only settlement monitor. No order or trading API.
use super::*;
use chrono::{Datelike, Duration, NaiveDate, Timelike};
const UNIT: i128 = 10_000;
const LEVELS: [&str; 4] = ["OK", "接近", "切迫", "割れ"];
fn fixed(value: &Value) -> Result<i128> {
    let text = value.to_string();
    let s = value.as_str().unwrap_or(&text);
    let (i, f) = s
        .trim_start_matches('-')
        .split_once('.')
        .unwrap_or((s.trim_start_matches('-'), ""));
    ensure!(
        !i.is_empty()
            && i.len() <= 14
            && f.len() <= 4
            && i.bytes().chain(f.bytes()).all(|b| b.is_ascii_digit())
            && !s.starts_with("--"),
        "invalid amount"
    );
    let amount = i.parse::<i128>()? * UNIT + format!("{f:0<4}").parse::<i128>()?;
    Ok(if s.starts_with('-') { -amount } else { amount })
}
fn units(v: &Value) -> Result<i128> {
    let x = fixed(v)?;
    ensure!(x % UNIT == 0, "fractional quantity");
    Ok(x / UNIT)
}
fn compute(position: &Value, snapshot: &Value, price: &Value, required: i128) -> Result<Value> {
    let inst = &position["instrument"];
    let thresholds = &position["thresholds"];
    ensure!(inst["side"] == "buy", "unsupported instrument");
    let grams = units(&inst["grams_per_lot"])? * units(&inst["lots"])?;
    let entry = fixed(&inst["entry_jpy_per_g"])?;
    let pt = fixed(price)?;
    ensure!(
        grams > 0
            && grams <= 1_000_000_000
            && entry > 0
            && pt > 0
            && required > 0
            && required < 10i128.pow(22),
        "invalid amounts"
    );
    let cash = fixed(&snapshot["cash_jpy"])?;
    let mtm = (pt - entry) * grams;
    let received = cash + mtm;
    let excess = received - required;
    let critical = fixed(&thresholds["critical_distance_pct"])?;
    let approach = fixed(&thresholds["approach_distance_pct"])?;
    ensure!(
        critical >= 0 && critical <= approach && approach <= 100 * UNIT,
        "thresholds"
    );
    let risk = excess * 100 * UNIT;
    let cost = pt * grams;
    let rank = if excess <= 0 {
        3
    } else if risk <= cost * critical {
        2
    } else if risk <= cost * approach {
        1
    } else {
        0
    };
    let line = (entry * grams - cash + required) as f64 / (UNIT * grams) as f64;
    let delta = excess as f64 / (UNIT * grams) as f64;
    let amount = |v: i128| i64::try_from(v / UNIT);
    let round = |v: f64| (v * 100.).round_ties_even() / 100.;
    Ok(
        json!({"level":LEVELS[rank],"price_jpy_per_g":price.as_str().map_or_else(||price.to_string(),str::to_owned),"mtm_jpy":amount(mtm)?,"mtm_pct":round((pt-entry)as f64*100./entry as f64),"cash_jpy":amount(cash)?,"received_margin_jpy":amount(received)?,"required_margin_jpy":amount(required)?,"excess_jpy":amount(excess)?,"shortfall_line_jpy_per_g":format!("{line:.2}"),"distance_yen_per_g":format!("{delta:.2}"),"distance_pct":round(excess as f64*100./cost as f64)}),
    )
}
fn date(s: &str) -> Result<NaiveDate> {
    Ok(NaiveDate::parse_from_str(s, "%F")?)
}
fn expected(t: DateTime<FixedOffset>, c: &Value) -> Result<NaiveDate> {
    let holidays = c["holidays"].as_array().context("holiday calendar")?;
    let mut d = t.date_naive();
    if (t.hour(), t.minute()) < (16, 45) {
        d -= Duration::days(1)
    }
    while d.weekday().num_days_from_monday() >= 5 || holidays.contains(&json!(d.to_string())) {
        d -= Duration::days(1)
    }
    Ok(d)
}
fn margin(text: &str) -> Result<Value> {
    let period = regex::Regex::new(
        r"(\d{4})年(\d{1,2})月(\d{1,2})日[～~](?:(\d{4})年)?(\d{1,2})月(\d{1,2})日",
    )?;
    let n = period.captures(text).context("missing period")?;
    let price = regex::Regex::new(r"<td[^>]*>\s*銀\s*</td>\s*<td[^>]*>\s*([\d,]+)円\s*</td>")?;
    let yen = price.captures(text).context("margin price")?[1]
        .replace(',', "")
        .parse::<u64>()?;
    let start = NaiveDate::from_ymd_opt(n[1].parse()?, n[2].parse()?, n[3].parse()?)
        .context("start date")?;
    let month = n[5].parse()?;
    let end_year = n
        .get(4)
        .map(|s| s.as_str().parse::<i32>())
        .transpose()?
        .unwrap_or(start.year() + i32::from(month < start.month()));
    let end = NaiveDate::from_ymd_opt(end_year, month, n[6].parse()?).context("end date")?;
    ensure!(end >= start && yen > 0, "invalid margin");
    Ok(
        json!({"period_start":start.to_string(),"period_end":end.to_string(),"margin_per_lot_jpy":yen}),
    )
}
fn price(raw: &[u8], series: &str, day: NaiveDate) -> Result<Value> {
    let (text, _, bad) = encoding_rs::SHIFT_JIS.decode(raw);
    ensure!(!bad, "encoding");
    let mut input = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes());
    let mut records = input.records();
    let header = records
        .find_map(|r| r.ok().filter(|row| row.get(0) == Some("銘柄コード")))
        .context("csv header")?;
    let index = |s| {
        header
            .iter()
            .position(|name| name == s)
            .context("missing column")
    };
    let mut found = None;
    let mut others = json!({});
    for row in records {
        let r = row?;
        let Some(code) = r.get(index("銘柄名称")?) else {
            continue;
        };
        if !code.starts_with("FUT_SILV_") {
            continue;
        }
        let value = r.get(index("清算価格")?).context("price")?;
        if code != series {
            others[r.get(index("限月")?).context("contract")?] = json!(value);
            continue;
        }
        ensure!(
            found.is_none()
                && r.get(index("原資産名称")?) == Some("銀")
                && fixed(&json!(value))? > 0,
            "series"
        );
        let days = r
            .get(index("残日数")?)
            .context("remaining")?
            .parse::<i64>()?;
        found = Some(
            json!({"as_of":day.to_string(),"series":series,"settle_jpy_per_g":value,"remaining_days":days}),
        );
    }
    let mut result = found.context("no series")?;
    result["other_months"] = others;
    Ok(result)
}
fn read(file: &Path) -> Result<Vec<Value>> {
    if !file.try_exists()? {
        return Ok(vec![]);
    }
    fs::read_to_string(file)?
        .lines()
        .filter(|s| !s.trim().is_empty())
        .map(|s| Ok(serde_json::from_str(s)?))
        .collect()
}
fn append(file: &Path, v: &Value) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(file)?;
    writeln!(&mut f, "{v}")?;
    f.sync_all()?;
    Ok(())
}
async fn get(url: &str) -> Result<Vec<u8>> {
    ensure!(url.starts_with("https://"), "expected HTTPS");
    remote::bytes(remote::client()?.get(url)).await
}
async fn latest(c: &Value, series: &str) -> Result<Value> {
    let index = field(c, "index_url")?;
    let html = String::from_utf8(get(index).await?)?;
    let re = regex::Regex::new(r#"href="([^"]*/rb(\d{8})\.csv)""#)?;
    let m = re.captures(&html).context("csv link")?;
    let base = reqwest::Url::parse(index)?;
    let url = base.join(&m[1])?;
    ensure!(url.origin() == base.origin(), "unexpected origin");
    let mut row = price(
        &get(url.as_str()).await?,
        series,
        NaiveDate::parse_from_str(&m[2], "%Y%m%d")?,
    )?;
    row["source_url"] = json!(url.as_str());
    Ok(row)
}
fn yen(n: i64) -> String {
    let raw = n.unsigned_abs().to_string();
    let mut out = if n < 0 { "-".to_owned() } else { String::new() };
    for (i, c) in raw.chars().enumerate() {
        if i != 0 && (raw.len() - i).is_multiple_of(3) {
            out.push(',')
        }
        out.push(c)
    }
    out
}
fn notification(status: &Value, current: usize, at: NaiveDate, title: &str) -> Result<String> {
    let price = field(status, "price_jpy_per_g")?.parse::<f64>()?;
    let line = field(status, "shortfall_line_jpy_per_g")?;
    let distance = status["distance_pct"].as_f64().context("distance")?;
    let excess = yen(status["excess_jpy"].as_i64().context("excess")?);
    let mtm = yen(status["mtm_jpy"].as_i64().context("mtm")?);
    let summary = format!(
        "清算値 {price:.1}円/g（{at}付 JPX）、不足ライン {line}円/g、距離 {distance:.2}%、余裕額 {excess}円、含み損益 {mtm}円"
    );
    Ok(match current {
        3 => format!("【即時】{title}が不足ラインを割った。{summary}。代表の入金判断が要る。"),
        1 | 2 => format!(
            "【緊急度 {}】{title}が{}に入った。{summary}。",
            if current == 2 { "高" } else { "中" },
            LEVELS[current]
        ),
        _ => anyhow::bail!("invalid escalation"),
    })
}
pub fn run(args: &[String], c: &Value) -> Result<()> {
    let apply = args == ["--cron"];
    ensure!(
        apply || args.is_empty() || args == ["--dry-run"],
        "invalid arguments"
    );
    ensure!(
        !apply || c.get("fixture").is_none() && c.get("as_of").is_none(),
        "live only"
    );
    let broker = c["broker"].as_str().unwrap_or("取引先");
    let screen = c["screen"].as_str().unwrap_or("取引");
    let title = format!("{broker} 銀建玉");
    let dir = path(c, "directory")?;

    let lock = fs::File::open(&dir)?;
    lock.try_lock()?;
    let t = now(c)?;
    let today = t.date_naive();
    let position = audit::load(&dir.join("position.json"))?;
    if field(&position, "status")? != "open" {
        if !apply {
            println!("inactive")
        }
        return Ok(());
    }
    let instr = &position["instrument"];
    let series = field(instr, "jpx_series")?;
    let snap = position["snapshots"]
        .as_array()
        .and_then(|v| v.last())
        .context("missing snapshot")?;
    let taken = parse_time(field(snap, "taken_at")?)?;
    ensure!(taken <= t, "snapshot from future");
    let end = date(field(instr, "last_trade_date")?)?;
    let expected = expected(t, c)?.min(end);
    let prices = dir.join("silver_settlement_history.jsonl");
    let margins = dir.join("margin_history.jsonl");
    let mut records = read(&prices)?;
    let mut terms = read(&margins)?;
    let mut problems = vec![];
    if apply && today <= end {
        let (settle, table) = remote::block(async {
            Ok(tokio::join!(latest(c, series), async {
                let link = field(c, "margin_url")?;
                let html = String::from_utf8(get(link).await?)?;
                let mut row = margin(&html_escape::decode_html_entities(&html))?;
                row["source_url"] = json!(link);
                Ok::<Value, anyhow::Error>(row)
            }))
        })?;
        match settle {
            Ok(mut v) if date(field(&v, "as_of")?)? <= today => {
                if !records
                    .iter()
                    .any(|r| r["series"] == series && r["as_of"] == v["as_of"])
                {
                    v["fetched_at"] = json!(t.to_rfc3339());
                    append(&prices, &v)?;
                    records.push(v);
                }
            }
            _ => problems.push("settlement unavailable"),
        }
        match table {
            Ok(mut v) => {
                if !terms.iter().any(|r| {
                    r["period_start"] == v["period_start"]
                        && r["margin_per_lot_jpy"] == v["margin_per_lot_jpy"]
                }) {
                    v["fetched_at"] = json!(t.to_rfc3339());
                    append(&margins, &v)?;
                    terms.push(v);
                }
            }
            _ => problems.push("margin table unavailable"),
        }
    }
    let latest = records
        .iter()
        .filter(|v| v["series"] == series)
        .max_by_key(|v| v["as_of"].as_str());
    let fallback = format!("{screen}画面（JPX未取得）");
    let (at, rate, fetched, source) = match latest {
        Some(v) => (
            date(field(v, "as_of")?)?,
            &v["settle_jpy_per_g"],
            field(v, "fetched_at")?,
            "JPX清算値",
        ),
        None => (
            taken.date_naive(),
            &snap["price_jpy_per_g"],
            field(snap, "taken_at")?,
            fallback.as_str(),
        ),
    };
    ensure!(at <= today, "future price");
    let stale = latest.is_none() || at < expected;
    let mut required = fixed(&snap["required_margin_jpy"])?;
    let snapshot_required = required;
    let mut note = format!("{screen}画面の値（{broker}の証拠金表で未確認）");
    terms.sort_by_key(|v| v["period_start"].as_str().unwrap_or("").to_string());
    for v in terms.iter().rev() {
        if date(field(v, "period_start")?)? <= today {
            if date(field(v, "period_end")?)? >= taken.date_naive() {
                required = fixed(&v["margin_per_lot_jpy"])? * units(&instr["lots"])?;
                let range = format!("{}〜{}", field(v, "period_start")?, field(v, "period_end")?);
                note = if required == snapshot_required {
                    format!("{screen}画面と{broker}の証拠金表（{range}）が一致")
                } else {
                    format!(
                        "{broker}の証拠金表（{range}）で再計算。{screen}画面は {} 円",
                        yen(i64::try_from(snapshot_required / UNIT)?)
                    )
                };
            }
            break;
        }
    }
    let mut status = compute(&position, snap, rate, required)?;
    let age = (t - taken).num_days();
    for(k,v)in json!({"generated_at":t.to_rfc3339(),"price_source":source,"price_as_of":at.to_string(),"price_fetched_at":fetched,"price_stale":stale,"required_margin_note":note,"snapshot_taken_at":snap["taken_at"],"snapshot_age_days":age,"snapshot_stale":age>=7,"spot_reference_jpy_per_g":null,"problems":problems}).as_object().unwrap(){status[k]=v.clone()}
    status["formula"] = json!({"mtm":"(price - entry) * grams","received_margin":"cash + mtm","excess":"received_margin - required","shortfall_line":"entry - (cash - required) / grams"});
    status["generated_note"] = json!("aw-job settlement の生成物。手で直さない");
    let target = dir.join("status.json");
    if !apply {
        let old = audit::load(&target)?;
        let fields = [
            "price_source",
            "formula",
            "distance_yen_per_g",
            "required_margin_note",
            "snapshot_taken_at",
            "snapshot_stale",
            "spot_reference_jpy_per_g",
            "problems",
            "price_as_of",
            "price_stale",
            "price_jpy_per_g",
            "mtm_jpy",
            "mtm_pct",
            "cash_jpy",
            "received_margin_jpy",
            "required_margin_jpy",
            "excess_jpy",
            "shortfall_line_jpy_per_g",
            "distance_pct",
            "level",
        ];
        let same = fields.iter().filter(|&&k| status[k] == old[k]).count();
        println!("comparison={same}/{}", fields.len());
        ensure!(same == fields.len(), "status mismatch");
        return Ok(());
    }
    let memo = dir.join("alert_state.json");
    let mut state = audit::load(&memo)?;
    let rank = |v: &Value| LEVELS.iter().position(|s| v == *s).context("level");
    let mut alerts = vec![];
    if today > end {
        if state["expiry_notified"].is_null() {
            alerts.push(format!("【緊急度 中】{title}の納会日を過ぎた。決済結果の画面かメールをもらえれば監視を閉じる。"));
            state["expiry_notified"] = json!(today.to_string())
        }
    } else {
        let prior = if state["notified_level"].is_null() {
            0
        } else {
            rank(&state["notified_level"])?
        };
        let current = rank(&status["level"])?;
        if current > prior || current == 3 && state["notified_as_of"] != at.to_string() {
            alerts.push(notification(&status, current, at, &title)?)
        }
        state["notified_level"] = status["level"].clone();
        state["notified_as_of"] = json!(at.to_string());
        if stale && t.hour() >= 20 && state["stale_notified_for"] != expected.to_string() {
            alerts.push(format!("【緊急度 低】{title}の価格が古い。{expected}付の清算値がまだ取れない。最新は {at}付。"));
            state["stale_notified_for"] = json!(expected.to_string())
        }
    }
    if !problems.is_empty() && t.hour() >= 20 && state["problem_notified_on"] != today.to_string() {
        alerts.push(format!(
            "【緊急度 低】{title}の取得で問題あり: {}",
            problems.join(" / ")
        ));
        state["problem_notified_on"] = json!(today.to_string())
    }
    atomic(&target, &serde_json::to_vec_pretty(&status)?)?;
    for msg in &alerts {
        append(
            &dir.join("alerts.jsonl"),
            &json!({"at":t.to_rfc3339(),"level":status["level"],"as_of":at.to_string(),"text":msg}),
        )?;
        println!("{msg}")
    }
    atomic(&memo, &serde_json::to_vec(&state)?)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn escalation_message() -> Result<()> {
        let status = json!({"price_jpy_per_g":"99","shortfall_line_jpy_per_g":"100.00","distance_pct":-1.0,"excess_jpy":-10000,"mtm_jpy":-3210000});
        let at = date("2026-01-01")?;
        let alert = notification(&status, 3, at, "example")?;
        assert!(
            alert.starts_with("【即時】")
                && alert.contains("余裕額 -10,000円、含み損益 -3,210,000円")
        );
        assert!(notification(&status, 2, at, "example")?.starts_with("【緊急度 高】"));
        assert!(notification(&status, 1, at, "example")?.starts_with("【緊急度 中】"));
        assert!(notification(&status, 0, at, "example").is_err());
        Ok(())
    }
    #[test]
    fn exact_boundaries() -> Result<()> {
        let p = json!({"instrument":{"side":"buy","grams_per_lot":10,"lots":1,"entry_jpy_per_g":"1.10"},"thresholds":{"critical_distance_pct":10,"approach_distance_pct":20}});
        for (cash, level) in [(2, "割れ"), (3, "切迫"), (4, "接近"), (5, "OK")] {
            let v = compute(&p, &json!({"cash_jpy":cash}), &json!("1.00"), UNIT)?;
            assert_eq!(v["level"], level)
        }
        assert!(fixed(&json!("0.00001")).is_err());
        Ok(())
    }
    #[test]
    fn rollovers() -> Result<()> {
        let row = margin("2024年12月30日～1月3日 <td>銀</td><td>1,000円</td>")?;
        assert_eq!(row["period_end"], "2025-01-03");
        assert_eq!(
            expected(
                parse_time("2025-01-06T16:44:00+09:00")?,
                &json!({"holidays":["2025-01-03"]})
            )?
            .to_string(),
            "2025-01-02"
        );
        Ok(())
    }
}
