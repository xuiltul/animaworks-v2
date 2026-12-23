use anyhow::{Result, bail};
use image::{
    DynamicImage, ExtendedColorType, ImageEncoder, codecs::webp::WebPEncoder, imageops::FilterType,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

const FACE_SIZES: [(&str, u32); 2] = [("S", 96), ("M", 192)];
const DEFAULT_CROP: (f64, f64, f64) = (0.15, 0.0, 0.70);

pub fn face_source(assets_dir: &Path, emotion: &str, style: &str) -> Option<PathBuf> {
    let suffix = if style == "realistic" {
        "_realistic"
    } else {
        ""
    };
    let stem = if emotion == "neutral" {
        "avatar_bustup".to_owned()
    } else {
        format!("avatar_bustup_{emotion}")
    };
    let source = assets_dir.join(format!("{stem}{suffix}.png"));
    if source.is_file() {
        return Some(source);
    }
    let fallback = assets_dir.join(format!("icon{suffix}.png"));
    fallback.is_file().then_some(fallback)
}

fn json_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

pub fn face_crop_config(assets_dir: &Path, style: &str) -> (f64, f64, f64) {
    let path = assets_dir.join("face_crop.json");
    if !path.is_file() {
        return DEFAULT_CROP;
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return DEFAULT_CROP;
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return DEFAULT_CROP;
    };
    if !data.is_object() {
        return DEFAULT_CROP;
    }
    let config = match data.get(style) {
        Some(value) => value,
        None => &data,
    };
    if !config.is_object() {
        return DEFAULT_CROP;
    }
    let read = |key: &str, fallback: f64| match config.get(key) {
        Some(value) => json_float(value),
        None => Some(fallback),
    };
    let (Some(x), Some(y), Some(w)) = (
        read("x", DEFAULT_CROP.0),
        read("y", DEFAULT_CROP.1),
        read("w", DEFAULT_CROP.2),
    ) else {
        return DEFAULT_CROP;
    };
    if !(0.0..=1.0).contains(&x)
        || !(0.0..=1.0).contains(&y)
        || !(0.0..=1.0).contains(&w)
        || w <= 0.0
    {
        return DEFAULT_CROP;
    }
    (x, y, w)
}

pub fn python_round(value: f64) -> i64 {
    let lower = value.floor();
    let fraction = value - lower;
    let lower_int = lower as i64;
    if fraction < 0.5 {
        lower_int
    } else if fraction > 0.5 {
        lower_int + 1
    } else if lower_int % 2 == 0 {
        lower_int
    } else {
        lower_int + 1
    }
}

fn face_box(
    source: &Path,
    width: u32,
    height: u32,
    assets_dir: &Path,
    style: &str,
) -> (u32, u32, u32) {
    let width = width as i64;
    let height = height as i64;
    let is_face = source
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("avatar_bustup"));
    let (left, top, side) = if is_face {
        let (x, y, crop_width) = face_crop_config(assets_dir, style);
        let side = python_round(crop_width * width as f64).clamp(1, width.min(height));
        let left = python_round(x * width as f64).clamp(0, width - side);
        let top = python_round(y * height as f64).clamp(0, height - side);
        (left, top, side)
    } else {
        let side = width.min(height);
        ((width - side) / 2, (height - side) / 2, side)
    };
    (left as u32, top as u32, side as u32)
}

fn source_uses_rgba(source: &Path, decoded: &DynamicImage) -> bool {
    if decoded.color().has_alpha() {
        return true;
    }
    use std::io::Read;
    let mut header = [0u8; 26];
    let Ok(mut file) = fs::File::open(source) else {
        return false;
    };
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    header.starts_with(b"\x89PNG\r\n\x1a\n")
        && &header[12..16] == b"IHDR"
        && matches!(header[25], 3 | 4 | 6)
}

fn mtime_ns(path: &Path) -> Option<u128> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_nanos())
}

