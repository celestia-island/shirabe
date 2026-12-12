//! Lifecycle of the wry backend as the debug API drives it: the tab lease
//! stays refreshed, and Browser.close really tears the webview down. Each of
//! these was a measured defect before it was a test. Needs a display (Xvfb),
//! so it is ignored by default:
//!
//!   xvfb-run -a cargo test --offline --features wry-backend --test wry_lifecycle -- --ignored --test-threads=1

#![cfg(feature = "wry-backend")]

use serde_json::{Value, json};
use std::time::{Duration, Instant};

async fn get(port: u16, path: &str) -> Value {
    let url = format!("http://127.0.0.1:{port}{path}");
    let reply = reqwest::Client::new()
        .get(&url)
        .timeout(Duration::from_secs(90))
        .send()
        .await
        .unwrap_or_else(|e| panic!("GET {path}: {e}"));
    reply
        .json()
        .await
        .unwrap_or_else(|e| panic!("GET {path} body: {e}"))
}

async fn post(port: u16, path: &str, body: Value) -> Value {
    let url = format!("http://127.0.0.1:{port}{path}");
    let reply = reqwest::Client::new()
        .post(&url)
        .timeout(Duration::from_secs(90))
        .json(&body)
        .send()
        .await
        .unwrap_or_else(|e| panic!("POST {path}: {e}"));
    reply
        .json()
        .await
        .unwrap_or_else(|e| panic!("POST {path} body: {e}"))
}

/// Start a debug server on `port` in a background task and wait for /health.
async fn serve(port: u16) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    tokio::spawn(async move {
        let cfg = shirabe::DebugServerConfig {
            base_url: "about:blank".to_string(),
            dev_port: 0,
            dist_dir: "(test)".to_string(),
            package_name: "shirabe".to_string(),
            proxy: None,
        };
        let _ = shirabe::start_debug_server(cfg, port).await;
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let probe = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/health"))
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        if probe.is_ok_and(|r| r.status().is_success()) {
            return;
        }
        assert!(Instant::now() < deadline, "the debug API never came up");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

const PORT: u16 = 3961;

/// Wait until the browser is connected, as /info reports it.
async fn wait_connected(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let info = get(port, "/info").await;
        if info["data"]["browser_connected"] == json!(true) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the browser never connected: {info}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The tab lease must stay refreshed for as long as the webview lives.
///
/// MUT:lease-heartbeat -- remove the refresh loop in spawn_wry and the lease
/// entry goes stale after 10 s; this reads tabs_used:0 with the webview up.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn tab_lease_stays_refreshed_while_the_webview_lives() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    serve(PORT).await;
    wait_connected(PORT).await;
    // Longer than the lease's 10 s staleness window.
    tokio::time::sleep(Duration::from_secs(13)).await;
    let info = get(PORT, "/info").await;
    assert_eq!(info["data"]["browser_connected"], json!(true), "{info}");
    assert_eq!(
        info["data"]["tabs_used"],
        json!(1),
        "a live webview must still hold its tab slot: {info}"
    );
    let eval = post(
        PORT,
        "/evaluate",
        json!({ "expression": "(() => 6 * 7)()" }),
    )
    .await;
    assert_eq!(eval["data"]["result"], json!(42), "{eval}");
}

/// Browser.close tears the webview down for real: the next browser is a
/// fresh one, not the same page handed back.
///
/// MUT:close-is-real -- make Browser.close a no-op again and the reloaded
/// browser still carries the marker the first one set.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn browser_close_really_tears_the_webview_down() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    serve(PORT + 1).await;
    wait_connected(PORT + 1).await;
    // Leave a mark in the live page's global scope: it survives everything
    // short of the webview being destroyed. (sessionStorage would be the
    // tidier marker but about:blank refuses it as insecure.)
    let set = post(PORT + 1, "/evaluate", json!({ "expression": "(() => { globalThis.__mark = 'alive'; return globalThis.__mark; })()" })).await;
    assert_eq!(set["data"]["result"], json!("alive"), "{set}");
    let closed = post(PORT + 1, "/browser/close", json!({})).await;
    assert_eq!(closed["ok"], json!(true), "{closed}");
    // The rebuild is lazy by design: no request, no browser. So the next
    // tool call is what brings a fresh one up through ensure_browser, and it
    // must succeed rather than answer "channel closed".
    let read = post(
        PORT + 1,
        "/evaluate",
        json!({ "expression": "(() => typeof globalThis.__mark === 'undefined' ? null : globalThis.__mark)()" }),
    )
    .await;
    assert_eq!(
        read["data"]["result"],
        json!(null),
        "a fresh webview must not carry the old page's storage: {read}"
    );
}
