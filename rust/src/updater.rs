use crate::catalog::{is_safe_public_https_url, no_redirect_http_agent, read_json_bounded, shared_http_agent};
use crate::companion::ct_eq;
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASES_API_URL: &str = "https://api.github.com/repos/BurbsKlopek/sway-rust/releases/latest";
const MIN_APK_BYTES: u64 = 100_000;
const MAX_APK_BYTES: u64 = 150 * 1024 * 1024;
const MAX_RELEASE_JSON_BYTES: u64 = 1024 * 1024;
const MAX_SHA256_BYTES: u64 = 4096;

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub title: String,
    pub notes: String,
    pub published_date: String,
    pub apk_name: String,
    pub apk_url: String,
    pub apk_size: u64,
    pub apk_sha256: Option<String>,
    pub sha256_url: Option<String>,
}

#[derive(Debug, Clone)]
pub enum UpdateCheckOutcome {
    UpToDate { latest: Option<String> },
    Available(ReleaseInfo),
    Error(String),
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: Option<String>,
    name: Option<String>,
    body: Option<String>,
    published_at: Option<String>,
    assets: Option<Vec<GhAsset>>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-256 (zero external crate additions)
// ============================================================================

pub(crate) struct Sha256 {
    state: [u32; 8],
    len: u64,
    buf: [u8; 64],
    buf_len: usize,
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            len: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.len = self.len.wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let need = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + need].copy_from_slice(&data[..need]);
            self.buf_len += need;
            data = &data[need..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub(crate) fn finalize_hex(mut self) -> String {
        let bit_len = self.len;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

pub(crate) fn parse_sha256_hex(text: &str) -> Option<String> {
    for tok in text.split(|c: char| c.is_whitespace() || matches!(c, ':' | '=' | '`')) {
        let t = tok.trim();
        if t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(t.to_ascii_lowercase());
        }
    }
    None
}

pub(crate) fn is_trusted_github_asset_url(url: &str) -> bool {
    if !is_safe_public_https_url(url) {
        return false;
    }
    let trimmed = url.trim();
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains(':') {
        return false;
    }
    let host = authority.trim_end_matches('.').to_ascii_lowercase();
    matches!(
        host.as_str(),
        "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    )
}

pub(crate) fn parse_semver(v: &str) -> (u32, u32, u32) {
    let clean = v.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next().unwrap_or(clean);
    let mut parts = core.split('.');
    let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor, patch)
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    parse_semver(latest) > parse_semver(current)
}

pub fn format_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

pub fn check_for_update() -> UpdateCheckOutcome {
    let agent = shared_http_agent();

    let resp = match agent
        .get(RELEASES_API_URL)
        .set("User-Agent", &format!("Sway-Rust/{CURRENT_VERSION}"))
        .set("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => return UpdateCheckOutcome::UpToDate { latest: None },
        Err(ureq::Error::Status(403, _)) => {
            return UpdateCheckOutcome::Error(
                "GitHub API rate limit reached — try again in a few minutes.".into(),
            );
        }
        Err(e) => return UpdateCheckOutcome::Error(format!("Could not reach GitHub: {e}")),
    };

    let root = match read_json_bounded(resp, MAX_RELEASE_JSON_BYTES) {
        Ok(v) => v,
        Err(e) => return UpdateCheckOutcome::Error(format!("Invalid release metadata: {e}")),
    };
    let gh: GhRelease = match serde_json::from_value(root) {
        Ok(v) => v,
        Err(e) => return UpdateCheckOutcome::Error(format!("Invalid release metadata: {e}")),
    };

    let tag = gh.tag_name.unwrap_or_default();
    if tag.is_empty() {
        return UpdateCheckOutcome::UpToDate { latest: None };
    }

    let clean_ver = tag.trim().trim_start_matches(['v', 'V']).to_string();
    if !is_newer_version(CURRENT_VERSION, &clean_ver) {
        return UpdateCheckOutcome::UpToDate {
            latest: Some(clean_ver),
        };
    }

    let assets = gh.assets.unwrap_or_default();
    let Some(asset) = assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(".apk"))
        .cloned()
    else {
        return UpdateCheckOutcome::Error(format!(
            "Release {tag} was found, but no .apk asset is attached yet."
        ));
    };

    if !is_trusted_github_asset_url(&asset.browser_download_url) {
        return UpdateCheckOutcome::Error("Untrusted APK release asset URL.".into());
    }
    if asset.size < MIN_APK_BYTES || asset.size > MAX_APK_BYTES {
        return UpdateCheckOutcome::Error("Unexpected APK size in release metadata.".into());
    }

    let sha256_asset_name = format!("{}.sha256", asset.name);
    let sha256_url = assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&sha256_asset_name) && a.size <= MAX_SHA256_BYTES)
        .map(|a| a.browser_download_url.clone())
        .filter(|u| is_trusted_github_asset_url(u));

    let published_date = gh
        .published_at
        .as_deref()
        .and_then(|s| s.split('T').next())
        .unwrap_or("")
        .to_string();

    let title = gh
        .name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("Sway Rust {tag}"));

    let notes = gh
        .body
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Performance improvements and bug fixes.".into());

    let apk_sha256 = parse_sha256_hex(&notes);

    UpdateCheckOutcome::Available(ReleaseInfo {
        version: clean_ver,
        tag,
        title,
        notes,
        published_date,
        apk_name: asset.name,
        apk_url: asset.browser_download_url,
        apk_size: asset.size,
        apk_sha256,
        sha256_url,
    })
}

