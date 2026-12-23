//! Small blocking HTTP helper shared by the external task source collectors.
//! Callers run this off the async runtime (the scheduler uses `spawn_blocking`)
//! so `reqwest::blocking` never observes a Tokio runtime on the current thread.
use std::collections::HashMap;
use std::time::Duration;

pub struct HttpResponse {
    pub status: u16,
    pub body: String,
    pub headers: HashMap<String, String>,
}

pub fn encode_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn encode_pairs(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", encode_component(k), encode_component(v)))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn send(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Option<&str>,
) -> Result<HttpResponse, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let mut req = match method {
        "GET" => client.get(url),
        "POST" => client.post(url),
        other => return Err(format!("unsupported HTTP method {other}")),
    };
    for (name, value) in headers {
        req = req.header(*name, value);
    }
    if let Some(body) = body {
        req = req.body(body.to_string());
    }
    let response = req
        .send()
        .map_err(|e| format!("HTTP request failed: {e}"))?;
    let status = response.status().as_u16();
    let mut header_map = HashMap::new();
    for (name, value) in response.headers() {
        if let Ok(text) = value.to_str() {
            header_map.insert(name.as_str().to_ascii_lowercase(), text.to_string());
        }
    }
    let body = response
        .text()
        .map_err(|e| format!("Reading HTTP response failed: {e}"))?;
    Ok(HttpResponse {
        status,
        body,
        headers: header_map,
    })
}
