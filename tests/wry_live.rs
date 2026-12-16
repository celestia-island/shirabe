//! Live checks for the wry driver against a real webview. They need a
//! display (Xvfb), so they are ignored by default and run explicitly:
//!
//!   xvfb-run -a cargo test --offline --features wry-backend --test wry_live -- --ignored
//!
//! Each test asserts on what the page actually did, never on "the call  comment-gate-ok: crate doc of a test binary, no code to mutate
//! returned". `evaluate` here is the bare-value method; the CDP envelope
//! that `command("Runtime.evaluate")` wraps it in is exercised through the
//! debug HTTP API in `wry_http.rs`.

#![cfg(feature = "wry-backend")]

use shirabe::wry_backend::{WryDriver, WryOptions};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

// GTK initialises once per process, so every test shares one driver.
fn driver() -> &'static WryDriver {
    static DRIVER: OnceLock<WryDriver> = OnceLock::new();
    DRIVER.get_or_init(|| {
        WryDriver::new(WryOptions {
            viewport: Some((800, 600)),
            ..Default::default()
        })
        .expect("the wry driver must come up under a display")
    })
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// The whole point of the backend: a script's awaited value comes back,
/// and a throw surfaces as an error instead of a value.
///
/// MUT:expression-vs-body -- make the wrapper treat every script as a
/// function body and the IIFE half of this test goes red (it answers null).
#[test]
#[ignore = "needs a display; run with xvfb-run"]
fn evaluate_returns_awaited_values_and_reports_errors() {
    rt().block_on(async {
        let d = driver();
        assert_eq!(
            d.evaluate("return 6 * 7").await.unwrap(),
            serde_json::json!(42)
        );
        // shirabe's own page scripts are expressions, not bodies.
        assert_eq!(
            d.evaluate("(() => JSON.stringify({ w: 1 }))()")
                .await
                .unwrap(),
            serde_json::json!("{\"w\":1}")
        );
        let late = d
            .evaluate("await new Promise(r => setTimeout(r, 30)); return 'late'")
            .await
            .unwrap();
        assert_eq!(late, serde_json::json!("late"));
        let failure = d.evaluate("throw new Error('boom')").await;
        let message = failure.expect_err("a throw must surface as an error");
        assert!(message.contains("boom"), "{message}");
    });
}

const FORM: &str = "data:text/html,<title>live</title><input id=q><button id=b onclick=\"document.getElementById('out').textContent='clicked:'+document.getElementById('q').value\">go</button><p id=out></p>";

/// Navigation + a DOM round trip + PNG capture at the requested viewport.
#[test]
#[ignore = "needs a display; run with xvfb-run"]
fn navigate_type_click_and_screenshot_round_trip() {
    rt().block_on(async {
        let d = driver();
        d.command("Page.navigate", serde_json::json!({ "url": FORM }))
            .await
            .expect("navigate");
        assert_eq!(
            d.evaluate("document.title").await.unwrap(),
            serde_json::json!("live")
        );
        let out = d
            .evaluate(
                "(() => { const q=document.querySelector('#q'); q.value='hello'; q.dispatchEvent(new Event('input',{bubbles:true})); document.querySelector('#b').click(); return document.querySelector('#out').textContent; })()",
            )
            .await
            .expect("drive the form");
        assert_eq!(out, serde_json::json!("clicked:hello"));

        let shot = d
            .command("Page.captureScreenshot", serde_json::json!({}))
            .await
            .expect("screenshot");
        let data = shot["data"].as_str().expect("data");
        use base64::Engine as _;
        let png = base64::engine::general_purpose::STANDARD
            .decode(data)
            .expect("base64");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "not a PNG");
        let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        assert_eq!(
            (width, height),
            (800, 600),
            "the capture must match the requested viewport"
        );
    });
}

