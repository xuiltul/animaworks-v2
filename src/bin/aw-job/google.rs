// Access tokens are scoped to this process. Do not write credentials to disk.
use super::*;

fn access(response: &Value) -> Result<String> {
    ensure!(
        response["token_type"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
            && response["expires_in"].as_i64().is_some_and(|n| n > 0),
        "invalid access grant"
    );
    Ok(field(response, "access_token")?.to_owned())
}

pub(super) async fn token(name: &str) -> Result<String> {
    let direct = std::env::var(name).ok();
    let refresh = std::env::var(format!("{name}_REFRESH")).ok();
    match (direct, refresh) {
        (Some(t), None) if !t.trim().is_empty() => Ok(t),
        (None, Some(rt)) if !rt.trim().is_empty() => {
            let id = std::env::var("AW_V2_GOOGLE_CLIENT_ID")?;
            let secret = std::env::var("AW_V2_GOOGLE_CLIENT_SECRET")?;
            let response = remote::fetch(
                remote::client()?
                    .post("https://oauth2.googleapis.com/token")
                    .form(&[
                        ("client_id", id.as_str()),
                        ("client_secret", secret.as_str()),
                        ("grant_type", "refresh_token"),
                        ("refresh_token", rt.as_str()),
                    ]),
            )
            .await?;
            access(&response)
        }
        _ => anyhow::bail!("expected one Google credential source"),
    }
}

#[test]
fn validate_access_grants() {
    assert_eq!(
        access(&json!({"token_type":"bearer","expires_in":60,"access_token":"demo"})).unwrap(),
        "demo"
    );
    for bad in [
        json!({"error":"invalid_grant"}),
        json!({"token_type":"Bearer","expires_in":0,"access_token":"expired"}),
        json!({"token_type":"Bearer","expires_in":60}),
    ] {
        assert!(access(&bad).is_err());
    }
}
