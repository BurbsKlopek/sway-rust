use crate::bridge;
use crate::models::StoredCredentials;
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_CONCURRENT_CLIENTS: usize = 8;
const MAX_CONCURRENT_PER_IP: usize = 2;
const MAX_REQUEST_BYTES: usize = 24_576;
const MAX_REQUEST_DURATION: Duration = Duration::from_secs(10);
const PER_READ_TIMEOUT: Duration = Duration::from_secs(3);
const LAN_IP_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct CompanionSubmission {
    pub trakt_id: String,
    pub trakt_secret: String,
    pub simkl_id: String,
    pub tmdb_key: String,
}

pub struct CompanionServerHandle {
    pub shared_creds: Arc<Mutex<StoredCredentials>>,
    pub bound_port: Arc<AtomicU16>,
    pub pairing_token: Arc<String>,
    cached_ip: Mutex<Option<(Option<String>, Instant)>>,
}

impl CompanionServerHandle {
    pub fn current_url(&self) -> Option<String> {
        let port = self.bound_port.load(Ordering::Relaxed);
        if port == 0 {
            return None;
        }
        let ip = {
            let mut guard = self.cached_ip.lock().ok()?;
            let fresh = guard
                .as_ref()
                .is_some_and(|(_, ts)| ts.elapsed() < LAN_IP_CACHE_TTL);
            if !fresh {
                *guard = Some((bridge::get_lan_ip(), Instant::now()));
            }
            guard.as_ref().and_then(|(ip, _)| ip.clone())
        }?;
        Some(format!("http://{ip}:{port}/?t={}", self.pairing_token))
    }
}

