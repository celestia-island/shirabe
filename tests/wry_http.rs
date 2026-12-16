//! End-to-end through shirabe's own debug HTTP API with SHIRABE_BACKEND=wry.
//! Needs a display (Xvfb), so it is ignored by default:
//!
//!   xvfb-run -a cargo test --offline --features wry-backend --test wry_http -- --ignored
//!
//! This is the surface a real consumer (the MCP server, an evernight node,
//! a person with curl) uses, so it is the one that has to hold.

#![cfg(feature = "wry-backend")]

use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// A loopback port nothing is listening on right now, chosen once for this
/// binary. A fixed port made two test binaries collide whenever both ran,  comment-gate-ok: about this harness's port choice, not the engine
/// and any leftover server on it turned the verdict into a coin toss.
fn port() -> u16 {
    static PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    *PORT.get_or_init(|| {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    })
}
/// Point this test binary at a lease file of its own, so the counts it
/// asserts are this process's and not those of whatever other shirabe is
/// running on the machine (a concurrent reviewer's browser once turned 2/2
/// into 0/2). Must run before the first server starts in this process.
fn isolate_lease() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let path =
            std::env::temp_dir().join(format!("shirabe-tabs.{}.lease.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // SAFETY: set once, before any server in this process reads it.
        unsafe { std::env::set_var("SHIRABE_LEASE_FILE", path) };
    });
}

