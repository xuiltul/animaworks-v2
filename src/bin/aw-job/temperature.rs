use super::*;
use std::collections::BTreeMap;

#[derive(Default)]
struct Batch {
    hot: BTreeMap<String, String>,
    health: BTreeMap<String, String>,
    counts: [usize; 2],
}
fn evaluate(
    c: &Value,
    sensors: &Value,
    state: &mut Value,
    t: DateTime<FixedOffset>,
) -> Result<Batch> {
    let place = field(c, "location")?;
    let threshold = c["threshold"].as_f64().context("threshold")?;
    let grace = chrono::Duration::minutes(
        c["stale_minutes"]
            .as_i64()
            .filter(|v| (1..=1440).contains(v))
            .context("stale")?,
    );
    let pause = chrono::Duration::hours(
        c["dedupe_hours"]
            .as_i64()
            .filter(|v| (1..=168).contains(v))
            .context("dedupe")?,
    );
    let mut batch = Batch::default();
    let fresh = field(sensors, "collected_at")
        .and_then(parse_time)
        .is_ok_and(|stamp| t - stamp <= grace && stamp - t <= chrono::Duration::minutes(2));
    if !fresh {
        batch
            .health
            .insert("stale_data".into(), "stale data".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    for v in sensors["devices"]
        .as_array()
        .context("devices")?
        .iter()
        .filter(|v| v["location"] == place)
    {
        let name = field(v, "name")?;
        ensure!(
            seen.insert(name) && name.len() <= 128 && !name.chars().any(char::is_control),
            "bad sensor"
        );
        let temp = v["temp"]
            .as_f64()
            .or_else(|| v["temp"].as_str()?.parse::<f64>().ok())
            .filter(|v| v.is_finite());
        let reason = if v["online"] == false {
            Some("offline")
        } else if v["temp"].is_null() {
            Some("null_temp")
        } else if temp.is_none() {
            Some("bad_temp")
        } else {
            None
        };
        if let Some(k) = reason {
            batch
                .health
                .insert(format!("{k}:{name}"), format!("{name} {k}"));
            continue;
        }
        if c["exclude_prefix"]
            .as_str()
            .is_some_and(|prefix| !prefix.is_empty() && name.starts_with(prefix))
        {
            continue;
        }
        let temp = temp.unwrap();
        if temp > threshold {
            batch.hot.insert(name.into(), format!("{name} {temp}℃"));
        } else if fresh && let Some(map) = state["overheat"].as_object_mut() {
            map.remove(name);
        }
    }
    if seen.is_empty() {
        batch
            .health
            .insert("no_devices".into(), "no devices".into());
    }
    batch.counts = [batch.hot.len(), batch.health.len()];
    for (k, alerts) in [("health", &mut batch.health), ("overheat", &mut batch.hot)] {
        alerts.retain(|key, _| {
            field(&state[k], key)
                .and_then(parse_time)
                .map_or(true, |last| t - last >= pause || last > t)
        })
    }
    Ok(batch)
}
async fn slack_ready(c: &Value) -> Result<()> {
    let http = remote::client()?;
    let token = std::env::var("AW_V2_SLACK_TOKEN")?;
    let auth = remote::fetch(
        http.post("https://slack.com/api/auth.test")
            .bearer_auth(&token),
    )
    .await?;
    ensure!(
        auth["ok"] == true && auth["bot_id"].is_string(),
        "slack identity"
    );
    let channel = field(c, "channel")?;
    let info = remote::fetch(
        http.get("https://slack.com/api/conversations.info")
            .query(&[("channel", channel)])
            .bearer_auth(&token),
    )
    .await?;
    validate_channel(&info, channel)
}

fn validate_channel(info: &Value, id: &str) -> Result<()> {
    let ch = &info["channel"];
    ensure!(
        info["ok"] == true
            && ch["id"] == id
            && ch["is_member"] == true
            && ch["is_archived"] == false,
        "slack destination unavailable"
    );
    Ok(())
}

#[test]
fn verify_notification_target() {
    let mut v = json!({"ok":true,"channel":{"id":"C","is_member":true,"is_archived":false}});
    assert!(validate_channel(&v, "C").is_ok());
    assert!(validate_channel(&v, "D").is_err());
    v["channel"]["is_archived"] = json!(true);
    assert!(validate_channel(&v, "C").is_err());
}

async fn notify(c: &Value, kind: &str, body: &str, channel: &str) -> Result<String> {
    let http = remote::client()?;
    if channel == "slack" {
        let v=remote::fetch(http.post("https://slack.com/api/chat.postMessage").bearer_auth(std::env::var("AW_V2_SLACK_TOKEN")?).json(&json!({"channel":field(c,"channel")?,"text":body,"mrkdwn":false,"unfurl_links":false}))).await?;
        ensure!(
            v["ok"] == true && v["channel"] == c["channel"],
            "Slack unconfirmed"
        );
        return Ok(field(&v, "ts")?.into());
    }
    ensure!(kind == "overheat", "only heat alerts allowed");
    let token = std::env::var("AW_V2_CHATWORK_TOKEN")?;
    let who = remote::fetch(
        http.get("https://api.chatwork.com/v2/me")
            .header("X-ChatWorkToken", &token),
    )
    .await?;
    ensure!(
        remote::id(&who["account_id"])? == remote::id(&c["sender"])?,
        "sender mismatch"
    );
    let room = remote::id(&c["room"])?;
    let v = remote::fetch(
        http.post(format!("https://api.chatwork.com/v2/rooms/{room}/messages"))
            .header("X-ChatWorkToken", token)
            .form(&[("body", body)]),
    )
    .await?;
    remote::id(&v["message_id"])
}
pub fn run(args: &[String], c: &Value) -> Result<()> {
    if args == ["--check-slack"] {
        remote::block(slack_ready(c))?;
        println!("slack_bot=true active_channel=true member=true");
        return Ok(());
    }
    let apply = args == ["--apply"];

    ensure!(
        apply || args.is_empty() || args == ["--dry-run"],
        "unexpected arguments"
    );
    ensure!(
        !apply || c.get("as_of").is_none() && c.get("fixture").is_none(),
        "live only"
    );
    let input = path(c, "input")?;
    let input = if input.try_exists()? {
        input
    } else {
        path(c, "mirror")?
    };
    let state_file = path(c, "state")?;
    let lock = fs::File::open(state_file.parent().context("state")?)?;
    lock.try_lock()?;
    let mut state = audit::load(&state_file)?;
    let data = audit::load(&input)?;
    let t = now(c)?;
    let batch = evaluate(c, &data, &mut state, t)?;
    println!(
        "overheat={} notify={} health={} health_notify={}",
        batch.counts[0],
        batch.hot.len(),
        batch.counts[1],
        batch.health.len()
    );
    if !apply {
        return Ok(());
    }
    state["meta"]["last_run"] = json!(t.to_rfc3339());
    state["meta"]["last_threshold"] = c["threshold"].clone();
    state["meta"]["last_collected_at"] = data["collected_at"].clone();
    let mut incomplete = false;
    for kind in ["overheat", "health"] {
        let set = if kind == "overheat" {
            &batch.hot
        } else {
            &batch.health
        };
        if set.is_empty() {
            continue;
        }
        let lines = set.values().cloned().collect::<Vec<_>>().join("\n");
        let message = format!(
            "{} {kind} {}\n{lines}",
            field(c, "location")?,
            t.format("%F %R JST")
        )
        .replace('[', "［")
        .replace(']', "］")
        .replace('<', "＜");
        let mut delivered = true;
        for channel in ["slack", "chatwork"] {
            if kind == "health" && channel == "chatwork" {
                continue;
            }
            let slot = &mut state["delivery"][kind][channel];
            if !slot.is_null() {
                delivered = false;
                continue;
            }
            *slot = json!({"status":"uncertain","at":t.to_rfc3339()});
            atomic(&state_file, &serde_json::to_vec(&state)?)?;
            let Ok(receipt) = remote::block(notify(c, kind, &message, channel)) else {
                delivered = false;
                continue;
            };
            state["delivery"][kind][channel] = json!({"status":"accepted","receipt":receipt});
            atomic(&state_file, &serde_json::to_vec(&state)?)?;
        }
        if !delivered {
            incomplete = true;
            continue;
        }
        for k in set.keys() {
            state[kind][k] = json!(t.to_rfc3339())
        }
        state["last_receipts"][kind] = state["delivery"][kind].take();
        state["meta"]["last_notify"] = json!(t.to_rfc3339());
        state["meta"]["last_notify_kind"] = json!(kind);
        atomic(&state_file, &serde_json::to_vec(&state)?)?;
    }
    atomic(&state_file, &serde_json::to_vec(&state)?)?;
    ensure!(!incomplete, "unreconciled delivery");
    Ok(())
}
#[test]
fn threshold_and_recovery() -> Result<()> {
    let cfg = json!({"location":"site","threshold":30,"stale_minutes":10,"dedupe_hours":1,"exclude_prefix":"cpu"});
    let t = parse_time("2025-01-01T10:00:00+09:00")?;
    let mut data = json!({"collected_at":t.to_rfc3339(),"devices":[{"name":"room","temp":30,"location":"site"},{"name":"cpu","temp":80,"location":"site"},{"name":"b","online":false,"location":"site"}]});
    let mut state = json!({"overheat":{"room":t.to_rfc3339()}});
    let b = evaluate(&cfg, &data, &mut state, t)?;
    assert_eq!(b.counts, [0, 1]);
    assert!(state["overheat"]["room"].is_null());
    data["devices"][0]["temp"] = json!("31");
    assert_eq!(evaluate(&cfg, &data, &mut state, t)?.hot.len(), 1);
    state["overheat"]["room"] = json!(t.to_rfc3339());
    assert!(evaluate(&cfg, &data, &mut state, t)?.hot.is_empty());
    Ok(())
}
