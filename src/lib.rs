//! Umami analytics feeder as an http-wasm plugin for Sōzune.
//!
//! For each tracked request it builds an Umami `/api/send` pageview event and
//! fires it with the fire-and-forget `http_send` extension — the request is
//! never delayed waiting on Umami, and the response is never read.
//!
//! Tracking happens in the request phase (the http-wasm ABI only exposes the
//! request line / headers there). A consequence is that, unlike the reference
//! Traefik plugin, we cannot filter on the backend status code; every tracked
//! request is reported. Resource filtering by extension is still applied.
//!
//! Configuration (JSON via `get_config`):
//! ```json
//! {
//!   "umami_host": "http://umami:3000",
//!   "websites": { "app.example.com": "<website-id>" }
//! }
//! ```
//! Only requests whose host is a key in `websites` are tracked. The matching
//! website id is sent in the event. `umami_host` must be listed in the plugin's
//! `allowed_hosts` in Sōzune so the host permits the outbound call.
//!
//! Targets wasm32-unknown-unknown; std is used only for its allocator (no I/O).

const REQUEST: i32 = 0;

#[link(wasm_import_module = "http_handler")]
unsafe extern "C" {
    fn get_config(buf: i32, buf_limit: i32) -> i32;
    fn get_uri(buf: i32, buf_limit: i32) -> i32;
    fn get_header_values(kind: i32, name: i32, name_len: i32, buf: i32, buf_limit: i32) -> i64;
    fn http_send(req_ptr: i32, req_len: i32) -> i32;
}

fn read_via<F: Fn(i32, i32) -> i32>(cap: usize, f: F) -> String {
    let mut buf = vec![0u8; cap];
    let len = f(buf.as_mut_ptr() as i32, cap as i32);
    let len = if len < 0 { 0 } else { (len as usize).min(cap) };
    buf.truncate(len);
    String::from_utf8(buf).unwrap_or_default()
}

/// First value of a request header (NUL-terminated list), or empty.
fn request_header(name: &str) -> String {
    let mut buf = vec![0u8; 512];
    let res = unsafe {
        get_header_values(
            REQUEST,
            name.as_ptr() as i32,
            name.len() as i32,
            buf.as_mut_ptr() as i32,
            512,
        )
    };
    let len = (res & 0xffff_ffff) as usize;
    buf.truncate(len.min(512));
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..end].to_vec()).unwrap_or_default()
}

/// Extract a flat string field `"key": "value"` from JSON config.
fn json_str_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)? + needle.len();
    let after = &json[start..];
    let colon = after.find(':')?;
    let rest = &after[colon + 1..];
    let q1 = rest.find('"')? + 1;
    let q2 = rest[q1..].find('"')? + q1;
    Some(rest[q1..q2].into())
}

/// Resolve the website id to report for `host`.
///
/// Two config shapes are supported, checked in order:
/// 1. A flat `"websiteId"` field — set per-route by Sōzune from a
///    `plugins.umami.websiteId=<id>` label, so a single deployment carries its
///    own id directly. This is the preferred shape on Kemeter.
/// 2. A `"websites": { "<host>": "<id>" }` map — the original global config,
///    looked up by request host. Kept for backward compatibility with a
///    centrally-configured plugin instance.
fn website_id_for(json: &str, host: &str) -> Option<String> {
    if let Some(id) = json_str_field(json, "websiteId") {
        return Some(id);
    }
    let ws_start = json.find("\"websites\"")?;
    let obj_start = json[ws_start..].find('{')? + ws_start;
    let obj_end = json[obj_start..].find('}')? + obj_start;
    let obj = &json[obj_start..=obj_end];
    json_str_field(obj, host)
}