/// The facade refuses what it does not implement, by name.
/// MUT:clip-refused — the one below pins the one such refusal this file
/// drives; the rest are the unimplemented-method test's own.
#[test]
#[ignore = "needs a display; run with xvfb-run"]
fn unimplemented_methods_name_themselves() {
    rt().block_on(async {
        let d = driver();
        for method in ["Input.dispatchMouseEvent", "Accessibility.getFullAXTree"] {
            let failure = d
                .command(method, serde_json::json!({}))
                .await
                .expect_err("must be refused");
            assert!(failure.contains(method), "{failure}");
            assert!(failure.contains("does not implement"), "{failure}");
        }
        // A capture with a clip or a full-page request is refused rather
        // than answered with the viewport as if it were the region asked
        // for; the plain capture is served. MUT:clip-refused -- honour the
        // parameters with a viewport image and the first assertion fails.
        for params in [
            serde_json::json!({ "clip": { "x": 0.0, "y": 0.0, "width": 10.0, "height": 10.0, "scale": 1.0 } }),
            serde_json::json!({ "captureBeyondViewport": true }),
        ] {
            let failure = d
                .command("Page.captureScreenshot", params)
                .await
                .expect_err("a clipped or full-page capture must be refused");
            assert!(
                failure.contains("Page.captureScreenshot."),
                "the refusal must name the parameter: {failure}"
            );
        }
        d.command("Page.captureScreenshot", serde_json::json!({}))
            .await
            .expect("the plain viewport capture is served");
    });
}

/// Building the webview must not freeze the async runtime it is started from.
///
/// `WryDriver::new` blocks for as long as the build takes. Called on a runtime
/// thread, that froze the tab-lease watchdog spawned just before it: first
/// polled when the build ended, thirty seconds later, the lease long stale.
/// `start` runs the build on the blocking pool instead. This runs on a
/// single-threaded runtime — the case where a blocked thread is a blocked
/// runtime — with a heartbeat ticking every 50 ms, and counts the ticks that
/// land while the build is under way.
///
/// MUT:runtime-freeze -- call `WryDriver::new` from the async context again
/// and the heartbeat cannot tick: next to none land during the build.
#[tokio::test(flavor = "current_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn wry_build_does_not_freeze_the_runtime() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A real build: tear the process-wide webview down first.
    let _ = driver()
        .command("Browser.close", serde_json::json!({}))
        .await;
    let ticks = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ticks);
    let heartbeat = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    let began = Instant::now();
    // Bounded: a build that never comes back must fail this test, not hang  comment-gate-ok: about this test's own time bound, not the engine
    // the suite. One did — start() re-took a lock it already held — and
    // nothing said so for ten minutes.
    let driver = tokio::time::timeout(
        Duration::from_secs(180),
        WryDriver::start(WryOptions {
            viewport: Some((1280, 720)),
            profile_dir: None,
            user_agent: None,
            url: None,
        }),
    )
    .await
    .unwrap_or_else(|_| {
        // Not expect(): the blocking thread is stuck, and the test runtime
        // waits forever for it on drop — a panicking test hung the binary
        // just the same (measured: five minutes, no output). Leave, loudly,  comment-gate-ok: about this harness's exit path, not the engine
        // with a failing status.
        // Written to stderr as a file, not with eprintln!: libtest captures
        // that, and leaving with an exit status skips its reporter — a
        // reviewer re-cut the deadlock and got rc=101 with no word about why.
        let _ = std::fs::write(
            "/dev/stderr",
            "the build never came back inside the bound: a thread is stuck in it\n",
        );
        std::process::exit(101)
    })
    .expect("the webview comes up");
    let elapsed = began.elapsed();
    heartbeat.abort();
    let ticks = ticks.load(Ordering::SeqCst);
    // A tick is 50 ms: a build that finishes in under ten ticks is not
    // frozen, it is just fast (a fast-boot run redded this on a correct
    // engine when the webview came up in a fraction of a second). What
    // is refused is a slow build during which the tick never fired.
    // MUT:runtime-freeze, above, is the pin.
    assert!(
        ticks >= 10 || elapsed < std::time::Duration::from_millis(500),
        "the runtime was frozen for {elapsed:?}: {ticks} heartbeat ticks"
    );
    assert!(
        driver
            .command(
                "Runtime.evaluate",
                serde_json::json!({ "expression": "(() => 1)()" })
            )
            .await
            .is_ok()
    );
}
