// Read selected public fields only. Keep preferences in v2 state, away from credentials.
use super::*;
use chrono::{NaiveTime, Timelike};
use serde::{Deserialize, Serialize};

#[derive(Clone, Deserialize, Serialize)]
struct Period {
    start: String,
    end: String,
    level: u32,
}
impl Period {
    fn contains(&self, t: u32) -> Option<bool> {
        let parse = |s: &str| {
            NaiveTime::parse_from_str(s, "%H:%M")
                .ok()
                .map(|x| x.num_seconds_from_midnight() / 60)
        };
        let (a, b) = (parse(&self.start)?, parse(&self.end)?);
        if a == b || !(10..=400).contains(&self.level) {
            return None;
        }
        Some(if a < b {
            (a..b).contains(&t)
        } else {
            t >= a || t < b
        })
    }
}
#[derive(Default, Deserialize, Serialize)]
struct Settings {
    activity_level: Option<u32>,
    #[serde(default)]
    activity_schedule: Vec<Period>,
    mode: Option<String>,
}
fn read(a: &App) -> Result<Settings> {
    if a.state.join("preferences.json").try_exists()? {
        return Ok(serde_json::from_str(&data::read(
            &a.state,
            "preferences.json",
        )?)?);
    }
    if !a.root.join("config.json").try_exists()? {
        return Ok(Settings::default());
    }
    let cfg: Value = serde_json::from_str(&data::read(&a.root, "config.json")?)?;
    Ok(Settings {
        activity_level: cfg["activity_level"].as_f64().map(|n| n as u32),
        activity_schedule: cfg
            .get("activity_schedule")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        mode: cfg["image_gen"]["image_style"]
            .as_str()
            .filter(|m| matches!(*m, "realistic" | "anime"))
            .map(str::to_owned),
    })
}
pub fn level(a: &App, t: NaiveTime) -> Result<f64> {
    let s = read(a)?;
    let current = t.num_seconds_from_midnight() / 60;
    Ok(s.activity_schedule
        .iter()
        .find(|x| x.contains(current) == Some(true))
        .map(|p| p.level)
        .or(s.activity_level)
        .unwrap_or(100) as f64)
}
async fn fetch(State(a): State<Shared>, uri: axum::http::Uri) -> Api {
    let s = read(&a).map_err(|_| ERR)?;
    let mut out = json!({
        "activity_level": s.activity_level.unwrap_or(100),
        "activity_schedule": s.activity_schedule,
    });
    if uri.path() == "/api/settings/activity-schedule" {
        out["mode"] = json!(s.mode);
    }
    Ok(Json(out))
}
async fn update(State(a): State<Shared>, uri: axum::http::Uri, Json(v): Json<Value>) -> Api {
    static CHANGE: Mutex<()> = Mutex::new(());
    let _guard = CHANGE.lock().map_err(|_| ERR)?;
    let mut s = read(&a).map_err(|_| ERR)?;
    match uri.path() {
        "/api/settings/activity-level" => {
            s.activity_level = Some(
                v["activity_level"]
                    .as_u64()
                    .filter(|n| (10..=400).contains(n))
                    .ok_or(BAD)? as u32,
            )
        }
        "/api/settings/activity-schedule" => {
            let schedule: Vec<Period> =
                serde_json::from_value(v["activity_schedule"].clone()).map_err(|_| BAD)?;
            if schedule.len() > 24 {
                return Err(BAD);
            }
            let mut used = [false; 1440];
            for p in &schedule {
                for (i, slot) in used.iter_mut().enumerate() {
                    if p.contains(i as u32).ok_or(BAD)? && std::mem::replace(slot, true) {
                        return Err(BAD);
                    }
                }
            }
            s.activity_schedule = schedule
        }
        "/api/settings/display-mode" => {
            s.mode = Some(
                v["mode"]
                    .as_str()
                    .filter(|m| matches!(*m, "anime" | "realistic"))
                    .ok_or(BAD)?
                    .to_owned(),
            )
        }
        _ => return Err(BAD),
    }
    let tmp = a.state.join(Uuid::new_v4().to_string());
    fs::write(&tmp, serde_json::to_vec(&s).map_err(|_| ERR)?).map_err(|_| ERR)?;
    fs::rename(tmp, a.state.join("preferences.json")).map_err(|_| ERR)?;
    let mut out = json!(s);
    out["ok"] = json!(true);
    Ok(Json(out))
}
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/settings/activity-level", get(fetch).put(update))
        .route("/api/settings/activity-schedule", get(fetch).put(update))
        .route("/api/settings/display-mode", post(update))
}
#[test]
fn overnight() {
    let p = Period {
        start: "22:00".into(),
        end: "06:00".into(),
        level: 20,
    };
    assert_eq!(p.contains(0), Some(true));
    assert_eq!(p.contains(360), Some(false));
    assert_eq!(p.contains(1320), Some(true));
}