pub(crate) fn stream_verified_apk<R: Read, F: FnMut(u64, u64)>(
    mut reader: R,
    cache_dir: &str,
    expected_size: u64,
    strict_content_len: bool,
    expected_sha256: Option<&str>,
    mut on_progress: F,
) -> Result<String, String> {
    if strict_content_len && !(MIN_APK_BYTES..=MAX_APK_BYTES).contains(&expected_size) {
        return Err("Unexpected APK size metadata.".into());
    }

    let dir = PathBuf::from(cache_dir);
    let _ = fs::create_dir_all(&dir);
    let part_path = dir.join("sway_rust_update.apk.part");
    let final_path = dir.join("sway_rust_update.apk");

    let file =
        File::create(&part_path).map_err(|e| format!("Could not write APK to cache: {e}"))?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();

    let mut buf = [0u8; 64 * 1024];
    let mut downloaded: u64 = 0;
    let mut last_report: u64 = 0;
    let mut header = [0u8; 4];
    let mut header_len = 0usize;

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Network interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        downloaded = downloaded.saturating_add(n as u64);
        if downloaded > MAX_APK_BYTES || (strict_content_len && downloaded > expected_size) {
            drop(writer);
            let _ = fs::remove_file(&part_path);
            return Err("Downloaded APK exceeded expected release size.".into());
        }
        if header_len < 4 {
            let need = (4 - header_len).min(n);
            header[header_len..header_len + need].copy_from_slice(&buf[..need]);
            header_len += need;
            if header_len == 4 && &header != b"PK\x03\x04" {
                drop(writer);
                let _ = fs::remove_file(&part_path);
                return Err("Downloaded file is not a valid Android APK.".into());
            }
        }
        hasher.update(&buf[..n]);
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("Storage write error: {e}"))?;
        if downloaded.saturating_sub(last_report) >= 128 * 1024 {
            last_report = downloaded;
            on_progress(downloaded, expected_size.max(downloaded));
        }
    }

    writer.flush().map_err(|e| format!("Flush error: {e}"))?;
    drop(writer);

    if header_len < 4 || &header != b"PK\x03\x04" {
        let _ = fs::remove_file(&part_path);
        return Err("Downloaded file is not a valid Android APK.".into());
    }
    if downloaded < MIN_APK_BYTES {
        let _ = fs::remove_file(&part_path);
        return Err("Downloaded APK was unexpectedly small.".into());
    }
    if strict_content_len && downloaded != expected_size {
        let _ = fs::remove_file(&part_path);
        return Err("Downloaded APK size did not match expected metadata (truncated or tampered).".into());
    }
    if let Some(exp) = expected_sha256 {
        let norm_exp = exp.trim().to_ascii_lowercase();
        if norm_exp.len() != 64 || !norm_exp.bytes().all(|b| b.is_ascii_hexdigit()) {
            let _ = fs::remove_file(&part_path);
            return Err("Invalid expected SHA-256 digest format.".into());
        }
        let actual_hex = hasher.finalize_hex();
        if !ct_eq(actual_hex.as_bytes(), norm_exp.as_bytes()) {
            let _ = fs::remove_file(&part_path);
            return Err("Downloaded APK SHA-256 checksum mismatch.".into());
        }
    }

    on_progress(downloaded, expected_size.max(downloaded));
    let _ = fs::remove_file(&final_path);
    fs::rename(&part_path, &final_path)
        .map_err(|e| format!("Could not finalize APK file: {e}"))?;

    Ok(final_path.to_string_lossy().to_string())
}