/// One call, retried while the browser is still starting. The engine answers
/// that within its boot wait rather than stalling for the boot, and on a
/// loaded host the boot outlasts the wait (measured: over 20 s under a load  comment-gate-ok: about the engine's boot outlasting this helper's wait loop, not the engine
/// of 50) — a caller that can wait simply asks again.
async fn post(path: &str, body: Value) -> Value {
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        let reply = post_once(path, body.clone()).await;
        let told = reply["error"]
            .as_str()
            .unwrap_or("")
            .contains("still starting");
        if !told || Instant::now() >= deadline {
            return reply;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn post_once(path: &str, body: Value) -> Value {
    let url = format!("http://127.0.0.1:{}{path}", port());
    let raw = reqwest::Client::new()
        .post(&url)
        .timeout(Duration::from_secs(90))
        .json(&body)
        .send()
        .await
        .unwrap_or_else(|e| panic!("POST {path}: {e}"));
    raw.json()
        .await
        .unwrap_or_else(|e| panic!("POST {path} body: {e}"))
}

async fn get(path: &str) -> Value {
    let url = format!("http://127.0.0.1:{}{path}", port());
    reqwest::Client::new()
        .get(&url)
        .timeout(Duration::from_secs(90))
        .send()
        .await
        .unwrap_or_else(|e| panic!("GET {path}: {e}"))
        .json()
        .await
        .unwrap_or_else(|e| panic!("GET {path} body: {e}"))
}

fn png_size(data: &str) -> (u32, u32) {
    use base64::Engine as _;
    let png = base64::engine::general_purpose::STANDARD
        .decode(data)
        .expect("base64");
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "not a PNG");
    (
        u32::from_be_bytes([png[16], png[17], png[18], png[19]]),
        u32::from_be_bytes([png[20], png[21], png[22], png[23]]),
    )
}

/// The form page every step below drives.
const FORM: &str = "data:text/html,<title>via-http</title><input id=q><button id=b onclick=\"document.getElementById('out').textContent='clicked:'+document.getElementById('q').value\">go</button><p id=out></p>";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn debug_api_drives_a_real_webview() {
    isolate_lease();
    // shirabe builds reqwest with rustls-no-provider (see src/main.rs), so the
    // test client has to install a provider exactly like the binary does.
    let _ = rustls::crypto::ring::default_provider().install_default();

    tokio::spawn(async {
        let cfg = shirabe::DebugServerConfig {
            base_url: "about:blank".to_string(),
            dev_port: 0,
            dist_dir: "(test)".to_string(),
            package_name: "shirabe".to_string(),
            proxy: None,
        };
        let _ = shirabe::start_debug_server(cfg, port()).await;
    });

    // The HTTP face binds before the webview exists, but WebKitGTK spawns
    // its processes first, which took up to 31 s on a loaded host.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        // Connection refused is the normal state while the webview is still
        // coming up, so the poll must swallow it rather than panic.
        if let Ok(reply) = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{}/health", port()))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            && let Ok(reply) = reply.json::<Value>().await
            && reply.get("ok").and_then(Value::as_bool) == Some(true)
        {
            break;
        }
        assert!(Instant::now() < deadline, "the debug API never came up");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // /info must name the backend that is actually running.
    let info = get("/info").await;
    assert_eq!(
        info["data"]["browser_engine"],
        json!("wry"),
        "the info face must report the backend in use: {info}"
    );

    // Navigate, then read the page back three different ways.
    let nav = post("/navigate", json!({ "url": FORM })).await;
    assert_eq!(nav["ok"], json!(true), "{nav}");
    assert_eq!(nav["data"]["title"], json!("via-http"), "{nav}");

    let eval = post(
        "/evaluate",
        json!({ "expression": "(() => JSON.stringify(6 * 7))()" }),
    )
    .await;
    assert_eq!(eval["data"]["result"], json!("42"), "{eval}");
    // A value that is a function is not JSON-serializable: the webkit channel
    // dropped it without an error and the caller waited out the full eval
    // timeout. A function is no value a caller can use, so the answer is null
    // (CDP answers a remote object for it) — and promptly. MUT:eval-function --
    // post the raw value again and this hangs out its timeout.
    let fun = post("/evaluate", json!({ "expression": "() => 2 + 2" })).await;
    assert_eq!(fun["ok"], json!(true), "{fun}");
    assert_eq!(fun["data"]["result"], json!(null), "{fun}");

    // A cyclic object and a BigInt are not JSON either: they come back as
    // null, not as an error naming JSON. MUT:eval-null -- drop the
    // JSON round-trip and these answer an error instead.
    let cyc = post(
        "/evaluate",
        json!({ "expression": "(() => { const o = {}; o.self = o; return o; })()" }),
    )
    .await;
    assert_eq!(cyc["ok"], json!(true), "{cyc}");
    assert_eq!(cyc["data"]["result"], json!(null), "{cyc}");
    let big = post("/evaluate", json!({ "expression": "1n" })).await;
    assert_eq!(big["ok"], json!(true), "{big}");
    assert_eq!(big["data"]["result"], json!(null), "{big}");

    let dom = get("/dom?selector=%23q").await;
    assert_eq!(dom["ok"], json!(true), "{dom}");
    assert_eq!(dom["data"]["tag"], json!("input"), "{dom}");

    // A selector that is not on the page must say so, not fail obscurely.
    let missing = get("/dom?selector=%23nope").await;
    assert_eq!(missing["ok"], json!(false), "{missing}");

    // Drive the form through page script (the wry backend has no trusted
    // input; evaluate is the supported way to act).
    let acted = post(
        "/evaluate",
        json!({ "expression": "(() => { const q = document.querySelector('#q'); q.value = 'hello'; q.dispatchEvent(new Event('input', { bubbles: true })); document.querySelector('#b').click(); return document.querySelector('#out').textContent; })()" }),
    )
    .await;
    assert_eq!(acted["data"]["result"], json!("clicked:hello"), "{acted}");

    // Screenshot at the default viewport, then after an explicit resize.
    let shot = post("/screenshot", json!({})).await;
    let size = png_size(shot["data"]["data"].as_str().expect("png data"));
    assert_eq!(size, (1280, 720), "default viewport capture: {shot}");

    assert_eq!(
        post("/resize", json!({ "width": 800, "height": 600 })).await["ok"],
        json!(true)
    );
    let shot = post("/screenshot", json!({})).await;
    let size = png_size(shot["data"]["data"].as_str().expect("png data"));
    assert_eq!(size, (800, 600), "capture after /resize");

    // Input.* has no wry implementation; the API must say so by name.
    let click = post("/click", json!({ "selector": "#b" })).await;
    assert_eq!(click["ok"], json!(false), "{click}");
}
