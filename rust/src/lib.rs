pub mod app;
pub mod bridge;
pub mod catalog;
pub mod companion;
pub mod images;
pub mod models;
pub mod store;
pub mod sync;
pub mod updater;

#[cfg(target_os = "android")]
use android_activity::AndroidApp;
#[cfg(target_os = "android")]
use app::SwayApp;

#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info),
    );
    log::info!(
        "Starting Sway Rust v{} (OpenGL ES 3.0)...",
        env!("CARGO_PKG_VERSION")
    );
    bridge::init(app.vm_as_ptr(), app.activity_as_ptr());

    let options = eframe::NativeOptions {
        android_app: Some(app),
        ..Default::default()
    };

    if let Err(e) = eframe::run_native(
        "Sway Rust",
        options,
        Box::new(|cc| Ok(Box::new(SwayApp::new(cc)))),
    ) {
        log::error!("eframe exited with error: {e:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ExternalIds, MediaItem, MediaType, PersistedState, SwipeAction, TrackedEntry};
    use std::io::Read;

    fn naive_box_blur_reference(img: &mut image::RgbaImage, radius: usize) {
        let w = img.width() as usize;
        let h = img.height() as usize;
        if w == 0 || h == 0 || radius == 0 {
            return;
        }
        let src = img.as_raw().clone();
        let mut tmp = vec![0u8; src.len()];
        let r = radius as isize;

        for y in 0..h {
            for x in 0..w {
                let (mut sr, mut sg, mut sb, mut cnt) = (0u32, 0u32, 0u32, 0u32);
                let x0 = (x as isize - r).max(0) as usize;
                let x1 = (x as isize + r).min(w as isize - 1) as usize;
                for xx in x0..=x1 {
                    let idx = (y * w + xx) * 4;
                    sr += src[idx] as u32;
                    sg += src[idx + 1] as u32;
                    sb += src[idx + 2] as u32;
                    cnt += 1;
                }
                let out_idx = (y * w + x) * 4;
                tmp[out_idx] = (sr / cnt) as u8;
                tmp[out_idx + 1] = (sg / cnt) as u8;
                tmp[out_idx + 2] = (sb / cnt) as u8;
                tmp[out_idx + 3] = 255;
            }
        }
        let dst = img.as_mut();
        for y in 0..h {
            let y0 = (y as isize - r).max(0) as usize;
            let y1 = (y as isize + r).min(h as isize - 1) as usize;
            let cnt = (y1 - y0 + 1) as u32;
            for x in 0..w {
                let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
                for yy in y0..=y1 {
                    let idx = (yy * w + x) * 4;
                    sr += tmp[idx] as u32;
                    sg += tmp[idx + 1] as u32;
                    sb += tmp[idx + 2] as u32;
                }
                let out_idx = (y * w + x) * 4;
                dst[out_idx] = (sr / cnt) as u8;
                dst[out_idx + 1] = (sg / cnt) as u8;
                dst[out_idx + 2] = (sb / cnt) as u8;
                dst[out_idx + 3] = 255;
            }
        }
    }

    #[test]
    fn sliding_window_box_blur_matches_reference_bit_for_bit() {
        for &(w, h, r) in &[(1, 1, 3), (5, 3, 1), (5, 3, 9), (37, 23, 7), (320, 180, 9)] {
            let mut fast = image::RgbaImage::from_fn(w, h, |x, y| {
                image::Rgba([
                    ((x * 17 + y * 31) % 256) as u8,
                    ((x * 43 + y * 13 + 70) % 256) as u8,
                    ((x * 7 + y * 59 + 140) % 256) as u8,
                    255,
                ])
            });
            let mut naive = fast.clone();
            images::fast_box_blur_rgba(&mut fast, r);
            naive_box_blur_reference(&mut naive, r);
            assert_eq!(
                fast.as_raw(),
                naive.as_raw(),
                "Mismatch for {w}x{h} radius={r}"
            );
        }
    }

    #[test]
    fn semver_comparison_handles_prefixes_and_prerelease() {
        assert!(updater::is_newer_version("1.1.0", "1.2.0"));
        assert!(updater::is_newer_version("v1.1.0", "V1.10.0"));
        assert!(updater::is_newer_version("1.1.0", "2.0.0-rc1"));
        assert!(!updater::is_newer_version("1.1.0", "v1.1.0"));
        assert!(!updater::is_newer_version("1.2.0", "1.1.9"));
        assert_eq!(updater::parse_semver("v1.12.3+build"), (1, 12, 3));
    }

    struct ByteByByteReader<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl Read for ByteByByteReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            buf[0] = self.data[self.pos];
            self.pos += 1;
            Ok(1)
        }
    }

    #[test]
    fn updater_verifies_apk_magic_across_fragmented_reads() {
        let dir = std::env::temp_dir().join("sway_rust_test_updater");
        let _ = std::fs::remove_dir_all(&dir);
        let dir_s = dir.to_string_lossy().to_string();

        // Valid PKZIP header split 1 byte at a time with matching SHA-256
        let mut valid_apk = vec![0xAAu8; 120_000];
        valid_apk[0..4].copy_from_slice(b"PK\x03\x04");
        let valid_sha = updater::sha256_hex(&valid_apk);
        let reader = ByteByByteReader {
            data: &valid_apk,
            pos: 0,
        };
        let path = updater::stream_verified_apk(
            reader,
            &dir_s,
            valid_apk.len() as u64,
            true,
            Some(&valid_sha),
            |_, _| {},
        )
        .expect("1-byte chunked valid APK should succeed");
        assert!(std::path::Path::new(&path).exists());

        // SHA-256 mismatch rejected
        let reader_bad_sha = ByteByByteReader {
            data: &valid_apk,
            pos: 0,
        };
        let err_sha = updater::stream_verified_apk(
            reader_bad_sha,
            &dir_s,
            valid_apk.len() as u64,
            true,
            Some(&"0".repeat(64)),
            |_, _| {},
        )
        .unwrap_err();
        assert!(err_sha.contains("SHA-256"));

        // Truncated download rejected
        let reader_trunc = ByteByByteReader {
            data: &valid_apk,
            pos: 0,
        };
        let err = updater::stream_verified_apk(
            reader_trunc,
            &dir_s,
            (valid_apk.len() + 100) as u64,
            true,
            Some(&valid_sha),
            |_, _| {},
        )
        .unwrap_err();
        assert!(err.contains("size did not match"));

        // Bad magic rejected
        let bad = vec![0x00u8; 120_000];
        let bad_sha = updater::sha256_hex(&bad);
        let reader_bad = ByteByByteReader { data: &bad, pos: 0 };
        let err_bad = updater::stream_verified_apk(
            reader_bad,
            &dir_s,
            120_000,
            true,
            Some(&bad_sha),
            |_, _| {},
        )
        .unwrap_err();
        assert!(err_bad.contains("not a valid Android APK"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tv_viewport_scaling_hits_960x540_logical_canvas() {
        assert!((app::compute_tv_pixels_per_point(1280.0, 720.0) - (1280.0 / 960.0)).abs() < 0.001);
        assert!((app::compute_tv_pixels_per_point(1920.0, 1080.0) - 2.0).abs() < 0.001);
        assert!((app::compute_tv_pixels_per_point(2560.0, 1440.0) - (2560.0 / 960.0)).abs() < 0.001);
        assert!((app::compute_tv_pixels_per_point(3840.0, 2160.0) - 4.0).abs() < 0.001);
        assert!((app::compute_tv_pixels_per_point(0.0, 0.0) - 2.0).abs() < 0.001);
    }

    #[test]
    fn companion_form_decoding_and_html_escaping() {
        let params = companion::parse_form("trakt_id=abc+123&simkl_id=foo%2Fbar%3D1&empty=");
        assert_eq!(params.get("trakt_id").map(String::as_str), Some("abc 123"));
        assert_eq!(params.get("simkl_id").map(String::as_str), Some("foo/bar=1"));
        assert_eq!(params.get("empty").map(String::as_str), Some(""));
        assert_eq!(
            companion::esc(r#"<script>"a'&b"</script>"#),
            "&lt;script&gt;&quot;a&#39;&amp;b&quot;&lt;/script&gt;"
        );
    }

    #[test]
    fn url_encode_and_trailer_builder() {
        assert_eq!(bridge::url_encode("Sci-Fi & Drama!"), "Sci-Fi%20%26%20Drama%21");
        let item = catalog::fallback_seed_deck(MediaType::Show).remove(0);
        assert_eq!(
            bridge::build_trailer_url(&item, Some("xEQP4VVuyrY")),
            "https://www.youtube.com/watch?v=xEQP4VVuyrY"
        );
        let fallback_url = bridge::build_trailer_url(&item, Some("bad"));
        assert!(fallback_url.starts_with("https://www.youtube.com/tv#/search?q="));
        assert!(fallback_url.contains("2022"));
    }

    #[test]
    fn catalog_parsing_and_ids_helpers() {
        assert!(catalog::is_valid_youtube_id("xEQP4VVuyrY"));
        assert!(!catalog::is_valid_youtube_id("short"));
        assert_eq!(
            catalog::extract_first_video_id(r#"{"videoId":"Way9Dexny3w"}"#).as_deref(),
            Some("Way9Dexny3w")
        );
        assert_eq!(catalog::extract_latest_year("2013–2023"), 2023);
        assert!(catalog::extract_latest_year("2022–") >= 2025);

        let a = ExternalIds {
            imdb: Some("tt11280740".into()),
            ..Default::default()
        };
        let b = ExternalIds {
            trakt: Some(42),
            tmdb: Some(99),
            ..Default::default()
        };
        let merged = a.merge_with(&b);
        assert_eq!(merged.imdb.as_deref(), Some("tt11280740"));
        assert_eq!(merged.trakt, Some(42));
        assert_eq!(merged.tmdb, Some(99));
        assert_eq!(merged.canonical_key("Severance", "2022"), "imdb:tt11280740");
    }

    #[test]
    fn persisted_state_backward_compat_and_atomic_roundtrip() {
        // Missing fields in older JSON still deserialize cleanly
        let partial: PersistedState = serde_json::from_str(r#"{"settings":{}}"#).unwrap();
        assert!(partial.settings.backdrop_blur_enabled);
        assert!(partial.tracked.is_empty());

        let mut state = PersistedState::default();
        let item: MediaItem = catalog::fallback_seed_deck(MediaType::Movie).remove(0);
        let id = item.id.clone();
        state.tracked.insert(
            id.clone(),
            TrackedEntry {
                item,
                action: SwipeAction::ToWatch,
                updated_at_ms: 123456,
                user_rating: Some(9),
                synced_trakt: false,
                synced_simkl: false,
            },
        );
        let path = std::env::temp_dir().join("sway_rust_test_state.json");
        store::save_state_to(&path, &state).unwrap();
        let loaded = store::load_state_from(&path);
        assert_eq!(loaded.tracked.get(&id).and_then(|e| e.user_rating), Some(9));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn companion_header_parsing_and_auth_guards() {
        // UTF-8 boundary edge cases must never panic
        assert_eq!(companion::parse_content_length(b"GET / HTTP/1.1\x80\r\n\r\n"), 0);
        assert_eq!(companion::parse_content_length(b"X-Test-Header:\xc3\xa9\r\n\r\n"), 0);
        assert_eq!(
            companion::parse_content_length(b"POST / HTTP/1.1\r\nContent-Length: 42\r\n\r\n"),
            42
        );

        assert!(companion::is_valid_host_header("192.168.1.50:8766"));
        assert!(companion::is_valid_host_header("localhost:8766"));
        assert!(companion::is_valid_host_header("[::1]:8766"));
        assert!(!companion::is_valid_host_header("evil.example:8766"));
        assert!(companion::ct_eq(b"secret123", b"secret123"));
        assert!(!companion::ct_eq(b"secret123", b"secret124"));
        assert!(!companion::ct_eq(b"short", b"longer"));

        let initial = crate::models::StoredCredentials {
            trakt_client_id: "pub_id".into(),
            trakt_client_secret: "super_secret_trakt".into(),
            simkl_client_id: "simkl_id_1".into(),
            tmdb_api_key: "super_secret_tmdb".into(),
            ..Default::default()
        };
        let shared = std::sync::Arc::new(std::sync::Mutex::new(initial));
        let submitted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sub_flag = std::sync::Arc::clone(&submitted);
        let token = "tok_0123456789abcdef";

        // Missing token -> 403 and no secret leakage
        let unauth = companion::process_http_request(
            b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8766\r\n\r\n",
            &shared,
            token,
            &|_| {},
        );
        assert!(unauth.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(!unauth.contains("super_secret_trakt"));

        // Valid token GET -> 200 without reflecting secret/tmdb values
        let ok_get = companion::process_http_request(
            format!("GET /?t={token} HTTP/1.1\r\nHost: 127.0.0.1:8766\r\n\r\n").as_bytes(),
            &shared,
            token,
            &|_| {},
        );
        assert!(ok_get.starts_with("HTTP/1.1 200 OK"));
        assert!(ok_get.contains("pub_id"));
        assert!(!ok_get.contains("super_secret_trakt"));
        assert!(!ok_get.contains("super_secret_tmdb"));

        // Cross-site POST rejected even with token
        let xsite = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1:8766\r\nSec-Fetch-Site: cross-site\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 40\r\n\r\ntoken={token}&trakt_id=hijacked"
        );
        let xsite_resp = companion::process_http_request(
            xsite.as_bytes(),
            &shared,
            token,
            &|_| sub_flag.store(true, std::sync::atomic::Ordering::SeqCst),
        );
        assert!(xsite_resp.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(!submitted.load(std::sync::atomic::Ordering::SeqCst));

        // Valid POST updates public ID while preserving existing blank secret
        let body = format!("token={token}&trakt_id=new_id&trakt_secret=&simkl_id=new_simkl&tmdb_key=");
        let valid_post = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1:8766\r\nOrigin: http://127.0.0.1:8766\r\nSec-Fetch-Site: same-origin\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let ok_post = companion::process_http_request(
            valid_post.as_bytes(),
            &shared,
            token,
            &|_| sub_flag.store(true, std::sync::atomic::Ordering::SeqCst),
        );
        assert!(ok_post.starts_with("HTTP/1.1 200 OK"));
        assert!(submitted.load(std::sync::atomic::Ordering::SeqCst));
        let creds = shared.lock().unwrap();
        assert_eq!(creds.trakt_client_id, "new_id");
        assert_eq!(creds.trakt_client_secret, "super_secret_trakt");
        assert_eq!(creds.tmdb_api_key, "super_secret_tmdb");
    }

    #[test]
    fn catalog_and_image_security_bounds() {
        // Regression tests for UTF-8 slice panic in extract_first_video_id
        assert_eq!(catalog::extract_first_video_id("\"videoId\":\""), None);
        assert_eq!(catalog::extract_first_video_id("\"videoId\":\"éxxxxxxxxxx\""), None);
        assert_eq!(
            catalog::extract_first_video_id("\"videoId\":\"é\"videoId\":\"Way9Dexny3w\"").as_deref(),
            Some("Way9Dexny3w")
        );

        assert!(catalog::is_valid_imdb_id("tt11280740"));
        assert!(!catalog::is_valid_imdb_id("tt123/../evil"));
        assert!(catalog::is_valid_slug_segment("abc-123_poster.01"));
        assert!(!catalog::is_valid_slug_segment("../secret"));

        assert!(catalog::is_safe_public_https_url("https://images.metahub.space/poster/large/tt11280740/img"));
        assert!(!catalog::is_safe_public_https_url("http://127.0.0.1:8080/x.png"));
        assert!(!catalog::is_safe_public_https_url("https://169.254.169.254/latest/meta-data/"));
        assert!(!catalog::is_safe_public_https_url("https://localhost/test.png"));

        // Minimal PNG header with valid IHDR CRC declaring width=8192, height=1 must be rejected cleanly
        let wide_png: [u8; 33] = [
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D,
            0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x20, 0x00, // width = 8192 (> MAX_IMAGE_DIM=4096)
            0x00, 0x00, 0x00, 0x01, // height = 1
            8, 0, 0, 0, 0,
            0x53, 0x20, 0x7F, 0xBC, // valid IHDR CRC
        ];
        assert!(images::decode_bounded_image(&wide_png).is_none());

        // Valid 1x1 PNG must still decode normally
        let valid_1x1_png: [u8; 67] = [
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x00, 0x00, 0x00, 0x00, 0x3A, 0x7E, 0x9B, 0x55,
            0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54,
            0x78, 0x9C, 0x63, 0x60, 0x00, 0x00, 0x00, 0x02,
            0x00, 0x01, 0x48, 0xAF, 0xA4, 0x71,
            0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
            0xAE, 0x42, 0x60, 0x82,
        ];
        assert!(images::decode_bounded_image(&valid_1x1_png).is_some());
    }

    #[test]
    fn updater_sha256_url_and_pending_op_compat() {
        assert_eq!(
            updater::sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            updater::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            updater::parse_sha256_hex("SHA256: BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD  Sway.apk"),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string())
        );
        assert!(updater::is_trusted_github_asset_url("https://github.com/BurbsKlopek/sway-rust/releases/download/v1.1.0/Sway.apk"));
        assert!(updater::is_trusted_github_asset_url("https://objects.githubusercontent.com/github-production-release-asset/123"));
        assert!(!updater::is_trusted_github_asset_url("http://github.com/Sway.apk"));
        assert!(!updater::is_trusted_github_asset_url("https://evil.example/Sway.apk"));

        // Backward-compatible PendingSyncOp deserialization without account_id
        let item = catalog::fallback_seed_deck(MediaType::Movie).remove(0);
        let raw_op = serde_json::json!({
            "op_id": "op1",
            "provider": "Trakt",
            "op_type": "AddWatchlist",
            "item": item,
            "rating": null,
            "attempts": 0
        });
        let parsed: crate::models::PendingSyncOp = serde_json::from_value(raw_op).unwrap();
        assert_eq!(parsed.account_id, None);
    }
}