pub fn resolve_face_thumbnail(
    source: &Path,
    assets_dir: &Path,
    emotion: &str,
    style: &str,
    size: &str,
    allow_write: bool,
) -> Result<PathBuf> {
    let target = FACE_SIZES
        .iter()
        .find_map(|(key, px)| (*key == size).then_some(*px))
        .ok_or_else(|| anyhow::anyhow!("Invalid face size: {size}"))?;
    let thumbs_dir = assets_dir.join(".thumbs");
    let thumb_path = thumbs_dir.join(format!("face2_{emotion}_{style}.{size}.webp"));
    let crop_path = assets_dir.join("face_crop.json");
    let mut newest = mtime_ns(source).unwrap_or(0);
    if crop_path.is_file() {
        newest = newest.max(mtime_ns(&crop_path).unwrap_or(0));
    }
    if thumb_path.is_file() && mtime_ns(&thumb_path).is_some_and(|mtime| mtime >= newest) {
        return Ok(thumb_path);
    }
    if !allow_write {
        bail!("Unable to create face image");
    }

    fs::create_dir_all(&thumbs_dir)?;
    let original = image::open(source)?;
    let use_rgba = source_uses_rgba(source, &original);
    let (left, top, side) = face_box(
        source,
        original.width(),
        original.height(),
        assets_dir,
        style,
    );
    let converted: DynamicImage = if use_rgba {
        original.to_rgba8().into()
    } else {
        original.to_rgb8().into()
    };
    let cropped = converted.crop_imm(left, top, side, side);
    let resized = cropped.resize_exact(target, target, FilterType::Lanczos3);
    let temporary = thumb_path.with_extension("webp.tmp");
    if let Err(error) = write_webp(&resized, &temporary, target, use_rgba) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temporary, &thumb_path) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(thumb_path)
}

