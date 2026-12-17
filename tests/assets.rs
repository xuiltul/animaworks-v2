// Validate the offline pixel renderer assets without ImageMagick or Pillow.
use serde_json::Value;
use std::{fs::File, path::Path};
const ROOT: &str = "static/workspace/pixel/assets";
fn decode(entry: &Value) -> (usize, usize, usize, Vec<u8>) {
    let path = Path::new(ROOT).join(entry["file"].as_str().unwrap());
    let mut decoder = png::Decoder::new(
        File::open(&path).unwrap_or_else(|_| panic!("missing {}", path.display())),
    );
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().unwrap();
    let mut data = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut data).unwrap();
    data.truncate(info.buffer_size());
    (
        info.width as usize,
        info.height as usize,
        info.color_type.samples(),
        data,
    )
}
#[test]
fn pixel_assets_match_manifest() {
    let m: Value =
        serde_json::from_reader(File::open(Path::new(ROOT).join("manifest.json")).unwrap())
            .unwrap();
    for (id, e) in m["chars"].as_object().unwrap() {
        let (w, h, n, bytes) = decode(e);
        assert_eq!(e["frameW"], 64);
        assert_eq!(e["frameH"], 64);
        if id == "sample_01" {
            assert_eq!((w, h, n), (256, 640, 4));
            assert!(bytes.chunks_exact(n).all(|p| matches!(p[3], 0 | 255)));
            assert!(
                bytes
                    .chunks_exact(w * n * 64)
                    .all(|row| row.chunks_exact(n).any(|p| p[3] != 0))
            );
        }
        for anim in e["anims"].as_object().unwrap().values() {
            assert!((anim["row"].as_u64().unwrap() + 1) * 64 <= h as u64);
            assert!(anim["frames"].as_u64().unwrap() * 64 <= w as u64);
        }
    }
    for e in m["fx"].as_object().unwrap().values() {
        let (w, h, n, _) = decode(e);
        assert!(n == 4 || n == 2);
        let frame = w / e["frames"].as_u64().unwrap() as usize;
        assert!(frame > 0 && (e["row"].as_u64().unwrap() as usize + 1) * frame <= h);
    }
    let scene = &m["scene"];
    assert!(scene.get("items").is_none() && scene["props"].get("desk_owner").is_some());
    for group in ["tiles", "walls", "props"] {
        for (id, e) in scene[group].as_object().unwrap() {
            let (w, h, n, b) = decode(e);
            assert_eq!(e["w"], w, "{id}");
            assert_eq!(e["h"], h, "{id}");
            if group == "tiles" {
                assert_eq!((w, h), (128, 128));
                let rgb = |i: usize| &b[i * n..i * n + 3];
                for i in 0..128 {
                    assert_eq!(rgb(i * w), rgb(i * w + 127));
                    assert_eq!(rgb(i), rgb(i + 127 * w));
                }
            }
        }
    }
}
