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
    let bundle = std::env::var(format!("{name}_OAUTH")).ok();
    match (direct, refresh, bundle) {
        (Some(t), None, None) if !t.trim().is_empty() => Ok(t),
        (None, Some(rt), None) if !rt.trim().is_empty() => {
            let id = std::env::var("AW_V2_GOOGLE_CLIENT_ID")?;
            let secret = std::env::var("AW_V2_GOOGLE_CLIENT_SECRET")?;
            exchange(name, &id, &secret, &rt).await
        }
        (None, None, Some(raw)) => {
            let v: Value = serde_json::from_str(&raw)
                .map_err(|_| anyhow::anyhow!("invalid Google credential bundle"))?;
            exchange(
                name,
                field(&v, "client_id")?,
                field(&v, "client_secret")?,
                field(&v, "refresh_token")?,
            )
            .await
        }
        _ => anyhow::bail!("expected one Google credential source"),
    }
}

const SHEETS_SCOPE: &str = "https://www.googleapis.com/auth/spreadsheets";
async fn exchange(name: &str, id: &str, secret: &str, refresh: &str) -> Result<String> {
    let mut form = vec![
        ("client_id", id),
        ("client_secret", secret),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh),
    ];
    if name == "AW_V2_SHEETS_TOKEN" {
        form.push(("scope", SHEETS_SCOPE));
    }
    let response = remote::fetch(
        remote::client()?
            .post("https://oauth2.googleapis.com/token")
            .form(&form),
    )
    .await?;
    if name == "AW_V2_SHEETS_TOKEN" {
        ensure!(response["scope"] == SHEETS_SCOPE, "unexpected Sheets grant");
    }
    access(&response)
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