fn write_webp(image: &DynamicImage, path: &Path, target: u32, rgba: bool) -> Result<()> {
    let file = fs::File::create(path)?;
    if rgba {
        let buffer = image.to_rgba8();
        WebPEncoder::new_lossless(file).write_image(
            buffer.as_raw(),
            target,
            target,
            ExtendedColorType::Rgba8,
        )?;
    } else {
        let buffer = image.to_rgb8();
        WebPEncoder::new_lossless(file).write_image(
            buffer.as_raw(),
            target,
            target,
            ExtendedColorType::Rgb8,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;
    use crate::web;
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{HeaderMap, Method, Request, StatusCode, header};
    use rusqlite::Connection;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;
    use tower::ServiceExt;

    fn fixture_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/face_thumbs")
    }

    fn copy_seed_assets(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
            }
        }
    }

    fn assert_no_tmp(thumbs_dir: &Path) {
        for entry in fs::read_dir(thumbs_dir).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(!name.ends_with(".tmp"), "temporary file remains: {name}");
        }
    }

    fn decode_rgba(path: &Path) -> image::RgbaImage {
        image::open(path).unwrap().to_rgba8()
    }

    fn pixel_diff(left: &image::RgbaImage, right: &image::RgbaImage) -> (f64, u32) {
        assert_eq!(left.dimensions(), right.dimensions());
        let mut sum = 0u64;
        let mut count = 0u64;
        let mut max = 0u32;
        for (a, b) in left.pixels().zip(right.pixels()) {
            for channel in 0..4 {
                let diff = (a.0[channel] as i32 - b.0[channel] as i32).unsigned_abs();
                sum += diff as u64;
                count += 1;
                max = max.max(diff);
            }
        }
        (sum as f64 / count as f64, max)
    }

    #[test]
    fn python_round_matches_half_to_even() {
        let cases = [
            (0.5, 0),
            (1.5, 2),
            (2.5, 2),
            (3.5, 4),
            (-0.5, 0),
            (-1.5, -2),
            (-2.5, -2),
            (-3.5, -4),
            (2.4, 2),
            (2.6, 3),
            (45.0, 45),
        ];
        for (value, expected) in cases {
            assert_eq!(
                python_round(value),
                expected,
                "round({value}) should match Python"
            );
        }
    }

    #[test]
    fn golden_face_thumbs_match_v1() {
        let fixture = fixture_dir();
        let seed = fixture.join("seed/assets");
        let cases: Value =
            serde_json::from_str(&fs::read_to_string(fixture.join("cases.json")).unwrap()).unwrap();
        let cases = cases["cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        let mut violations = Vec::new();

        for case in cases {
            let id = case["id"].as_str().unwrap();
            let emotion = case["emotion"].as_str().unwrap();
            let style = case["style"].as_str().unwrap();
            let size = case["size"].as_str().unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let assets = tmp.path().canonicalize().unwrap().join("assets");
            copy_seed_assets(&seed, &assets);
            match case["crop_source"].as_str() {
                None => fs::remove_file(assets.join("face_crop.json")).unwrap(),
                Some("face_crop.json") => {}
                Some(name) => {
                    fs::copy(assets.join(name), assets.join("face_crop.json")).unwrap();
                }
            }

            let source = face_source(&assets, emotion, style).unwrap();
            assert_eq!(source, assets.join(case["source"].as_str().unwrap()));

            let expected_config = case["crop_config"].as_array().unwrap();
            let (x, y, w) = face_crop_config(&assets, style);
            assert!(
                (x - expected_config[0].as_f64().unwrap()).abs() < f64::EPSILON
                    && (y - expected_config[1].as_f64().unwrap()).abs() < f64::EPSILON
                    && (w - expected_config[2].as_f64().unwrap()).abs() < f64::EPSILON,
                "{id}: crop config differs"
            );

            let original = image::open(&source).unwrap();
            let (left, top, side) =
                face_box(&source, original.width(), original.height(), &assets, style);
            assert_eq!(left as u64, case["box"]["left"].as_u64().unwrap(), "{id}");
            assert_eq!(top as u64, case["box"]["top"].as_u64().unwrap(), "{id}");
            assert_eq!(side as u64, case["box"]["side"].as_u64().unwrap(), "{id}");

            let thumb = resolve_face_thumbnail(&source, &assets, emotion, style, size, true)
                .unwrap_or_else(|error| panic!("{id}: {error}"));
            let expected_path = assets
                .join(".thumbs")
                .join(format!("face2_{emotion}_{style}.{size}.webp"));
            assert_eq!(thumb, expected_path);
            assert_no_tmp(&assets.join(".thumbs"));

            let expected_size = case["output_size"].as_array().unwrap();
            let actual = image::open(&thumb).unwrap();
            assert_eq!(actual.width() as u64, expected_size[0].as_u64().unwrap());
            assert_eq!(actual.height() as u64, expected_size[1].as_u64().unwrap());

            let expected_thumb = fixture.join(case["thumb"].as_str().unwrap());
            let actual_pixels = decode_rgba(&thumb);
            let expected_pixels = decode_rgba(&expected_thumb);
            let (mean, max) = pixel_diff(&actual_pixels, &expected_pixels);
            eprintln!("{id}: mean_abs_diff={mean:.4} max_abs_diff={max}");
            if mean > 2.0 || max > 48 {
                violations.push(format!("{id}: mean={mean:.4} max={max}"));
            }
        }
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn face_thumbnail_reuse_staleness_and_read_only() {
        let seed = fixture_dir().join("seed/assets");
        let tmp = tempfile::tempdir().unwrap();
        let assets = tmp.path().canonicalize().unwrap().join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::copy(
            seed.join("avatar_bustup.png"),
            assets.join("avatar_bustup.png"),
        )
        .unwrap();
        let source = assets.join("avatar_bustup.png");

        // Missing thumbnail in read-only mode fails and creates nothing.
        let error =
            resolve_face_thumbnail(&source, &assets, "neutral", "anime", "S", false).unwrap_err();
        assert_eq!(error.to_string(), "Unable to create face image");
        assert!(!assets.join(".thumbs").exists());

        let thumb =
            resolve_face_thumbnail(&source, &assets, "neutral", "anime", "S", true).unwrap();
        assert!(thumb.is_file());
        assert_no_tmp(&assets.join(".thumbs"));

        // Fresh thumbnail is reused without changing its mtime.
        let before_bytes = fs::read(&thumb).unwrap();
        let before_mtime = mtime_ns(&thumb).unwrap();
        thread::sleep(Duration::from_millis(20));
        let reused =
            resolve_face_thumbnail(&source, &assets, "neutral", "anime", "S", true).unwrap();
        assert_eq!(reused, thumb);
        assert_eq!(mtime_ns(&thumb).unwrap(), before_mtime);
        assert_eq!(fs::read(&thumb).unwrap(), before_bytes);

        // A newer source makes the old thumbnail stale.
        thread::sleep(Duration::from_millis(20));
        let stale_mtime = mtime_ns(&thumb).unwrap();
        let source_bytes = fs::read(&source).unwrap();
        fs::write(&source, source_bytes).unwrap();
        thread::sleep(Duration::from_millis(20));
        let rewritten =
            resolve_face_thumbnail(&source, &assets, "neutral", "anime", "S", true).unwrap();
        assert_eq!(rewritten, thumb);
        let rewritten_mtime = mtime_ns(&thumb).unwrap();
        assert!(rewritten_mtime > stale_mtime);
        assert_no_tmp(&assets.join(".thumbs"));

        // A fresh thumbnail still works when writing is disabled.
        let read_only =
            resolve_face_thumbnail(&source, &assets, "neutral", "anime", "S", false).unwrap();
        assert_eq!(read_only, thumb);
    }

    async fn face_http(
        read_only: bool,
        prepare: impl FnOnce(&Path),
    ) -> (StatusCode, HeaderMap, Vec<u8>, tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("data");
        let assets = root.join("animas/alice/assets");
        fs::create_dir_all(&assets).unwrap();
        prepare(&assets);
        fs::write(
            root.join("config.json"),
            serde_json::json!({"setup_complete": true}).to_string(),
        )
        .unwrap();
        let state = base.join("state");
        fs::create_dir_all(&state).unwrap();
        let app = Arc::new(App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(&root)),
            root,
            state,
            people: BTreeMap::new(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: chrono::Utc::now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            c1b: Default::default(),
            media_proxy: Default::default(),
            voice: Default::default(),
            system: Default::default(),
        });
        let host = "127.0.0.1:18500";
        let (browser, private) = web::routers(app, 18500, Router::new());
        let ticket_response = private
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/web/ticket")
                    .header(header::HOST, host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(ticket_response.status().is_success());
        let ticket_body = to_bytes(ticket_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let ticket_json: Value = serde_json::from_slice(&ticket_body).unwrap();
        let ticket = ticket_json["url"]
            .as_str()
            .unwrap()
            .split_once('#')
            .unwrap()
            .1
            .to_owned();
        let login = browser
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_login")
                    .header(header::HOST, host)
                    .header(header::ORIGIN, format!("http://{host}"))
                    .header("x-aw-ticket", ticket)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::NO_CONTENT);
        let cookie = login
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let response = browser
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/animas/alice/assets/face/neutral")
                    .header(header::HOST, host)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, headers, body, tmp, assets)
    }

    #[tokio::test]
    async fn http_face_success_is_webp_and_cacheable() {
        let seed = fixture_dir().join("seed/assets");
        let (status, headers, body, _tmp, assets) = face_http(false, |assets| {
            fs::copy(
                seed.join("avatar_bustup.png"),
                assets.join("avatar_bustup.png"),
            )
            .unwrap();
        })
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
            "image/webp"
        );
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .unwrap()
                .to_str()
                .unwrap(),
            "public, max-age=0, must-revalidate"
        );
        assert!(body.starts_with(b"RIFF"));
        let thumb = assets.join(".thumbs/face2_neutral_anime.S.webp");
        assert!(thumb.is_file());
        assert_eq!(fs::read(&thumb).unwrap(), body);
        assert_no_tmp(&assets.join(".thumbs"));
    }

    #[tokio::test]
    async fn http_read_only_missing_thumb_is_500_and_writes_nothing() {
        let seed = fixture_dir().join("seed/assets");
        let (status, _headers, body, _tmp, assets) = face_http(true, |assets| {
            fs::copy(
                seed.join("avatar_bustup.png"),
                assets.join("avatar_bustup.png"),
            )
            .unwrap();
        })
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["detail"], "Unable to create face image");
        assert!(!assets.join(".thumbs").exists());
    }
}
