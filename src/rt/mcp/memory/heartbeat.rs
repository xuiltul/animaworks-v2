use super::*;

fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => {
            if let Some(v) = n.as_i64() {
                Some(v)
            } else if let Some(v) = n.as_u64() {
                i64::try_from(v).ok()
            } else {
                let f = n.as_f64()?;
                if f.is_finite() && f >= i64::MIN as f64 && f < i64::MAX as f64 {
                    Some(f.trunc() as i64)
                } else {
                    None
                }
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let sign_len = usize::from(trimmed.starts_with('+') || trimmed.starts_with('-'));
            let body = &trimmed[sign_len..];
            let digits = if body.contains('_')
                && body
                    .split('_')
                    .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
            {
                body.replace('_', "")
            } else {
                body.to_string()
            };
            if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            format!("{}{}", &trimmed[..sign_len], digits)
                .parse::<i64>()
                .ok()
        }
        _ => None,
    }
}

pub(super) fn handle_heartbeat_done(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let in_heartbeat = ctx.session_type == "heartbeat"
        || ctx.trigger == "heartbeat"
        || ctx.trigger.starts_with("heartbeat:");
    if !in_heartbeat {
        return Ok(error_result(
            "NotAvailable",
            &assets::t("handler.heartbeat_done_only_heartbeat", &[]),
            "",
        ));
    }
    let outcome = args
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !matches!(
        outcome.as_str(),
        "initiative" | "followup" | "prep" | "none"
    ) {
        return Ok(error_result(
            "InvalidArguments",
            "outcome must be one of initiative, followup, prep, none",
            "",
        ));
    }
    let output_kind = match args.get("output_kind") {
        None => "draft".to_string(),
        Some(value) if !py_truthy(value) => "draft".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Ok(error_result(
                "InvalidArguments",
                "output_kind must be one of silent, draft, notify, ask",
                "",
            ));
        }
    };
    if !matches!(output_kind.as_str(), "silent" | "draft" | "notify" | "ask") {
        return Ok(error_result(
            "InvalidArguments",
            "output_kind must be one of silent, draft, notify, ask",
            "",
        ));
    }
    let artifacts_raw = match args.get("artifacts") {
        None => Vec::new(),
        Some(value) if !py_truthy(value) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Ok(error_result(
                "InvalidArguments",
                "artifacts must be an array of strings",
                "",
            ));
        }
    };
    let artifacts: Vec<String> = artifacts_raw
        .iter()
        .map(|v| clip(&value_as_text(v), 300))
        .filter(|s| !s.is_empty())
        .take(20)
        .collect();
    let empty_raw = match args.get("empty_steps") {
        None => Vec::new(),
        Some(value) if !py_truthy(value) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Ok(error_result(
                "InvalidArguments",
                "empty_steps must be an array of integers 1-5",
                "",
            ));
        }
    };
    let mut empty_steps: Vec<i64> = Vec::new();
    for item in &empty_raw {
        let Some(number) = py_int(item) else {
            return Ok(error_result(
                "InvalidArguments",
                "empty_steps must be an array of integers 1-5",
                "",
            ));
        };
        if (1..=5).contains(&number) && !empty_steps.contains(&number) {
            empty_steps.push(number);
        }
    }
    let next_wake = match args.get("next_wake_minutes") {
        None | Some(Value::Null) => None,
        Some(value) => match py_int(value) {
            Some(number) => Some(number),
            None => {
                return Ok(error_result(
                    "InvalidArguments",
                    "next_wake_minutes must be an integer",
                    "",
                ));
            }
        },
    };
    let state = match args.get("initiative_state") {
        None | Some(Value::Null) => None,
        Some(Value::String(state)) => Some(state.as_str()),
        Some(_) => {
            return Ok(error_result(
                "InvalidArguments",
                "initiative_state must be one of open, waiting, done, dropped",
                "",
            ));
        }
    };
    if let Some(state) = state
        && !matches!(state, "open" | "waiting" | "done" | "dropped")
    {
        return Ok(error_result(
            "InvalidArguments",
            "initiative_state must be one of open, waiting, done, dropped",
            "",
        ));
    }
    let step = text_arg(args, "step");
    let initiative_id = clip(
        &args
            .get("initiative_id")
            .map(value_as_text)
            .unwrap_or_default(),
        80,
    );
    let objective = text_arg(args, "objective");
    let next_step_arg = args
        .get("next_step")
        .filter(|value| !value.is_null())
        .map(|value| clip(&value_as_text(value), MAX_TEXT));
    let trigger = text_arg(args, "trigger");
    let ts = ctx_now_iso(ctx);
    let artifacts_value = Value::Array(artifacts.iter().cloned().map(Value::String).collect());
    let mut initiative: Option<(String, String, bool)> = None;
    if !initiative_id.is_empty() {
        match initiatives::record_step(initiatives::StepRecord {
            anima_dir: &ctx.anima_dir,
            ts: &ts,
            initiative_id: &initiative_id,
            step: &step,
            artifacts: Some(&artifacts_value),
            next_step: next_step_arg.as_deref(),
            trigger: if trigger.is_empty() {
                None
            } else {
                Some(&trigger)
            },
            state,
        }) {
            Ok(record) => initiative = Some((record.id, record.state, false)),
            Err(InitiativeError::Invalid(msg)) => {
                return Ok(error_result("InvalidArguments", &msg, ""));
            }
            Err(InitiativeError::Persistence(msg)) => {
                return Ok(error_result(
                    "PersistenceFailed",
                    &format!("Failed to write the initiative ledger: {msg}"),
                    "",
                ));
            }
        }
    } else if !objective.is_empty() {
        let evidence = text_arg(args, "evidence");
        let next_step = next_step_arg.clone().unwrap_or_default();
        match initiatives::open(
            &ctx.anima_dir,
            &ts,
            &objective,
            &evidence,
            &trigger,
            &next_step,
        ) {
            Ok(opened) => {
                match initiatives::record_step(initiatives::StepRecord {
                    anima_dir: &ctx.anima_dir,
                    ts: &ts,
                    initiative_id: &opened.id,
                    step: &step,
                    artifacts: Some(&artifacts_value),
                    next_step: None,
                    trigger: None,
                    state,
                }) {
                    Ok(record) => initiative = Some((record.id, record.state, true)),
                    Err(InitiativeError::Invalid(msg)) => {
                        return Ok(error_result("InvalidArguments", &msg, ""));
                    }
                    Err(InitiativeError::Persistence(msg)) => {
                        return Ok(error_result(
                            "PersistenceFailed",
                            &format!("Failed to write the initiative ledger: {msg}"),
                            "",
                        ));
                    }
                }
            }
            Err(InitiativeError::Invalid(msg)) => {
                return Ok(error_result("InvalidArguments", &msg, ""));
            }
            Err(InitiativeError::Persistence(msg)) => {
                return Ok(error_result(
                    "PersistenceFailed",
                    &format!("Failed to write the initiative ledger: {msg}"),
                    "",
                ));
            }
        }
    } else if outcome == "initiative" {
        return Ok(error_result(
            "InvalidArguments",
            &assets::t("handler.heartbeat_done_needs_initiative", &[]),
            "",
        ));
    }

    let mut report = Map::new();
    report.insert("ts".into(), Value::String(ts));
    report.insert("outcome".into(), Value::String(outcome.clone()));
    report.insert("step".into(), Value::String(step));
    report.insert(
        "artifacts".into(),
        Value::Array(artifacts.into_iter().map(Value::String).collect()),
    );
    report.insert("output_kind".into(), Value::String(output_kind.clone()));
    report.insert(
        "empty_steps".into(),
        Value::Array(empty_steps.into_iter().map(Value::from).collect()),
    );
    report.insert(
        "initiative_id".into(),
        Value::String(
            initiative
                .as_ref()
                .map(|(id, _, _)| id.clone())
                .unwrap_or_default(),
        ),
    );
    report.insert(
        "next_wake_minutes".into(),
        next_wake.map(Value::from).unwrap_or(Value::Null),
    );
    report.insert(
        "wake_reason".into(),
        Value::String(clip(
            &args
                .get("wake_reason")
                .map(value_as_text)
                .unwrap_or_default(),
            300,
        )),
    );
    if let Err(error) = write_heartbeat_done(&ctx.anima_dir, &Value::Object(report)) {
        return Ok(error_result(
            "PersistenceFailed",
            &format!("Failed to record heartbeat_done: {error}"),
            "",
        ));
    }

    let mut response = Map::new();
    response.insert("status".into(), Value::String("recorded".into()));
    response.insert("outcome".into(), Value::String(outcome));
    response.insert("output_kind".into(), Value::String(output_kind));
    if let Some((id, state, opened)) = &initiative {
        let mut ini = Map::new();
        ini.insert("id".into(), Value::String(id.clone()));
        ini.insert("state".into(), Value::String(state.clone()));
        ini.insert("opened".into(), Value::Bool(*opened));
        response.insert("initiative".into(), Value::Object(ini));
    }
    if let Some(next_wake) = next_wake {
        let config = load_config(ctx.data_dir.join("config.json")).ok();
        let min_minutes = config
            .as_ref()
            .map(|c| c.heartbeat.min_next_wake_minutes)
            .unwrap_or(20);
        let interval = match &config {
            Some(c) => {
                let status = read_status(&ctx.anima_dir);
                let base = read_base_interval_from_status(&status, c.heartbeat.interval_minutes);
                effective_interval_minutes(base as f64, c.activity_level)
            }
            None => 30,
        };
        let clamped = clamp_next_wake_minutes(next_wake, interval, min_minutes);
        response.insert("next_wake_minutes".into(), Value::from(clamped));
        response.insert(
            "next_wake_range".into(),
            Value::Array(vec![
                Value::from(min_minutes.min(interval)),
                Value::from(interval),
            ]),
        );
    }
    Ok(serialize_json_compact(&Value::Object(response)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn py_int_matches_python_coercion() {
        assert_eq!(py_int(&json!(true)), Some(1));
        assert_eq!(py_int(&json!(false)), Some(0));
        assert_eq!(py_int(&json!(12)), Some(12));
        assert_eq!(py_int(&json!(12.9)), Some(12));
        assert_eq!(py_int(&json!(-2.5)), Some(-2));
        assert_eq!(py_int(&json!(" 42 ")), Some(42));
        assert_eq!(py_int(&json!("+1_000")), Some(1000));
        assert_eq!(py_int(&json!("-7")), Some(-7));
        assert_eq!(py_int(&json!("")), None);
        assert_eq!(py_int(&json!("abc")), None);
        assert_eq!(py_int(&json!("1__0")), None);
        assert_eq!(py_int(&json!(null)), None);
        assert_eq!(py_int(&json!([])), None);
        assert_eq!(py_int(&json!({})), None);
    }
}