fn fetch_trusted_github_get(url: &str, max_redirects: usize) -> Result<ureq::Response, String> {
    let agent = no_redirect_http_agent();
    let mut cur = url.trim().to_string();
    for _ in 0..=max_redirects {
        if !is_trusted_github_asset_url(&cur) {
            return Err("Blocked untrusted update asset URL or redirect.".into());
        }
        let resp = agent
            .get(&cur)
            .set("User-Agent", &format!("Sway-Rust-Updater/{CURRENT_VERSION}"))
            .call()
            .map_err(|e| format!("Download failed: {e}"))?;
        let status = resp.status();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .header("Location")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Redirect missing Location header.".to_string())?;
            if !is_trusted_github_asset_url(loc) {
                return Err("Blocked redirect to untrusted update origin.".into());
            }
            cur = loc.to_string();
            continue;
        }
        if (200..300).contains(&status) {
            return Ok(resp);
        }
        return Err(format!("Unexpected update server status {status}."));
    }
    Err("Too many redirects while downloading update.".into())
}

pub fn download_apk<F>(
    url: &str,
    cache_dir: &str,
    expected_size: u64,
    expected_sha256: Option<&str>,
    sha256_url: Option<&str>,
    on_progress: F,
) -> Result<String, String>
where
    F: FnMut(u64, u64),
{
    if !(MIN_APK_BYTES..=MAX_APK_BYTES).contains(&expected_size) {
        return Err("Unexpected APK size metadata.".into());
    }

    let resolved_sha = if let Some(exp) = expected_sha256 {
        Some(exp.to_ascii_lowercase())
    } else if let Some(surl) = sha256_url {
        let resp = fetch_trusted_github_get(surl, 5)?;
        let mut raw = Vec::new();
        resp.into_reader()
            .take(MAX_SHA256_BYTES.saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|e| format!("Failed reading checksum file: {e}"))?;
        if raw.len() as u64 > MAX_SHA256_BYTES {
            return Err("Checksum asset exceeded size limit.".into());
        }
        parse_sha256_hex(&String::from_utf8_lossy(&raw))
    } else {
        None
    };

    let _ = Duration::from_secs(12); // retain import clean if unused; agent configured in catalog
    let resp = fetch_trusted_github_get(url, 5)?;

    if let Some(cl) = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok())
    {
        if cl != expected_size {
            return Err("APK download Content-Length mismatch against release metadata.".into());
        }
    }

    stream_verified_apk(
        resp.into_reader(),
        cache_dir,
        expected_size,
        true,
        resolved_sha.as_deref(),
        on_progress,
    )
}
