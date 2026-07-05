//! Loads the compiled Umami guest into the http-wasm host with a recording
//! sink, and checks it fires a well-formed `/api/send` beacon for a tracked
//! host (and stays silent for an untracked one or an asset).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use http_wasm_host::{FetchRequest, HeaderKind, Host, Limits, Next, Plugin, SendOutcome, Sink};

fn guest_wasm() -> &'static [u8] {
    static WASM: OnceLock<Vec<u8>> = OnceLock::new();
    WASM.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let status = Command::new("cargo")
            .args(["build", "--release", "--target", "wasm32-unknown-unknown"])
            .current_dir(&dir)
            .status()
            .expect("cargo build for guest");
        assert!(status.success());
        std::fs::read(dir.join("target/wasm32-unknown-unknown/release/sozune_umami.wasm"))
            .expect("read guest wasm")
    })
}

#[derive(Default)]
struct RecordingSink {
    sent: Mutex<Vec<FetchRequest>>,
}

impl Sink for RecordingSink {
    fn send(&self, request: FetchRequest) -> SendOutcome {
        self.sent.lock().unwrap().push(request);
        SendOutcome::Queued
    }
}

struct TestHost {
    uri: String,
    req_headers: HashMap<String, Vec<String>>,
    config: Vec<u8>,
}

const DEFAULT_CONFIG: &[u8] =
    br#"{"umami_host":"http://umami:3000","websites":{"app.example.com":"11111111-2222-4333-8444-555555555555"}}"#;

impl TestHost {
    fn new(host: &str, uri: &str) -> Self {
        Self::with_config(host, uri, DEFAULT_CONFIG.to_vec())
    }

    fn with_config(host: &str, uri: &str, config: Vec<u8>) -> Self {
        let mut h = HashMap::new();
        h.insert("host".to_string(), vec![host.to_string()]);
        h.insert("user-agent".to_string(), vec!["test-agent".to_string()]);
        TestHost {
            uri: uri.to_string(),
            req_headers: h,
            config,
        }
    }
}

impl Host for TestHost {
    fn method(&self) -> String {
        "GET".into()
    }
    fn set_method(&mut self, _: &str) {}
    fn uri(&self) -> String {
        self.uri.clone()
    }
    fn set_uri(&mut self, _: &str) {}
    fn protocol_version(&self) -> String {
        "HTTP/1.1".into()
    }
    fn source_addr(&self) -> String {
        "203.0.113.1:4444".into()
    }
    fn status_code(&self) -> u32 {
        200
    }
    fn set_status_code(&mut self, _: u32) {}
    fn header_names(&self, _: HeaderKind) -> Vec<String> {
        self.req_headers.keys().cloned().collect()
    }
    fn header_values(&self, kind: HeaderKind, name: &str) -> Vec<String> {
        if matches!(kind, HeaderKind::Request) {
            self.req_headers
                .get(&name.to_ascii_lowercase())
                .cloned()
                .unwrap_or_default()
        } else {
            vec![]
        }
    }
    fn set_header_value(&mut self, _: HeaderKind, _: &str, _: &str) {}
    fn add_header_value(&mut self, _: HeaderKind, _: &str, _: &str) {}
    fn remove_header(&mut self, _: HeaderKind, _: &str) {}
    fn read_body(&mut self, _: HeaderKind, _: usize) -> Vec<u8> {
        vec![]
    }
    fn write_body(&mut self, _: HeaderKind, _: &[u8]) {}
    fn config(&self) -> Vec<u8> {
        self.config.clone()
    }
}

fn run(host: &str, uri: &str) -> Vec<FetchRequest> {
    run_host(TestHost::new(host, uri))
}

fn run_host(mut h: TestHost) -> Vec<FetchRequest> {
    let sink = std::sync::Arc::new(RecordingSink::default());
    let plugin = Plugin::from_bytes(guest_wasm(), Limits::default())
        .unwrap()
        .with_sink(sink.clone());
    let next = plugin.handle_request(&mut h).unwrap();
    assert_eq!(next, Next::Continue(0)); // analytics never blocks
    let v = sink.sent.lock().unwrap().clone();
    v
}

#[test]
fn tracked_host_fires_pageview() {
    let sent = run("app.example.com", "/pricing");
    assert_eq!(sent.len(), 1);
    let beacon = &sent[0];
    assert_eq!(beacon.method, "POST");
    assert_eq!(beacon.url, "http://umami:3000/api/send");
    // headers Umami needs
    assert!(beacon
        .headers
        .iter()
        .any(|(n, v)| n == "Content-Type" && v == "application/json"));
    assert!(beacon.headers.iter().any(|(n, _)| n == "User-Agent"));
    // payload carries the website id, host and url
    let body = String::from_utf8_lossy(&beacon.body);
    assert!(body.contains("\"website\":\"11111111-2222-4333-8444-555555555555\""));
    assert!(body.contains("\"hostname\":\"app.example.com\""));
    assert!(body.contains("\"url\":\"/pricing\""));
}

#[test]
fn untracked_host_is_silent() {
    assert!(run("other.example.com", "/").is_empty());
}

#[test]
fn asset_request_is_silent() {
    assert!(run("app.example.com", "/static/app.js").is_empty());
}

#[test]
fn non_uuid_website_id_is_silent() {
    // A configured but non-UUID website id would make Umami answer 400 on every
    // beacon. The plugin must stay silent instead of spamming rejected events.
    let cfg =
        br#"{"umami_host":"http://umami:3000","websites":{"app.example.com":"web-123"}}"#.to_vec();
    let sent = run_host(TestHost::with_config("app.example.com", "/pricing", cfg));
    assert!(sent.is_empty());
}
