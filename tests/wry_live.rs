//! Live checks for the wry backend: they need a display (Xvfb) and a built
//! webview stack, so they are ignored by default and run explicitly:
//!
//!   xvfb-run -a cargo test --offline --features wry-backend --test wry_live -- --ignored
//!
//! Each test asserts on what the page actually did, never on "the call
//! returned".

#![cfg(feature = "wry-backend")]

use serde_json::json;
use shirabe::wry_backend::{WryDriver, WryOptions};

fn driver() -> WryDriver {
    WryDriver::new(WryOptions {
        viewport: Some((800, 600)),
        ..Default::default()
    })
    .expect("the wry driver must come up under a display")
}

/// The whole point of the backend: a script's awaited value comes back.
#[test]
#[ignore = "needs a display; run with xvfb-run"]
fn evaluate_returns_awaited_values_and_reports_errors() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let driver = driver();
        let value = driver
            .command("Runtime.evaluate", json!({ "expression": "return 6 * 7" }))
            .await
            .expect("evaluate");
        assert_eq!(
            value,
            json!(42),
            "an awaited value must come back, got {value}"
        );

        let value = driver
            .command(
                "Runtime.evaluate",
                json!({ "expression": "await new Promise(r => setTimeout(r, 30)); return 'late'" }),
            )
            .await
            .expect("async evaluate");
        assert_eq!(value, json!("late"));

        let failure = driver
            .command(
                "Runtime.evaluate",
                json!({ "expression": "throw new Error('boom')" }),
            )
            .await;
        let message = failure.expect_err("a throw must surface as an error");
        assert!(message.contains("boom"), "{message}");
    });
}

/// Navigation + DOM round trip + PNG capture at the requested viewport.
#[test]
#[ignore = "needs a display; run with xvfb-run"]
fn navigate_type_click_and_screenshot_round_trip() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let driver = driver();
        let page = "data:text/html,<title>live</title><input id=q><button id=b onclick=\"document.getElementById('out').textContent='clicked:'+document.getElementById('q').value\">go</button><p id=out></p>";
        driver
            .command("Page.navigate", json!({ "url": page }))
            .await
            .expect("navigate");

        let title = driver
            .command("Runtime.evaluate", json!({ "expression": "return document.title" }))
            .await
            .expect("title");
        assert_eq!(title, json!("live"));

        let out = driver
            .command(
                "Runtime.evaluate",
                json!({ "expression": "const q=document.querySelector('#q'); q.value='hello'; q.dispatchEvent(new Event('input',{bubbles:true})); document.querySelector('#b').click(); return document.querySelector('#out').textContent;" }),
            )
            .await
            .expect("drive the form");
        assert_eq!(out, json!("clicked:hello"));

        let shot = driver
            .command("Page.captureScreenshot", json!({}))
            .await
            .expect("screenshot");
        let data = shot.get("data").and_then(|v| v.as_str()).expect("data");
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
#[test]
#[ignore = "needs a display; run with xvfb-run"]
fn unimplemented_methods_name_themselves() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let driver = driver();
        for method in ["Input.dispatchMouseEvent", "Accessibility.getFullAXTree"] {
            let failure = driver
                .command(method, json!({}))
                .await
                .expect_err("must be refused");
            assert!(failure.contains(method), "{failure}");
            assert!(failure.contains("does not implement"), "{failure}");
        }
    });
}
