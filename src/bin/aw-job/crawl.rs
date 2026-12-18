use super::*;
use chrono::{Duration, NaiveDate, Timelike};
use futures_util::{StreamExt, stream};
use regex::Regex;
use reqwest::Url;
use std::collections::BTreeSet;
fn clean(text: &str, limit: usize) -> String {
    static TAGS: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new("<[^>]*>").unwrap());
    let text = TAGS.replace_all(text, " ");
    html_escape::decode_html_entities(&text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}
fn contains(cfg: &Value, k: &str, s: &str) -> bool {
    cfg[k]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|w| s.contains(w))
}
fn link(s: &str) -> Result<Url> {
    let u = Url::parse(s)?;
    ensure!(
        matches!(u.scheme(), "http" | "https") && u.username().is_empty() && u.password().is_none(),
        "invalid URL"
    );
    Ok(u)
}
fn index(cfg: &Value, src: &Value, day: NaiveDate, html: &str) -> Result<Vec<String>> {
    let base = link(field(src, "url")?)?;
    let re = Regex::new(r#"(?is)<a\b[^>]*?\bhref=["']([^"']+)["'][^>]*>(.*?)</a>"#)?;
    let date = Regex::new(r"(\d{4})[年./-](\d{1,2})[月./-](\d{1,2})")?;
    let iso = Regex::new(r#"datetime="(\d{4}-\d\d-\d\d)"#)?;
    let mut seen = BTreeSet::new();
    let mut out = vec![];
    for m in re.captures_iter(html) {
        let href = &m[1];
        if !["/newsrelease/", "/rd/p/", "/news/news", "/press_release/"]
            .iter()
            .any(|s| href.contains(s))
        {
            continue;
        }
        let title = clean(&m[2], 160);
        if title.chars().count() < 8
            || contains(cfg, "exclude", &title)
            || (src["filter"] == true && !contains(cfg, "relevance", &title))
        {
            continue;
        }
        let matched = m.get(0).unwrap();
        let left = html[..matched.start()]
            .char_indices()
            .rev()
            .nth(299)
            .map_or(0, |(i, _)| i);
        let right = matched.end()
            + html[matched.end()..]
                .char_indices()
                .nth(300)
                .map_or(html.len() - matched.end(), |(i, _)| i);
        let around = &html[left..right];
        let Some(d) = iso
            .captures(around)
            .and_then(|m| NaiveDate::parse_from_str(&m[1], "%F").ok())
            .or_else(|| {
                date.captures(around).and_then(|m| {
                    NaiveDate::from_ymd_opt(
                        m[1].parse().ok()?,
                        m[2].parse().ok()?,
                        m[3].parse().ok()?,
                    )
                })
            })
        else {
            continue;
        };
        if d < day - Duration::days(14)
            || d > day + Duration::days(1)
            || !seen.insert(title.clone())
        {
            continue;
        }
        let url = base.join(&html_escape::decode_html_entities(href))?;
        link(url.as_str())?;
        let label = if contains(cfg, "keywords", &title) {
            "一次発表"
        } else {
            "その他"
        };
        out.push(format!(
            "### {title}\n- 競合: {}\n- 公開日: {d}\n- 区分: {label}\n- URL: {url}",
            field(src, "name")?
        ));
        if out.len() == 5 {
            break;
        }
    }
    if out.is_empty() {
        out.push(format!(
            "### {}\n- 該当なし\n- URL: {base}",
            field(src, "name")?
        ))
    }
    Ok(out)
}
fn results(html: &str) -> Result<Vec<String>> {
    let re = Regex::new(
        r#"(?is)<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>.*?class="result__snippet"[^>]*>(.*?)</a>"#,
    )?;
    let mut out = vec![];
    for m in re.captures_iter(html) {
        let u = Url::parse("https://html.duckduckgo.com/")?
            .join(&html_escape::decode_html_entities(&m[1]))?;
        let target = if let Some((_, s)) = u.query_pairs().find(|(k, _)| k == "uddg") {
            link(&s)?
        } else {
            link(u.as_str())?
        };
        if target
            .domain()
            .is_some_and(|s| s == "duckduckgo.com" || s.ends_with(".duckduckgo.com"))
        {
            continue;
        }
        out.push(format!(
            "### {}\n- URL: {target}\n- 概要: {}",
            clean(&m[2], 200),
            clean(&m[3], 500)
        ));
        if out.len() == 3 {
            break;
        }
    }
    ensure!(
        !out.is_empty() || html.contains("no-results"),
        "search unavailable"
    );
    Ok(out)
}
async fn search(query: &str) -> Result<Vec<String>> {
    let http = remote::client()?;
    if let Ok(token) = std::env::var("BRAVE_API_KEY") {
        let v = remote::fetch(
            http.get("https://api.search.brave.com/res/v1/web/search")
                .header("X-Subscription-Token", token)
                .query(&[("q", query), ("count", "3"), ("search_lang", "jp")]),
        )
        .await?;
        v["web"]["results"]
            .as_array()
            .context("results")?
            .iter()
            .take(3)
            .map(|r| {
                Ok(format!(
                    "### {}\n- URL: {}\n- 概要: {}",
                    clean(field(r, "title")?, 200),
                    link(field(r, "url")?)?,
                    clean(r["description"].as_str().unwrap_or(""), 500)
                ))
            })
            .collect()
    } else {
        let body = remote::bytes(
            http.post("https://html.duckduckgo.com/html/")
                .header("User-Agent", "AnimaWorks/2")
                .header("Accept-Language", "ja,en;q=0.5")
                .header(
                    "Accept",
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .form(&[("q", query)]),
        )
        .await?;
        results(&String::from_utf8_lossy(&body))
    }
}
// Only classify messages produced by remote::bytes. Never log provider data.
fn search_failure(e: &anyhow::Error) -> &'static str {
    match e.to_string().as_str() {
        "connection failed" | "read failed" | "provider HTTP 502" | "provider HTTP 503"
        | "provider HTTP 504" => "transient",
        "provider HTTP 429" => "rate-limited",
        "provider HTTP 401" | "provider HTTP 403" => "denied",
        "search unavailable" | "results" => "missing-results",
        "invalid URL" => "invalid-link",
        _ => "other",
    }
}
async fn lookup(query: &str) -> Result<Vec<String>> {
    match search(query).await {
        Err(e) if search_failure(&e) == "transient" => {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            search(query).await
        }
        result => result,
    }
}
#[test]
fn failed_search_never_exposes_query_or_retries_rejections() {
    for (msg, label) in [
        ("provider HTTP 503", "transient"),
        ("provider HTTP 429", "rate-limited"),
        ("provider HTTP 403", "denied"),
        ("search unavailable", "missing-results"),
        ("untrusted provider detail", "other"),
    ] {
        assert_eq!(search_failure(&anyhow::anyhow!(msg)), label);
    }
}
async fn news(cfg: &Value, day: NaiveDate) -> Result<(Vec<String>, usize)> {
    let sources = cfg["sources"].as_array().context("sources")?;
    ensure!(!sources.is_empty(), "empty sources");
    let mut tasks = stream::iter(sources.iter().map(|s| async move {
        let url = link(field(s, "url")?)?;
        ensure!(url.scheme() == "https", "HTTPS required");
        let b = remote::bytes(
            remote::client()?
                .get(url)
                .header("User-Agent", "AnimaWorks/2"),
        )
        .await?;
        index(cfg, s, day, &String::from_utf8_lossy(&b))
    }))
    .buffered(4);
    let mut out = vec![];
    let mut n = 0;
    let mut failures = 0;
    while let Some(r) = tasks.next().await {
        match r {
            Ok(lines) => out.extend(lines),
            Err(_) => {
                failures += 1;
                out.push(format!("### {}\n- 未確認", field(&sources[n], "name")?));
            }
        }
        n += 1
    }
    Ok((out, failures))
}
pub fn run(args: &[String], cfg: &Value) -> Result<()> {
    if args == ["--check-search"] {
        let slot = now(cfg)?.format("%H").to_string();
        let q = field(&cfg["queries"], &slot)?;
        let rows = remote::block(search(q))
            .map_err(|e| anyhow::anyhow!("search stage={}", search_failure(&e)))?;
        println!("SEARCH_CHECK results={}", rows.len());
        return Ok(());
    }
    ensure!(args.is_empty(), "unexpected arguments");
    let t = now(cfg)?;
    let slot = t.format("%H").to_string();
    let prefix = github::valid(field(cfg, "prefix")?)?;
    let file =
        path(cfg, "directory")?.join(format!("{prefix}-crawl-{}.md", t.format("%Y%m%d-%H%M")));
    ensure!(
        cfg.get("as_of").is_none() && !file.try_exists()?,
        "live unclaimed slot required"
    );
    let (lines, failures, scope) = if slot == "12" {
        let (rows, failed) = remote::block(news(cfg, t.date_naive()))?;
        (
            rows,
            failed,
            "公式ニュースリリース（直近14日間）".to_string(),
        )
    } else {
        let q = field(&cfg["queries"], &slot)?;
        let scope = format!("Web検索1クエリ（「{q}」）、最大3件");
        match remote::block(lookup(q)) {
            Ok(rows) => (rows, 0, scope),
            Err(e) => {
                eprintln!("search stage={}", search_failure(&e));
                (vec![], 1, scope)
            }
        }
    };
    let text = render(cfg, &t, &scope, &lines, failures)?;
    publish(&file, text.as_bytes(), false)?;
    ensure!(fs::read(&file)? == text.as_bytes(), "crawl readback failed");
    println!("クロール結果: {} ({} bytes)", file.display(), text.len());
    ensure!(failures == 0, "incomplete sources: {failures}");
    Ok(())
}
#[test]
fn parse_news_and_search() -> Result<()> {
    let s = json!({"name":"sample","url":"https://example.org/"});
    let html = r#"2026年2月3日 <a href="/newsrelease/latest">New &amp; improved</a>"#;
    let v = index(
        &json!({}),
        &s,
        NaiveDate::from_ymd_opt(2026, 2, 10).unwrap(),
        html,
    )?;
    assert!(v[0].contains("https://example.org/newsrelease/latest"));
    let rows = results(
        r#"<a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org">Title</a><a class="result__snippet">test</a>"#,
    )?;
    assert!(rows[0].contains("https://example.org/"));
    Ok(())
}
fn render(
    cfg: &Value,
    t: &DateTime<FixedOffset>,
    scope: &str,
    rows: &[String],
    failures: usize,
) -> Result<String> {
    let heading = cfg["heading"].as_str().unwrap_or("競合情報クロール");
    let mut body = rows.join("\n\n");
    if rows.is_empty() && failures == 0 {
        body = "該当なし。監視継続。".into();
    }
    let conclusion = if failures > 0 {
        format!("取得失敗 {failures} 件（次回定時実行で再確認）")
    } else if t.hour() == 12 {
        format!(
            "公式一覧の直接取得で一次発表候補 {} 件。",
            rows.iter()
                .filter(|s| s.contains("\n- 区分: 一次発表\n"))
                .count()
        )
    } else {
        format!("検索結果 {} 件。", rows.len())
    };
    Ok(format!(
        "# {heading}\n\n- 収集日時: {} JST\n- スコープ: {scope}\n\n## 競合候補\n\n{body}\n\n## 結論\n{conclusion}\n",
        t.format("%F %R")
    ))
}
#[test]
fn failed_sources_are_distinct_from_empty_results() -> Result<()> {
    let t = DateTime::parse_from_rfc3339("2026-01-01T12:00:00+09:00")?;
    let cfg = json!({});
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("entry");
    publish(&file, b"first", false)?;
    assert!(publish(&file, b"duplicate", false).is_err());
    assert_eq!(fs::read(&file)?, b"first");
    let failed = render(&cfg, &t, "source", &[], 1)?;
    assert!(failed.contains("取得失敗") && !failed.contains("該当なし"));
    assert!(render(&cfg, &t, "source", &[], 0)?.contains("該当なし"));
    assert!(results("<html>unavailable</html>").is_err());
    Ok(())
}
