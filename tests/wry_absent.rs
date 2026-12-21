//! On a build without the wry-backend feature, asking for the wry backend is
//! refused by name. It used to fall through and spawn a Chromium, which is
//! the one outcome a caller who asked for wry must never get. This binary  comment-gate-ok: crate doc of a test binary, no code to mutate
//! has nothing to assert when the feature is on, and is then empty.
#![cfg(not(feature = "wry-backend"))]

use serde_json::{Value, json};
use std::{
    io::{BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};

/// A loopback port nothing is listening on right now.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One request, hand-rolled: this binary needs no HTTP client (and so no
/// TLS provider) to read a refusal.
fn request(port: u16, method: &str, path: &str, body: &str) -> Option<(u16, Value)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let text = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    stream.write_all(text.as_bytes()).ok()?;
    let mut response = String::new();
    BufReader::new(stream).read_to_string(&mut response).ok()?;
    let status = response.split_whitespace().nth(1)?.parse().ok()?;
    let payload = response
        .split_once("\r\n\r\n")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    Some((status, serde_json::from_str(payload).unwrap_or(Value::Null)))
}

/// Point this binary at a lease file of its own, so the refusal it asserts
/// is this process's to give and not a cap another shirabe has filled.
fn isolate_lease() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let path =
            std::env::temp_dir().join(format!("shirabe-tabs.{}.lease.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // SAFETY: set once, before the server starts; this is the only test
        // in the binary.
        unsafe { std::env::set_var("SHIRABE_LEASE_FILE", path) };
    });
}

/// An environment variable set for the duration of a scope.
struct Env(&'static str, Option<std::ffi::OsString>);

impl Env {
    fn set(name: &'static str, value: &str) -> Self {
        let restore = std::env::var_os(name);
        // SAFETY: set before the server starts; this is the only test in the
        // binary, so nothing else reads the variable meanwhile.
        unsafe { std::env::set_var(name, value) };
        Self(name, restore)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // SAFETY: see set.
        unsafe {
            match &self.1 {
                Some(value) => std::env::set_var(self.0, value),
                None => std::env::remove_var(self.0),
            }
        }
    }
}

/// MUT:no-fallback -- delete the refusal branch in spawn_browser so that a
/// wry request falls through to the Chromium path: /info then reports a
/// Chromium-family label or a "Chrome not found" error instead of naming the
/// missing feature.
#[tokio::test(flavor = "multi_thread")]
async fn asking_for_wry_without_the_feature_is_refused_by_name() {
    // A lease file of this process's own: the refusal must be the missing
    // feature, not a tab cap some other shirabe on the machine has filled
    // (a full host lease once answered "tab cap reached (3/3)" first).
    isolate_lease();
    let _backend = Env::set("SHIRABE_BACKEND", "wry");
    // So that a fall-through, if it ever came back, could not find a browser
    // either: the refusal must be the feature, not a missing binary.
    let _chrome = Env::set("CHROME_PATH", "/nonexistent");
    let _fetch = Env::set("SHIRABE_SKIP_BROWSER_FETCH", "1");
    let port = free_port();
    tokio::spawn(async move {
        let cfg = shirabe::DebugServerConfig {
            base_url: "about:blank".to_string(),
            dev_port: 0,
            dist_dir: "(test)".to_string(),
            package_name: "shirabe".to_string(),
            proxy: None,
            connect: None,
        };
        let _ = shirabe::start_debug_server(cfg, port).await;
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some((status, info)) = request(port, "GET", "/info", "") {
            assert_eq!(status, 200, "{info}");
            // The API binds before the browser boots, so the refusal is not
            // there yet on the first reads: wait for it.
            if info["data"]["browser_engine"] == json!("none") {
                assert_eq!(info["data"]["browser_connected"], json!(false), "{info}");
                let reason = info["data"]["browser_error"].as_str().unwrap_or("");
                assert!(
                    reason.contains("no wry-backend feature"),
                    "the refusal must name the missing feature: {reason}"
                );
                break;
            }
        }
        assert!(Instant::now() < deadline, "the refusal never reached /info");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // And a tool that needs the page is told the same thing, the way the API
    // reports every unavailable browser: 503 with the reason.
    let (status, answer) = request(
        port,
        "POST",
        "/evaluate",
        "{\"expression\":\"(() => 1)()\"}",
    )
    .expect("the API answers");
    assert_eq!(status, 503, "{answer}");
    assert!(
        answer["error"]
            .as_str()
            .unwrap_or("")
            .contains("no wry-backend feature"),
        "{answer}"
    );
    // And the console is "not captured" here too. The refusal asks which
    // backend was asked for; a label that read the request as "chromium"
    // when the feature was compiled out let /console answer 200 with an
    // empty list for a process that asked for wry — the same shape as on a
    // dead engine, one build flag away. MUT:console-no-feature -- map the
    // requested wry to "chromium" again and this reads a list.
    let (status, console) = request(port, "GET", "/console", "").expect("the API answers");
    assert_eq!(status, 200, "{console}");
    assert_eq!(console["ok"], json!(false), "{console}");
    let message = console["error"].as_str().unwrap_or("");
    assert!(
        message.contains("does not capture console output"),
        "a build without the feature must still say the console is not captured: {console}"
    );
}