/// JSON-escape a string value (quotes and backslashes).
fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn put(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

/// Only report requests that look like content (not assets), mirroring the
/// reference plugin's default extension set.
fn is_content_path(path: &str) -> bool {
    let last_seg = path.split('?').next().unwrap_or(path);
    let ext = match last_seg.rsplit_once('.') {
        Some((_, e)) if !e.contains('/') => e,
        _ => return true, // no extension → treated as content
    };
    matches!(
        ext,
        "htm" | "html" | "xhtml" | "php" | "md" | "rss" | "rtf" | "txt" | "xml" | "pdf"
    )
}

/// True iff `s` has the canonical UUID shape `8-4-4-4-12` hex digits. Umami
/// rejects a `website` that isn't a UUID with a 400, so we gate on this before
/// emitting rather than sending a beacon that can only fail. Case-insensitive;
/// no version/variant checks (Umami itself only parses the shape).
fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if c != b'-' {
                    return false;
                }
            }
            _ => {
                if !c.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn handle_request() -> i64 {
    let cfg = read_via(2048, |p, l| unsafe { get_config(p, l) });
    let umami_host = match json_str_field(&cfg, "umami_host") {
        Some(h) => h,
        None => return 1, // misconfigured → don't track, allow
    };

    let host = request_header("host");
    let website = match website_id_for(&cfg, &host) {
        Some(id) => id,
        None => return 1, // host not configured for tracking → allow
    };

    // Umami validates `website` as a UUID and answers 400 otherwise. A missing,
    // empty, or malformed id would make every beacon a guaranteed rejection, so
    // skip emitting rather than spamming the collector with bad requests.
    if !is_uuid(&website) {
        return 1; // misconfigured website id → don't track, allow
    }

    let uri = read_via(2048, |p, l| unsafe { get_uri(p, l) });
    if !is_content_path(&uri) {
        return 1; // asset, not a pageview
    }

    let referrer = request_header("referer");
    let user_agent = request_header("user-agent");
    let language = request_header("accept-language");

    let payload = format!(
        concat!(
            "{{\"type\":\"event\",\"payload\":{{",
            "\"website\":\"{}\",\"hostname\":\"{}\",\"url\":\"{}\"",
            ",\"referrer\":\"{}\",\"language\":\"{}\"}}}}"
        ),
        esc(&website),
        esc(&host),
        esc(&uri),
        esc(&referrer),
        esc(&language),
    );

    let url = {
        let sep = if umami_host.ends_with('/') { "" } else { "/" };
        format!("{umami_host}{sep}api/send")
    };

    // Umami needs a User-Agent (or it drops the event) and Content-Type JSON.
    let ua = if user_agent.is_empty() {
        "sozune-umami".to_string()
    } else {
        user_agent
    };

    let mut req = Vec::new();
    put(&mut req, b"POST");
    put(&mut req, url.as_bytes());
    req.extend_from_slice(&2u32.to_le_bytes()); // header count
    put(&mut req, b"Content-Type");
    put(&mut req, b"application/json");
    put(&mut req, b"User-Agent");
    put(&mut req, ua.as_bytes());
    put(&mut req, payload.as_bytes());

    unsafe {
        http_send(req.as_ptr() as i32, req.len() as i32);
    }
    1 // always continue (fire-and-forget)
}

#[unsafe(no_mangle)]
pub extern "C" fn handle_response(_req_ctx: i32, _is_error: i32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_validation() {
        // Real ids used in production are accepted (any case).
        assert!(is_uuid("59745765-c13d-4c1a-8de1-c79eeed1e62f"));
        assert!(is_uuid("59745765-C13D-4C1A-8DE1-C79EEED1E62F"));
        // Rejected: empty, too short/long, wrong dash positions, non-hex.
        assert!(!is_uuid(""));
        assert!(!is_uuid("not-a-uuid"));
        assert!(!is_uuid("59745765c13d4c1a8de1c79eeed1e62f")); // no dashes
        assert!(!is_uuid("59745765-c13d-4c1a-8de1-c79eeed1e62")); // 35 chars
        assert!(!is_uuid("59745765-c13d-4c1a-8de1-c79eeed1e62ff")); // 37 chars
        assert!(!is_uuid("g9745765-c13d-4c1a-8de1-c79eeed1e62f")); // non-hex
        assert!(!is_uuid("59745765xc13d-4c1a-8de1-c79eeed1e62f")); // dash slot
    }

    #[test]
    fn extracts_website_id_from_map() {
        let cfg =
            r#"{"umami_host":"http://u:3000","websites":{"a.example":"id-a","b.example":"id-b"}}"#;
        assert_eq!(website_id_for(cfg, "a.example").as_deref(), Some("id-a"));
        assert_eq!(website_id_for(cfg, "b.example").as_deref(), Some("id-b"));
        assert_eq!(website_id_for(cfg, "unknown.example"), None);
    }

    #[test]
    fn flat_website_id_is_used_regardless_of_host() {
        // Per-route config: a single `websiteId` applies to every host the
        // route serves.
        let cfg = r#"{"umami_host":"http://u:3000","websiteId":"id-flat"}"#;
        assert_eq!(
            website_id_for(cfg, "any.example").as_deref(),
            Some("id-flat")
        );
    }

    #[test]
    fn flat_website_id_wins_over_map() {
        let cfg = r#"{"websiteId":"id-flat","websites":{"a.example":"id-a"}}"#;
        assert_eq!(website_id_for(cfg, "a.example").as_deref(), Some("id-flat"));
    }

    #[test]
    fn parses_umami_host() {
        let cfg = r#"{"umami_host":"http://umami:3000","websites":{}}"#;
        assert_eq!(
            json_str_field(cfg, "umami_host").as_deref(),
            Some("http://umami:3000")
        );
    }

    #[test]
    fn content_paths_vs_assets() {
        assert!(is_content_path("/"));
        assert!(is_content_path("/about"));
        assert!(is_content_path("/index.html"));
        assert!(is_content_path("/page.php?x=1"));
        assert!(!is_content_path("/style.css"));
        assert!(!is_content_path("/app.js"));
        assert!(!is_content_path("/logo.png"));
    }

    #[test]
    fn escapes_quotes() {
        assert_eq!(esc("a\"b\\c"), "a\\\"b\\\\c");
    }
}