struct ActiveClientGuard {
    total: Arc<AtomicUsize>,
    per_ip: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.total.fetch_sub(1, Ordering::AcqRel);
        if let Ok(mut map) = self.per_ip.lock() {
            if let Some(count) = map.get_mut(&self.ip) {
                if *count <= 1 {
                    map.remove(&self.ip);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

pub(crate) fn generate_pairing_token() -> String {
    let mut bytes = [0u8; 16];
    let mut seeded = false;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut bytes).is_ok() {
            seeded = true;
        }
    }
    if !seeded {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let rs1 = RandomState::new();
        let rs2 = RandomState::new();
        let mut h1 = rs1.build_hasher();
        h1.write_u128(now_ns);
        h1.write_u32(std::process::id());
        let mut h2 = rs2.build_hasher();
        h2.write_u64(h1.finish());
        h2.write_u128(Instant::now().elapsed().as_nanos());
        bytes[..8].copy_from_slice(&h1.finish().to_le_bytes());
        bytes[8..].copy_from_slice(&h2.finish().to_le_bytes());
    }
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

pub fn start_companion_server<F>(
    initial: StoredCredentials,
    on_submit: F,
) -> CompanionServerHandle
where
    F: Fn(CompanionSubmission) + Send + Sync + 'static,
{
    let shared_creds = Arc::new(Mutex::new(initial));
    let bound_port = Arc::new(AtomicU16::new(0));
    let pairing_token = Arc::new(generate_pairing_token());

    let creds_bg = Arc::clone(&shared_creds);
    let port_bg = Arc::clone(&bound_port);
    let token_bg = Arc::clone(&pairing_token);
    let cb = Arc::new(on_submit);

    let _ = std::thread::Builder::new()
        .name("sway-companion".into())
        .spawn(move || {
            // Try ports 8766..=8770 so Sway Rust never collides with other apps on 8765
            let mut listener_opt = None;
            for port in [8766u16, 8765, 8767, 8768, 8769, 8770] {
                if let Ok(l) = TcpListener::bind(("0.0.0.0", port)) {
                    port_bg.store(port, Ordering::Relaxed);
                    listener_opt = Some(l);
                    break;
                }
            }
            let Some(listener) = listener_opt else {
                log::warn!("Could not bind Companion HTTP server");
                return;
            };

            let active = Arc::new(AtomicUsize::new(0));
            let active_per_ip = Arc::new(Mutex::new(HashMap::<IpAddr, usize>::new()));
            for stream in listener.incoming().flatten() {
                let peer_ip = stream
                    .peer_addr()
                    .map(|a| a.ip())
                    .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

                let per_ip_ok = if let Ok(mut map) = active_per_ip.lock() {
                    let count = map.entry(peer_ip).or_insert(0);
                    if *count >= MAX_CONCURRENT_PER_IP {
                        false
                    } else {
                        *count += 1;
                        true
                    }
                } else {
                    false
                };
                if !per_ip_ok {
                    drop(stream);
                    continue;
                }

                let cur = active.fetch_add(1, Ordering::AcqRel);
                let guard = ActiveClientGuard {
                    total: Arc::clone(&active),
                    per_ip: Arc::clone(&active_per_ip),
                    ip: peer_ip,
                };
                if cur >= MAX_CONCURRENT_CLIENTS {
                    drop(guard);
                    drop(stream);
                    continue;
                }

                let c = Arc::clone(&creds_bg);
                let t = Arc::clone(&token_bg);
                let cb_ref = Arc::clone(&cb);
                let _ = std::thread::Builder::new()
                    .name("sway-comp-req".into())
                    .spawn(move || {
                        let _guard = guard;
                        let _ = handle_client(stream, &c, &t, &*cb_ref);
                    });
            }
        });

    CompanionServerHandle {
        shared_creds,
        bound_port,
        pairing_token,
        cached_ip: Mutex::new(None),
    }
}

pub(crate) fn parse_content_length(hdr_bytes: &[u8]) -> usize {
    let hdr_str = String::from_utf8_lossy(hdr_bytes);
    hdr_str
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

pub(crate) fn is_valid_host_header(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((ip_part, after_bracket)) = rest.split_once(']') else {
            return false;
        };
        if ip_part.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        return match after_bracket {
            "" => true,
            p => p
                .strip_prefix(':')
                .and_then(|port| port.parse::<u16>().ok())
                .is_some_and(|port| port > 0),
        };
    }
    let (name, port_ok) = match trimmed.split_once(':') {
        Some((n, p)) => (
            n,
            p.parse::<u16>().ok().is_some_and(|port| port > 0),
        ),
        None => (trimmed, true),
    };
    port_ok && (name.eq_ignore_ascii_case("localhost") || name.parse::<Ipv4Addr>().is_ok())
}

fn forbidden_response(msg: &str) -> String {
    let body = format!(
        "<!DOCTYPE html><html><body style='font-family:sans-serif;background:#050b0c;color:#f8fafc;padding:32px;'><h2>403 Forbidden</h2><p>{}</p></body></html>",
        esc(msg)
    );
    format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

fn handle_client(
    mut stream: TcpStream,
    shared_creds: &Arc<Mutex<StoredCredentials>>,
    pairing_token: &str,
    on_submit: &(dyn Fn(CompanionSubmission) + Send + Sync),
) -> Option<()> {
    let _ = stream.set_write_timeout(Some(PER_READ_TIMEOUT));
    let deadline = Instant::now() + MAX_REQUEST_DURATION;

    let mut buf = vec![0u8; MAX_REQUEST_BYTES];
    let mut total = 0usize;
    let mut parsed_content_len: Option<usize> = None;
    let mut header_end: Option<usize> = None;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(remaining.min(PER_READ_TIMEOUT)));

        match stream.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if header_end.is_none() {
                    if let Some(pos) = find_subslice(&buf[..total], b"\r\n\r\n") {
                        header_end = Some(pos);
                        parsed_content_len = Some(parse_content_length(&buf[..pos]));
                    }
                }
                if let Some(hdr_end) = header_end {
                    let body_start = hdr_end + 4;
                    let want = body_start.saturating_add(parsed_content_len.unwrap_or(0));
                    if total >= want || total >= buf.len() {
                        break;
                    }
                } else if total >= buf.len() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if total == 0 || header_end.is_none() {
        return None;
    }

    let resp = process_http_request(&buf[..total], shared_creds, pairing_token, on_submit);
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
    Some(())
}

pub(crate) fn process_http_request(
    raw_req: &[u8],
    shared_creds: &Arc<Mutex<StoredCredentials>>,
    pairing_token: &str,
    on_submit: &(dyn Fn(CompanionSubmission) + Send + Sync),
) -> String {
    let total = raw_req.len();
    let hdr_end = find_subslice(raw_req, b"\r\n\r\n").unwrap_or(total);
    let hdr_str = String::from_utf8_lossy(&raw_req[..hdr_end]);
    let mut lines = hdr_str.lines();
    let first_line = lines.next().unwrap_or("");

    let mut req_parts = first_line.split_whitespace();
    let method = req_parts.next().unwrap_or("");
    let target = req_parts.next().unwrap_or("/");
    let (path, query_str) = target.split_once('?').unwrap_or((target, ""));

    // Fast-path browser icon probe
    if method == "GET" && path == "/favicon.ico" {
        return "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_string();
    }

    let mut host_hdr: Option<&str> = None;
    let mut origin_hdr: Option<&str> = None;
    let mut sec_fetch_site: Option<&str> = None;
    let mut content_type_hdr: Option<&str> = None;

    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kt = k.trim();
            let vt = v.trim();
            if kt.eq_ignore_ascii_case("host") {
                host_hdr = Some(vt);
            } else if kt.eq_ignore_ascii_case("origin") {
                origin_hdr = Some(vt);
            } else if kt.eq_ignore_ascii_case("sec-fetch-site") {
                sec_fetch_site = Some(vt);
            } else if kt.eq_ignore_ascii_case("content-type") {
                content_type_hdr = Some(vt);
            }
        }
    }

    let Some(host_val) = host_hdr.filter(|h| is_valid_host_header(h)) else {
        return forbidden_response("Invalid Host header.");
    };

    let query_params = parse_form(query_str);
    let query_token = query_params.get("t").map(String::as_str).unwrap_or("");

    let parsed_content_len = parse_content_length(&raw_req[..hdr_end]);
    let body_start = (hdr_end + 4).min(total);
    let body_end = if parsed_content_len > 0 {
        body_start.saturating_add(parsed_content_len).min(total)
    } else {
        total
    };
    let body_part = String::from_utf8_lossy(&raw_req[body_start..body_end]);

    let mut saved = false;
    if method == "POST" {
        if sec_fetch_site.is_some_and(|s| s.eq_ignore_ascii_case("cross-site")) {
            return forbidden_response("Cross-site POST rejected.");
        }
        if let Some(orig) = origin_hdr {
            let orig_auth = orig
                .strip_prefix("http://")
                .or_else(|| orig.strip_prefix("https://"))
                .and_then(|s| s.split('/').next())
                .unwrap_or("");
            if !is_valid_host_header(orig_auth) || !orig_auth.eq_ignore_ascii_case(host_val) {
                return forbidden_response("Origin mismatch.");
            }
        }
        let ct_ok = content_type_hdr
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/x-www-form-urlencoded"));
        if !ct_ok {
            return forbidden_response("Unsupported Content-Type.");
        }

        let params = parse_form(&body_part);
        let form_token = params.get("token").map(String::as_str).unwrap_or("");
        let token_ok = (!form_token.is_empty() && ct_eq(form_token.as_bytes(), pairing_token.as_bytes()))
            || (!query_token.is_empty() && ct_eq(query_token.as_bytes(), pairing_token.as_bytes()));
        if !token_ok {
            return forbidden_response("Missing or invalid pairing token. Re-scan the QR code on your TV.");
        }

        let Ok(mut guard) = shared_creds.lock() else {
            return forbidden_response("Server busy.");
        };
        if let Some(v) = params.get("trakt_id") {
            guard.trakt_client_id = v.trim().to_string();
        }
        if params.get("clear_trakt_secret").is_some_and(|v| v == "1") {
            guard.trakt_client_secret.clear();
        } else if let Some(v) = params.get("trakt_secret").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            guard.trakt_client_secret = v.to_string();
        }
        if let Some(v) = params.get("simkl_id") {
            guard.simkl_client_id = v.trim().to_string();
        }
        if params.get("clear_tmdb_key").is_some_and(|v| v == "1") {
            guard.tmdb_api_key.clear();
        } else if let Some(v) = params.get("tmdb_key").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            guard.tmdb_api_key = v.to_string();
        }
        let sub = CompanionSubmission {
            trakt_id: guard.trakt_client_id.clone(),
            trakt_secret: guard.trakt_client_secret.clone(),
            simkl_id: guard.simkl_client_id.clone(),
            tmdb_key: guard.tmdb_api_key.clone(),
        };
        drop(guard);
        on_submit(sub);
        saved = true;
    } else if method == "GET" {
        if query_token.is_empty() || !ct_eq(query_token.as_bytes(), pairing_token.as_bytes()) {
            return forbidden_response("Scan the Phone Companion QR code on your TV to open an authorized session.");
        }
    } else {
        return forbidden_response("Method not allowed.");
    }

    let Ok(guard) = shared_creds.lock() else {
        return forbidden_response("Server busy.");
    };
    let snapshot = guard.clone();
    drop(guard);

    let html = render_html(&snapshot, saved, pairing_token);
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n{}",
        html.len(),
        html
    )
}

pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub(crate) fn percent_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let raw = s.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'+' => {
                bytes.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < raw.len() => {
                let hex = std::str::from_utf8(&raw[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    bytes.push(v);
                    i += 3;
                } else {
                    bytes.push(raw[i]);
                    i += 1;
                }
            }
            b => {
                bytes.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(crate) fn parse_form(body: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in body.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

pub(crate) fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_html(creds: &StoredCredentials, saved: bool, pairing_token: &str) -> String {
    let banner = if saved {
        "<div class='saved'>✓ Sent to Sway Rust on your TV! Select 'Connect with TV Code' on screen.</div>"
    } else {
        ""
    };
    let secret_placeholder = if creds.trakt_client_secret.trim().is_empty() {
        "64-char Trakt Client Secret"
    } else {
        "Saved on TV — leave blank to keep"
    };
    let tmdb_placeholder = if creds.tmdb_api_key.trim().is_empty() {
        "Optional"
    } else {
        "Saved on TV — leave blank to keep"
    };
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8"/>
  <meta name="viewport" content="width=device-width, initial-scale=1"/>
  <title>Sway Rust · Sync Companion</title>
  <style>
    * {{ box-sizing: border-box; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; }}
    body {{
      margin: 0; padding: 24px 16px; min-height: 100vh; color: #f8fafc;
      background: radial-gradient(circle at top right, #123532, #050b0c 68%);
    }}
    .card {{
      max-width: 520px; margin: 0 auto; padding: 26px;
      background: rgba(13, 25, 27, 0.84);
      border: 1px solid rgba(45, 212, 191, 0.28);
      border-radius: 24px;
      box-shadow: 0 24px 60px rgba(0,0,0,0.6);
      backdrop-filter: blur(18px);
    }}
    h1 {{ margin: 0 0 6px; font-size: 24px; font-weight: 800; letter-spacing: -0.4px; }}
    p.sub {{ margin: 0 0 20px; color: #94a3b8; font-size: 14px; line-height: 1.45; }}
    .saved {{
      padding: 12px 16px; margin-bottom: 18px; border-radius: 14px;
      background: rgba(45, 212, 191, 0.18); border: 1px solid #2dd4bf;
      color: #5eead4; font-weight: 700; font-size: 14px;
    }}
    .section {{ margin-bottom: 18px; padding-bottom: 14px; border-bottom: 1px solid rgba(255,255,255,0.08); }}
    label {{ display: block; font-size: 12px; font-weight: 700; letter-spacing: 0.4px; color: #cbd5e1; margin-bottom: 6px; }}
    input[type="text"], input[type="password"] {{
      width: 100%; padding: 13px 14px; border-radius: 12px; border: 1px solid rgba(255,255,255,0.16);
      background: rgba(5, 11, 12, 0.8); color: #fff; font-size: 14px; margin-bottom: 10px;
    }}
    input:focus {{ outline: none; border-color: #2dd4bf; }}
    .chk {{ display: flex; align-items: center; gap: 8px; font-size: 12px; color: #94a3b8; margin-bottom: 10px; font-weight: 500; }}
    .hint {{ font-size: 12px; color: #94a3b8; margin-top: -2px; margin-bottom: 10px; }}
    a {{ color: #2dd4bf; text-decoration: none; font-weight: 600; }}
    button {{
      width: 100%; padding: 15px; border: none; border-radius: 14px; cursor: pointer;
      font-size: 16px; font-weight: 800; color: #041312;
      background: linear-gradient(135deg, #2dd4bf, #f5c451);
      box-shadow: 0 10px 28px rgba(45, 212, 191, 0.35);
    }}
  </style>
</head>
<body>
  <div class="card">
    <h1>Sway Rust · Phone Companion</h1>
    <p class="sub">Paste your Trakt or Simkl API credentials below and tap Save. Your TV updates immediately so you can authorize with one QR scan.</p>
    {banner}
    <form method="POST" action="/">
      <input type="hidden" name="token" value="{}"/>
      <div class="section">
        <label>Trakt Client ID</label>
        <input type="text" name="trakt_id" placeholder="64-char Trakt Client ID" value="{}" autocomplete="off"/>
        <label>Trakt Client Secret</label>
        <input type="password" name="trakt_secret" placeholder="{}" value="" autocomplete="off"/>
        <label class="chk"><input type="checkbox" name="clear_trakt_secret" value="1"/> Clear saved Trakt Client Secret</label>
        <div class="hint">Create free at <a href="https://trakt.tv/oauth/applications/new" target="_blank">trakt.tv/oauth/applications</a> (Redirect URI: <code>urn:ietf:wg:oauth:2.0:oob</code>)</div>
      </div>
      <div class="section">
        <label>Simkl Client ID</label>
        <input type="text" name="simkl_id" placeholder="Simkl Client ID" value="{}" autocomplete="off"/>
        <div class="hint">Create free at <a href="https://simkl.com/settings/developer/new/" target="_blank">simkl.com/settings/developer</a></div>
      </div>
      <div class="section" style="border-bottom:none;">
        <label>Optional TMDB API Key</label>
        <input type="password" name="tmdb_key" placeholder="{}" value="" autocomplete="off"/>
        <label class="chk"><input type="checkbox" name="clear_tmdb_key" value="1"/> Clear saved TMDB API Key</label>
      </div>
      <button type="submit">Save to Sway Rust</button>
    </form>
  </div>
</body>
</html>"#,
        esc(pairing_token),
        esc(&creds.trakt_client_id),
        secret_placeholder,
        esc(&creds.simkl_client_id),
        tmdb_placeholder,
    )
}
