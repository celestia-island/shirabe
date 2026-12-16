//! Lifecycle of the wry backend as the debug API drives it: the tab lease
//! stays refreshed, teardowns hand back a working browser, an idle browser is
//! rebuilt by the next call, and calls during boot share one browser. Each of
//! these was a measured defect before it was a test. Needs a display (Xvfb),  comment-gate-ok: crate doc of a test binary, no code to mutate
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

/// One call, retried while the browser is still starting. The engine answers
/// that within its boot wait instead of stalling for the boot, and on a loaded
/// host the boot outlasts the wait (measured: 15-125 s under a load of 50); a  comment-gate-ok: about this helper's retry; MUT:retry-any-error is its pin
/// caller that can wait simply asks again. The tests about the first answer
/// use post_once.
/// How long the retrying post keeps asking a browser that is still starting.
/// A boot is 13-31 s on this host and the engine's own wait is 20 s, so this
/// allows one boot and a little more — not the five minutes it was, under
/// which an engine that answered "still starting" forever was asked through
/// ten boots before any assertion ran (a reviewer's measurement).
fn retry_budget() -> Duration {
    retry_budget_from(std::env::var("SHIRABE_TEST_RETRY_SECS").ok().as_deref())
}

/// The budget from the variable's value; anything unreadable is the default.
/// MUT:retry-budget -- change the default or ignore the variable, and the
/// unit test below fails (a reviewer found neither pinned: 90 → 300 and an
/// ignored variable both left every test green).
fn retry_budget_from(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(90))
}

/// A server that answers each connection with the next canned response and
/// says nothing after the list is used up.
fn canned(responses: Vec<(u16, &'static str)>) -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for (status, body) in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let head = match status {
                200 => "HTTP/1.1 200 OK\r\n",
                503 => "HTTP/1.1 503 Service Unavailable\r\n",
                _ => "HTTP/1.1 400 Bad Request\r\n",
            };
            let _ = write!(
                stream,
                "{head}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    port
}

/// post_counted, on a server whose answers are known: it counts exactly the
/// times it was told the browser is still starting, and stops at the first
/// answer of any other kind — a served value, or a refusal that is not that.
/// MUT:retry-count -- never increment, or count every answer, and the numbers
/// are wrong. MUT:retry-any-error -- wait out a refusal of another kind and
/// the second half runs into its deadline instead of returning at once.
#[test]
fn post_counted_counts_the_tolds_and_stops_at_anything_else() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(async {
        const TOLD: &str = r#"{"ok":false,"error":"the browser is still starting (waited 20 s); call again shortly"}"#;
        const SERVED: &str = r#"{"ok":true,"data":{"result":42}}"#;
        const REFUSED: &str = r#"{"ok":false,"error":"tab cap reached (1/1): close other browsers, or pass override"}"#;
        let port = canned(vec![(503, TOLD), (503, TOLD), (503, TOLD), (200, SERVED)]);
        let (reply, told) = post_counted(port, "/evaluate", json!({})).await;
        assert_eq!(reply["data"]["result"], json!(42), "{reply}");
        assert_eq!(told, 3);
        let port = canned(vec![(400, REFUSED)]);
        let began = Instant::now();
        let (reply, told) = post_counted(port, "/evaluate", json!({})).await;
        assert_eq!(told, 0, "{reply}");
        assert!(
            reply["error"].as_str().unwrap_or("").starts_with("tab cap reached"),
            "{reply}"
        );
        assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    });
}

#[test]
fn the_retry_budget_reads_the_variable_and_defaults_to_ninety() {
    assert_eq!(retry_budget_from(None), Duration::from_secs(90));
    assert_eq!(
        retry_budget_from(Some("not a number")),
        Duration::from_secs(90)
    );
    assert_eq!(retry_budget_from(Some(" 3 ")), Duration::from_secs(3));
    assert_eq!(retry_budget_from(Some("0")), Duration::ZERO);
    // ...and the variable is what retry_budget() reads. The suite's other
    // unit tests do not read it, and nothing else runs while they do.
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: restored before any ignored test starts.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var("SHIRABE_TEST_RETRY_SECS", value),
                    None => std::env::remove_var("SHIRABE_TEST_RETRY_SECS"),
                }
            }
        }
    }
    let _restore = Restore(std::env::var_os("SHIRABE_TEST_RETRY_SECS"));
    // SAFETY: set for this test only; restored above.
    unsafe { std::env::set_var("SHIRABE_TEST_RETRY_SECS", "7") };
    assert_eq!(retry_budget(), Duration::from_secs(7));
}

/// post, with the number of times it was told the browser was still starting
/// on the way: a test that expects to be served bounds that number.
async fn post_counted(port: u16, path: &str, body: Value) -> (Value, usize) {
    let deadline = Instant::now() + retry_budget();
    let mut told = 0;
    loop {
        let reply = post_once(port, path, body.clone()).await;
        if !is_still_starting(&reply) {
            return (reply, told);
        }
        if Instant::now() >= deadline {
            return (reply, told);
        }
        told += 1;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn post(port: u16, path: &str, body: Value) -> Value {
    post_counted(port, path, body).await.0
}

async fn post_once(port: u16, path: &str, body: Value) -> Value {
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
    let deadline = Instant::now() + Duration::from_secs(300);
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

/// A loopback port nothing is listening on right now. A fixed port made two
/// test binaries collide whenever both ran, and any leftover server on it  comment-gate-ok: about this harness's port choice, not the engine
/// turned the suite's verdict into a coin toss.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Make sure no webview exists before a test starts. The wry driver is a
/// process-wide singleton: a webview left behind by an earlier test in this
/// binary is handed to the next spawn, which then has no boot phase at all —
/// and one of these tests is about that phase. (A reviewer noted that, run
/// after a test that ended with a live webview, it proved nothing.)
async fn teardown_webview() {
    let driver = shirabe::wry_backend::WryDriver::new(shirabe::wry_backend::WryOptions {
        viewport: Some((1280, 720)),
        profile_dir: None,
        user_agent: None,
        url: None,
    })
    .expect("the process-wide driver");
    let _ = driver.command("Browser.close", json!({})).await;
}

/// Whether an answer is the engine's "still starting" — the only answer the
/// retrying `post` waits out. Any other refusal is returned at once.
fn is_still_starting(reply: &Value) -> bool {
    reply["error"]
        .as_str()
        .unwrap_or("")
        .contains("still starting")
}

/// MUT:retry-any-error -- make `post` wait out every error, and a real
/// refusal is retried until its caller's deadline instead of failing the test
/// that made it (a reviewer did exactly that and all eight tests stayed green).
#[test]
fn only_still_starting_is_retried() {
    let told = json!({ "ok": false, "error": "the browser is still starting (waited 20 s); call again shortly" });
    let refused = json!({ "ok": false, "error": "tab cap reached (1/1): close other browsers, or pass override" });
    assert!(is_still_starting(&told));
    assert!(!is_still_starting(&refused));
    // ...and `post` asks this function, not the error field.
    // Up to this test: its own source spells the call too.
    let source = include_str!("wry_lifecycle.rs");
    let code = &source[..source.find("/// MUT:retry-any-error").expect("this test")];
    assert_eq!(code.matches("if !is_still_starting(&reply)").count(), 1);
}

/// Wait until the browser is connected, read from /engine: unlike wait_connected
/// this sends the browser nothing, so the idle clock is left as the engine
/// set it. The idle test needs that: through /info, the very poll that saw the
/// browser come up also reset the clock it was about to check, and a mutation
/// that deleted the engine's own reset survived.
async fn wait_up(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let engine = get(port, "/engine").await;
        if engine["data"]["connected"] == json!(true) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the browser never came up: {engine}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait until the browser is connected, as /info reports it.
async fn wait_connected(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(300);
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
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let port = free_port();
    serve(port).await;
    wait_connected(port).await;
    // Longer than the lease's 10 s staleness window.
    tokio::time::sleep(Duration::from_secs(13)).await;
    let info = get(port, "/info").await;
    assert_eq!(info["data"]["browser_connected"], json!(true), "{info}");
    assert_eq!(
        info["data"]["tabs_used"],
        json!(1),
        "a live webview must still hold its tab slot: {info}"
    );
    let eval = post(
        port,
        "/evaluate",
        json!({ "expression": "(() => 6 * 7)()" }),
    )
    .await;
    assert_eq!(eval["data"]["result"], json!(42), "{eval}");
}

/// Every teardown hands the next call a working, fresh browser: /browser/close
/// (lazy rebuild) and /browser/restart (eager) alike, with no pause in between. A
/// restart that reported `started: true` and left no webview was measured
/// before the teardown was made to finish before shutdown returns.
/// MUT:close-race and MUT:close-is-real, below, are what hold it now.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn close_and_restart_both_hand_back_a_working_browser() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let port = free_port();
    serve(port).await;
    wait_connected(port).await;
    // Four rounds with no pause between a teardown and the next call,
    // alternating the two teardowns. Each round leaves a mark in the live
    // page's global scope (it survives everything short of the webview being
    // destroyed), tears the browser down, and at once evaluates again: the
    // rebuild is lazy after a close and eager after a restart, and either
    // way that call must land on a page that does not carry the old mark.
    //
    // MUT:close-race -- let shutdown() return before the dispatch loop has
    // exited, or let the teardown reset the build flag after a delay rather
    // than inside the job that destroys the webview, and a round fails with
    // "no script reply within 25000 ms" (restart fails every time).
    //
    // MUT:close-is-real -- make Browser.close a no-op again (leave the webview
    // in place) and the old page's mark is still readable after the teardown.
    for round in 1..=4 {
        let set = post(
            port,
            "/evaluate",
            json!({ "expression": "(() => { globalThis.__mark = 'alive'; return globalThis.__mark; })()" }),
        )
        .await;
        assert_eq!(
            set["data"]["result"],
            json!("alive"),
            "round {round}, set: {set}"
        );
        if round % 2 == 1 {
            let closed = post(port, "/browser/close", json!({})).await;
            assert_eq!(closed["ok"], json!(true), "round {round}, close: {closed}");
        } else {
            let restarted = post(port, "/browser/restart", json!({})).await;
            assert_eq!(
                restarted["data"]["started"],
                json!(true),
                "round {round}, restart: {restarted}"
            );
        }
        let read = post(
            port,
            "/evaluate",
            json!({ "expression": "(() => typeof globalThis.__mark === 'undefined' ? null : globalThis.__mark)()" }),
        )
        .await;
        assert_eq!(
            read["ok"],
            json!(true),
            "round {round}: the call right after a teardown must succeed: {read}"
        );
        assert_eq!(
            read["data"]["result"],
            json!(null),
            "round {round}: a fresh webview must not carry the old page's globals: {read}"
        );
    }
    // Four browsers came and went; exactly the live one holds a slot.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let info = get(port, "/info").await;
    assert_eq!(
        info["data"]["tabs_used"],
        json!(1),
        "only the live browser may hold a tab slot: {info}"
    );
}

/// A watchdog that outlives its browser pins the tab slot, because
/// refresh() re-inserts a missing entry. After a close the slot is free and
/// must stay free past the refresh tick (measured before the fix: three
/// close/rebuild rounds and the fourth spawn answered "tab cap reached
/// (3/3)" for good).
///
/// MUT:lease-pin -- give the watchdog a lease clone that outlives the
/// dispatch loop and tabs_used is back to 1 within 2 s of the close.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn closing_a_browser_frees_its_tab_slot_for_good() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let port = free_port();
    serve(port).await;
    wait_connected(port).await;
    let closed = post(port, "/browser/close", json!({})).await;
    assert_eq!(closed["ok"], json!(true), "{closed}");
    assert_eq!(closed["data"]["tabs"]["used"], json!(0), "{closed}");
    tokio::time::sleep(Duration::from_secs(5)).await;
    let info = get(port, "/info").await;
    assert_eq!(
        info["data"]["tabs_used"],
        json!(0),
        "the slot came back on its own: {info}"
    );
}

/// An idle-recycled browser is rebuilt by the next call.
///
/// The watchdog recycles on its tick once the idle timeout has passed; the
/// dispatch loop then marks the browser disconnected, and the next call goes
/// through ensure_browser and gets a fresh one. Before the loop did that
/// itself, a timer cleared the flag two seconds later, which made the first
/// recycle permanent.
///
/// MUT:idle-recycle -- stop the loop from clearing connected, or stop the
/// watchdog from sending Shutdown, and the call after the recycle answers
/// "browser channel closed", or the browser is never recycled at all.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn an_idle_recycled_browser_is_rebuilt_by_the_next_call() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    // Restored when the scope ends however it ends: a test that panicked with
    // the variable still set recycled every later browser in the binary after
    // one idle second.
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the suite runs one test at a time.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var("SHIRABE_IDLE_TIMEOUT_SECS", value),
                    None => std::env::remove_var("SHIRABE_IDLE_TIMEOUT_SECS"),
                }
            }
        }
    }
    let _restore = Restore(std::env::var_os("SHIRABE_IDLE_TIMEOUT_SECS"));
    // SAFETY: set before this test's server starts; the suite runs one test
    // at a time, and every server of an earlier test read the variable when
    // it spawned its browser.
    unsafe { std::env::set_var("SHIRABE_IDLE_TIMEOUT_SECS", "5") };
    let port = free_port();
    serve(port).await;
    wait_up(port).await;
    // The timeout is longer than the watchdog's two-second tick on purpose.
    // With one second, being recycled one to two seconds after coming up is
    // the correct behaviour, and this window could not tell a fixed engine
    // from a broken one. With five, a browser recycled inside three seconds
    // of coming up has been idle for time it never had.
    // MUT:idle-recycle, above, is the pin for that clock.
    //
    // Just-up is not idle: the idle clock starts when the browser is ready,
    // not when the spawn began. Three mutations that removed that reset
    // survived the old test, which only looked at the browser after the fact.
    //
    // Polled through /engine, which reads state alone: /info asks the browser
    // for its viewport, which counts as activity — polled through /info, this
    // window kept resetting the very clock it checks (a mutation review
    // deleted the reset and the test stayed green).
    let up_at = std::time::Instant::now();
    while up_at.elapsed() < Duration::from_secs(3) {
        let engine = get(port, "/engine").await;
        assert_eq!(
            engine["data"]["connected"],
            json!(true),
            "a browser that has just come up is not idle: {engine}"
        );
        assert_eq!(engine["data"]["starting"], json!(false), "{engine}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let info = get(port, "/info").await;
    assert_eq!(info["data"]["tabs_used"], json!(1), "{info}");

    // Polled through /engine, which reads state alone. (/info asks the browser
    // for its viewport, which counts as activity: polled through /info, no
    // browser is ever idle for long.)
    //
    // MUT:engine-probe-activity -- let /engine send so much as one command to
    // the browser and this never sees it recycled.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let info = get(port, "/engine").await;
        if info["data"]["connected"] == json!(false) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the browser was never recycled: {info}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (again, told) = post_counted(
        port,
        "/evaluate",
        json!({ "expression": "(() => 6 * 7)()" }),
    )
    .await;
    // How many times it was told to wait is a function of the engine's boot
    // wait, not of whether the browser is coming (with SHIRABE_BOOT_WAIT_SECS=1
    // a healthy engine is told four times), so it is reported, not bounded:
    // the assertion that matters is the next one.
    assert_eq!(again["ok"], json!(true), "told {told} times, then: {again}");
    assert_eq!(again["data"]["result"], json!(42), "{again}");
    let info = get(port, "/info").await;
    assert_eq!(info["data"]["browser_connected"], json!(true), "{info}");
    assert_eq!(info["data"]["tabs_used"], json!(1), "{info}");
}

/// Calls that land while the browser is still booting share it: none starts
/// a second browser, and none stalls for the whole boot. Each is either
/// served once the boot is done or told, within the boot wait, that the
/// browser is still starting — on a loaded machine the boot can outlast the
/// wait, and then that is the honest answer.
///
/// MUT:boot-race -- let the boot run without browser_lock, and the calls that
/// arrive during it each take a tab slot and spawn; past the cap they are
/// refused outright.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn calls_during_boot_wait_for_one_browser() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let port = free_port();
    // /health answers before the browser is up; the calls below land in
    // that window.
    serve(port).await;
    let mut calls = Vec::new();
    for _ in 0..5 {
        calls.push(tokio::spawn(async move {
            let began = std::time::Instant::now();
            let answer = post_once(
                port,
                "/evaluate",
                json!({ "expression": "(() => 6 * 7)()" }),
            )
            .await;
            (answer, began.elapsed())
        }));
    }
    // While the boot is under way, the slot it took must stay taken: the
    // lease is refreshed from the moment it is acquired (the build used to
    // block the runtime thread the watchdog was spawned from, so the entry
    // went stale and a second process could take the slot). /info sends
    // nothing to a browser that is not connected, so polling it is safe here.
    // The probe starts unordered against the calls, so its first sample can
    // land before the lease is taken and read 0 for a browser that then
    // holds its slot for the whole boot (measured: 0 drops in 452 samples,
    // and the test red once in three on a correct engine). It waits for the
    // slot to be taken first, then no later sample may show it free.
    // MUT:boot-race, above, is what reds when the slot is not held.
    let probe = tokio::spawn(async move {
        let mut lowest = usize::MAX;
        let mut taken = false;
        // How many samples were taken while the boot ran and the slot was
        // not yet seen held. Zero until the first read after the boot starts.
        let mut samples = 0usize;
        let started = std::time::Instant::now();
        let deadline = started + Duration::from_secs(60);
        loop {
            let info = get(port, "/info").await;
            if info["data"]["browser_connected"] == json!(true) {
                // Connected before the slot was ever seen taken. Two things
                // look like this: a boot that finished between two samples
                // (nothing was observed, the caller skips) and a boot that
                // was sampled while it ran and never showed the slot held  comment-gate-ok: about this probe's own sampling, not the engine
                // (the lease was taken only once the browser was up — a
                // regression this test exists to catch). Samples tell them  comment-gate-ok: about this probe's own sampling, not the engine
                // apart: one read can land before the lease is taken, three
                // cannot all be that.  comment-gate-ok: about this probe's own sampling, not the engine
                break if taken {
                    lowest
                } else if samples >= 3 {
                    0
                } else {
                    usize::MAX
                };
            }
            if let Some(used) = info["data"]["tabs_used"].as_u64() {
                if !taken {
                    if used == 0 {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the booting browser never took its tab slot"
                        );
                        samples += 1;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                    taken = true;
                }
                lowest = lowest.min(used as usize);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    for call in calls {
        let (answer, elapsed) = call.await.unwrap();
        let served = answer["data"]["result"] == json!(42);
        let told = answer["error"]
            .as_str()
            .unwrap_or("")
            .contains("still starting");
        assert!(
            served || told,
            "every call must be served or told the browser is still starting: {answer}"
        );
        assert!(
            elapsed < Duration::from_secs(26),
            "no call may wait for the whole boot: {elapsed:?}"
        );
    }
    wait_connected(port).await;
    let lowest = probe.await.unwrap();
    // Only the boot's own minimum is skipped when the boot finished between
    // two samples: what holds once the browser is up — one tab in use, and
    // the calls served — is asserted either way (an early return here once
    // let a browser that never took its slot pass the lot).  comment-gate-ok: about this test's own skip, not the engine
    if lowest != usize::MAX {
        assert_eq!(
            lowest, 1,
            "a booting browser must hold its tab slot throughout"
        );
    } else {
        eprintln!("skipping: the boot finished before its slot was seen taken");
    }
    let info = get(port, "/info").await;
    assert_eq!(
        info["data"]["tabs_used"],
        json!(1),
        "every call must have shared the one browser: {info}"
    );
    // And once it is up, the same calls are served. The retrying post above is
    // for "still starting" only, so on a host where every first answer was that
    // — as one was, all eight at 20.09 s — "served" is asserted here and
    // nowhere earlier; a refusal of another kind would still fail this.
    for _ in 0..5 {
        let (served, told) = post_counted(
            port,
            "/evaluate",
            json!({ "expression": "(() => 6 * 7)()" }),
        )
        .await;
        assert_eq!(served["data"]["result"], json!(42), "{served}");
        assert_eq!(
            told, 0,
            "the browser is up; nothing is still starting: {served}"
        );
    }
}

/// A call that lands while the browser is being brought up is answered within
/// the boot wait, with the engine's own "still starting", instead of stalling
/// until the caller's timeout reports a transport failure (measured on a
/// loaded machine: a call sent 1.2 s after start died at the caller's 30 s in
/// four runs out of five). The wait is set to zero here so the answer is due
/// at once; the boot itself is not rushed.
///
/// MUT:boot-wait -- wait for the lock unbounded again and this call only ends
/// when the boot does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn a_call_during_a_boot_is_told_so_instead_of_stalling() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the suite runs one test at a time.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var("SHIRABE_BOOT_WAIT_SECS", value),
                    None => std::env::remove_var("SHIRABE_BOOT_WAIT_SECS"),
                }
            }
        }
    }
    let _restore = Restore(std::env::var_os("SHIRABE_BOOT_WAIT_SECS"));
    // SAFETY: set before this test's server starts; the suite runs one test
    // at a time.
    unsafe { std::env::set_var("SHIRABE_BOOT_WAIT_SECS", "0") };
    let port = free_port();
    serve(port).await;
    // Wait until the engine reports a browser being brought up: the boot
    // holds the browser lock from the moment it starts.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let state = get(port, "/engine").await;
        // The boot finished between two reads: a fast engine, and nothing
        // this test can speak to (it needs a boot still under way). That the
        // `starting` flag rises at all has a witness of its own —
        // the_starting_flag_rises_while_a_boot_is_under_way, below, which cuts
        // the flag (MUT:starting-flag) — not this test.
        if state["data"]["connected"] == json!(true) {
            eprintln!("skipping: the boot finished before it could be seen");
            return;
        }
        if state["data"]["starting"] == json!(true) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the boot was never seen starting: {state}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let began = std::time::Instant::now();
    let reply = post_once(
        port,
        "/evaluate",
        json!({ "expression": "(() => 6 * 7)()" }),
    )
    .await;
    let elapsed = began.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "with no wait to spend, the answer is due at once: {elapsed:?}"
    );
    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .unwrap_or("")
            .contains("still starting"),
        "{reply}"
    );
    // The boot finishes on its own and the next call is served.
    wait_connected(port).await;
    let again = post(
        port,
        "/evaluate",
        json!({ "expression": "(() => 6 * 7)()" }),
    )
    .await;
    assert_eq!(again["data"]["result"], json!(42), "{again}");
}

/// After a failed spawn the engine label reads "none"; a later successful
/// spawn must put the backend's name back. Only the failure half was pinned:
/// a mutation review set the label on failure alone and every suite stayed
/// green.
///
/// MUT:label-on-success -- set the label only when the spawn fails, and /info
/// still says "none" after the restart that worked.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn a_successful_restart_puts_the_engine_label_back() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the suite runs one test at a time.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var("SHIRABE_PROFILE_DIR", value),
                    None => std::env::remove_var("SHIRABE_PROFILE_DIR"),
                }
            }
        }
    }
    let _restore = Restore(std::env::var_os("SHIRABE_PROFILE_DIR"));
    // A profile directory the policy refuses: every spawn fails, by name.
    // SAFETY: set before this test's server starts; one test at a time.
    unsafe { std::env::set_var("SHIRABE_PROFILE_DIR", "/tmp:bogus:owner") };
    let port = free_port();
    serve(port).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let info = get(port, "/info").await;
        if info["data"]["browser_engine"] == json!("none") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the refused profile never reached /info: {info}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // A restart that fails inside the wait is reported with its reason — the
    // handler's refusal arm, which no test had reached.
    let refused = post_once(port, "/browser/restart", json!({})).await;
    assert_eq!(refused["ok"], json!(false), "{refused}");
    let reason = refused["error"].as_str().unwrap_or("");
    assert!(!reason.contains("still starting"), "{refused}");
    assert!(!reason.is_empty(), "{refused}");
    // ...and it names the refusal. A hardcoded "No browser available" passed all
    // three checks above (round 41, full-diff lane: the in-task read replaced by
    // that string left this test green). The reason the task read is the profile
    // problem, and that is what the answer must carry.
    assert!(
        reason.contains("bogus"),
        "the refused restart does not name the profile problem: {refused}"
    );
    // The operator fixes the configuration; the next spawn must succeed,
    // and the label must say so.
    // SAFETY: as above.
    unsafe { std::env::remove_var("SHIRABE_PROFILE_DIR") };
    let restarted = post(port, "/browser/restart", json!({})).await;
    assert_eq!(restarted["data"]["started"], json!(true), "{restarted}");
    // The restart answers within the request budget; on a slow host the browser
    // is still coming up when it does (pending: true), so wait for it.
    wait_connected(port).await;
    let info = get(port, "/info").await;
    assert_eq!(info["data"]["browser_engine"], json!("wry"), "{info}");
    assert_eq!(info["data"]["browser_connected"], json!(true), "{info}");
}

/// Close and restart, called while a browser is being brought up, are answered
/// within the boot wait — told the browser is still starting — instead of
/// sitting behind the boot until the caller's own timeout reports a transport
/// failure. Measured before this: a close during a boot took 30 s and failed
/// as an HTTP error, where the same call takes 22 ms once the browser is up;
/// so did the init tool, whose restart waited through the whole boot.
///
/// MUT:close-bounded, MUT:restart-bounded -- take the lock unbounded in
/// either handler and that call again ends at the caller's timeout.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn close_and_restart_during_a_boot_are_answered_within_the_wait() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the suite runs one test at a time.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var("SHIRABE_BOOT_WAIT_SECS", value),
                    None => std::env::remove_var("SHIRABE_BOOT_WAIT_SECS"),
                }
            }
        }
    }
    let _restore = Restore(std::env::var_os("SHIRABE_BOOT_WAIT_SECS"));
    // SAFETY: set before this test's server starts; one test at a time.
    unsafe { std::env::set_var("SHIRABE_BOOT_WAIT_SECS", "0") };
    let port = free_port();
    serve(port).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let state = get(port, "/engine").await;
        // The boot finished between two reads: a fast engine, and nothing
        // this test can speak to (it needs a boot still under way). That the
        // `starting` flag rises at all has a witness of its own —
        // the_starting_flag_rises_while_a_boot_is_under_way, below, which cuts
        // the flag (MUT:starting-flag) — not this test.
        if state["data"]["connected"] == json!(true) {
            eprintln!("skipping: the boot finished before it could be seen");
            return;
        }
        if state["data"]["starting"] == json!(true) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the boot was never seen starting: {state}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for (path, body) in [
        ("/browser/close", json!({})),
        ("/browser/restart", json!({ "override": false })),
    ] {
        let began = std::time::Instant::now();
        let reply = post_once(port, path, body).await;
        let elapsed = began.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "{path}: with no wait to spend the answer is due at once: {elapsed:?}"
        );
        assert_eq!(reply["ok"], json!(false), "{path}: {reply}");
        assert!(
            reply["error"]
                .as_str()
                .unwrap_or("")
                .contains("still starting"),
            "{path}: {reply}"
        );
    }
    // The boot finishes on its own, and both calls then do their work.
    wait_connected(port).await;
    let closed = post(port, "/browser/close", json!({})).await;
    assert_eq!(closed["data"]["closed"], json!(true), "{closed}");
    // A restart with the lock free starts the new browser in the background
    // and answers at once: with no wait to spend, it says the browser is
    // still coming up rather than sitting through the boot (measured before:
    // the init tool, 30 s, the node's whole budget).
    // MUT:boot-wait, above, is what holds the bound.
    let began = std::time::Instant::now();
    let restarted = post_once(port, "/browser/restart", json!({})).await;
    let elapsed = began.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "the restart must answer within the wait, not the boot: {elapsed:?}"
    );
    assert_eq!(restarted["data"]["started"], json!(true), "{restarted}");
    assert_eq!(restarted["data"]["pending"], json!(true), "{restarted}");
    wait_connected(port).await;
    let again = post(
        port,
        "/evaluate",
        json!({ "expression": "(() => 6 * 7)()" }),
    )
    .await;
    assert_eq!(again["data"]["result"], json!(42), "{again}");
}

/// The restart path under the same burst. Round 40's seams lane found init (POST
/// /browser/restart) answering "No browser available" over a refused profile — its
/// handler re-read the shared slot after the spawn task returned — while every
/// in-tree test drove restart alone. The task's outcome carries the reason now;
/// this drives the interleaving, mixed with page calls as the seams lane did.
///
/// Honest limit: the restart holds the browser lock across its wait, and every
/// clear of the slot takes that lock too, so the failed arm re-reads the slot
/// with no clear able to land in between — a cut that answers from a second
/// read stays green here (round 41 measured it, at zero and at a one-second  comment-gate-ok: about what this witness cannot reach, not the engine
/// budget). The seams lane reached the defect on the shipped image under a
/// mixed init + evaluate burst at the default budget, 12 in 1,016; this
/// witness drives that shape and protects the fix, but it is not the one
/// that reddens the cut. The cut is a real defect shape — the task's guard drops  comment-gate-ok: about what this witness cannot reach, not the engine
/// when it returns, so the lock is free by the handler's read, and round 40
/// measured it at 12 in 1,016 on the shipped image — but it needs an evaluate  comment-gate-ok: about what this witness cannot reach, not the engine
/// to land in that gap, and here every evaluate waits on the browser lock the
/// restart holds until its task returns. The shipped image reaches it; this
/// witness does not. The structural guarantee is that the task reads the slot  comment-gate-ok: about what this witness cannot reach, not the engine
/// inside itself, right after the spawn, before it releases the lock.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the wry spawn path; run with xvfb-run"]
async fn a_refused_restart_under_a_burst_is_named_by_every_answer() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    struct Restore(String, Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the suite runs one test at a time.
            unsafe {
                match &self.1 {
                    Some(value) => std::env::set_var(&self.0, value),
                    None => std::env::remove_var(&self.0),
                }
            }
        }
    }
    let _profile = Restore(
        "SHIRABE_PROFILE_DIR".to_string(),
        std::env::var_os("SHIRABE_PROFILE_DIR"),
    );
    let _wait = Restore(
        "SHIRABE_BOOT_WAIT_SECS".to_string(),
        std::env::var_os("SHIRABE_BOOT_WAIT_SECS"),
    );
    // SAFETY: set before this test's server starts; one test at a time.
    unsafe {
        std::env::set_var("SHIRABE_PROFILE_DIR", "/tmp:bogus:owner");
        // A short but non-zero budget: at zero the restart's wait is over at once and
        // the pending arm answers before the spawn task reports, so the failed
        // arm — the one that re-read the slot — is never reached (round 41's  comment-gate-ok: why the first cut survived; measured, not the engine
        // first cut survived for exactly that reason). One second lets most
        // failures land inside the wait.
        std::env::set_var("SHIRABE_BOOT_WAIT_SECS", "1");
    }
    let port = free_port();
    serve(port).await;
    let mut answered = 0usize;
    let mut generic: Vec<String> = Vec::new();
    for _round in 0..20 {
        let mut calls = Vec::new();
        for i in 0..50 {
            calls.push(if i % 2 == 0 {
                post(port, "/browser/restart", json!({}))
            } else {
                post(port, "/evaluate", json!({ "expression": "(() => 1)()" }))
            });
        }
        for answer in futures::future::join_all(calls).await {
            let text = answer.to_string();
            answered += 1;
            if text.contains("No browser available") {
                generic.push(text);
            }
        }
    }
    assert!(
        generic.is_empty(),
        "{} of {answered} bursted answers said No browser available over a refused restart: {:?}",
        generic.len(),
        &generic[..generic.len().min(3)]
    );
}
/// The same refusal under a burst, not in sequence. Round 39's seams lane and
/// round 40's mutation lane both reached "No browser available" over a real
/// profile refusal with concurrent calls — the reason was read from the shared
/// slot at one instant and answered from it at a later one, and a spawn in
/// between cleared it — while every sequential test stayed green. The reads
/// are one step now (a single write guard folds the slot and stores the
/// answer); this is the witness that drives the interleaving.
///
/// MUT:reason-torn-read -- read `spawn_error` and `spawns_in_progress` apart,
/// or answer from a second read of the slot, and one of these rounds answers
/// "No browser available" where the profile was refused. Honest limit: the
/// window at its natural width is about one in 38,000 calls (round 40 measured
/// 2 in 76,800; with the gap widened to 5 ms, 66 in 1,000), so this witness
/// catches the widened shape and protects the fix; it does not reliably
/// redden the natural one. The structural guarantee is the single write guard.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the wry spawn path; run with xvfb-run"]
async fn a_refused_profile_under_a_burst_is_named_by_every_answer() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    struct Restore(String, Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the suite runs one test at a time.
            unsafe {
                match &self.1 {
                    Some(value) => std::env::set_var(&self.0, value),
                    None => std::env::remove_var(&self.0),
                }
            }
        }
    }
    let _profile = Restore(
        "SHIRABE_PROFILE_DIR".to_string(),
        std::env::var_os("SHIRABE_PROFILE_DIR"),
    );
    let _wait = Restore(
        "SHIRABE_BOOT_WAIT_SECS".to_string(),
        std::env::var_os("SHIRABE_BOOT_WAIT_SECS"),
    );
    // SAFETY: set before this test's server starts; one test at a time.
    unsafe {
        std::env::set_var("SHIRABE_PROFILE_DIR", "/tmp:bogus:owner");
        std::env::set_var("SHIRABE_BOOT_WAIT_SECS", "0");
    }
    let port = free_port();
    serve(port).await;
    let mut answered = 0usize;
    let mut generic: Vec<String> = Vec::new();
    for _round in 0..20 {
        // Each round starts a fresh spawn behind the burst, so the clear and
        // the answer land in the same window.
        let mut calls = Vec::new();
        for _ in 0..50 {
            calls.push(post(
                port,
                "/evaluate",
                json!({ "expression": "(() => 1)()" }),
            ));
        }
        for answer in futures::future::join_all(calls).await {
            let text = answer.to_string();
            answered += 1;
            if text.contains("No browser available") {
                generic.push(text);
            }
        }
    }
    assert!(
        generic.is_empty(),
        "{} of {answered} bursted answers said No browser available over a refused profile: {:?}",
        generic.len(),
        &generic[..generic.len().min(3)]
    );
}
/// Every page call that lands after the boot has failed for a reason names that
/// reason — none of them leaves the engine saying a start is happening when
/// nothing is. With no wait to spend, the exhausted arm of ensure_browser runs
/// on every call, and a cut at its call site (the flag forced true, or the write
/// deleted) put "still starting" on the wire over the profile error.
///
/// MUT:still-starting-only-in-flight -- force the flag at the call site and the
/// last answer below is "still starting" instead of the failure.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the wry spawn path; run with xvfb-run"]
async fn a_failed_boot_is_named_by_every_later_call() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    struct Restore(String, Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the suite runs one test at a time.
            unsafe {
                match &self.1 {
                    Some(value) => std::env::set_var(&self.0, value),
                    None => std::env::remove_var(&self.0),
                }
            }
        }
    }
    let _profile = Restore(
        "SHIRABE_PROFILE_DIR".to_string(),
        std::env::var_os("SHIRABE_PROFILE_DIR"),
    );
    let _wait = Restore(
        "SHIRABE_BOOT_WAIT_SECS".to_string(),
        std::env::var_os("SHIRABE_BOOT_WAIT_SECS"),
    );
    // SAFETY: set before this test's server starts; one test at a time.
    unsafe {
        std::env::set_var("SHIRABE_PROFILE_DIR", "/tmp:bogus:owner");
        std::env::set_var("SHIRABE_BOOT_WAIT_SECS", "0");
    }
    let port = free_port();
    serve(port).await;
    // The boot fails on its own; the engine label says so ("none").
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let state = get(port, "/engine").await;
        if state["data"]["engine"] == json!("none") && state["data"]["starting"] == json!(false) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the boot never failed: {state}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut last = String::new();
    for _ in 0..10 {
        let reply = post_once(
            port,
            "/evaluate",
            json!({ "expression": "(() => 6 * 7)()" }),
        )
        .await;
        assert_eq!(reply["ok"], json!(false), "{reply}");
        last = reply["error"].as_str().unwrap_or("").to_string();
        // Every answer, not just the last: a reviewer sampled this at a zero
        // budget and caught 1 answer in 500 say "No browser available" —
        // the window between clearing the failure and the spawn task's first
        // poll, where the count was still zero. This assertion is what that
        // window looked like from the wire; it cannot see a raise moved back
        // inside the task, because the ten calls are seconds apart and the
        // window is microseconds (a reviewer moved it and this stayed green).
        // The placement is pinned by the source-order test in engine.rs
        // (MUT:count-raised-by-caller); MUT:spawn-count-outside is this
        // assertion, which pins the answer and not the line.
        //
        // "Still starting" is an honest answer here too, and demanding the
        // profile error every time redded a correct engine about once in a
        // hundred calls (11 of 500 at a zero budget): the next spawn is
        // already under way and the call is told so within its wait. What
        // must never be answered is "No browser available", the shape that
        // stands for a browser nobody can start.
        assert!(
            !last.contains("No browser available"),
            "a failed boot was reported as no browser available: {last}"
        );
        assert!(
            last.contains("bogus") || last.contains("still starting"),
            "a call between the failure and the next spawn named neither: {last}"
        );
    }
    assert!(
        last.contains("bogus") || last.contains("still starting"),
        "{last}"
    );
    let info = get(port, "/info").await;
    let named = info["data"]["browser_error"].as_str().unwrap_or("");
    assert!(named.contains("bogus"), "{info}");
    let engine = get(port, "/engine").await;
    assert_eq!(engine["data"]["starting"], json!(false), "{engine}");
    // The console is "not captured" on wry whether or not a browser is up.
    // Keyed on the status label, the refusal fell through to an empty list
    // as soon as the engine read "none" — a dead wry engine answered 200
    // with no entries, the shape /console exists to remove, and the live-
    // engine test could not see it. MUT:console-dead -- key the refusal on
    // the status label again and this reads a list where the refusal belongs.
    let console = get(port, "/console").await;
    assert_eq!(console["ok"], json!(false), "{console}");
    let message = console["error"].as_str().unwrap_or("");
    assert!(
        message.contains("does not capture console output"),
        "a dead wry engine must still say its console is not captured: {console}"
    );
}

/// The `starting` flag rises while a boot is under way, and `/engine` is
/// where it is read. It had no witness of its own: the tests that watch a
/// boot skip when it finishes before they can see it, and a flag reported
/// always false left every suite green (MUT:starting-flag — report it always
/// false and this fails). The boot is made slow enough to be seen by the
/// display it runs on: a webview build is 2-31 s here, and the flag is
/// sampled from the moment the spawn is counted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a display; run with xvfb-run"]
async fn the_starting_flag_rises_while_a_boot_is_under_way() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let port = free_port();
    serve(port).await;
    // The first call starts the boot; the flag is read from then on.
    let trigger = tokio::spawn(async move {
        post_once(port, "/evaluate", json!({ "expression": "(() => 1)()" })).await
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut saw_starting = false;
    loop {
        let state = get(port, "/engine").await;
        if state["data"]["starting"] == json!(true) {
            saw_starting = true;
            break;
        }
        if state["data"]["connected"] == json!(true) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the boot neither started nor connected: {state}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = trigger.await;
    assert!(
        saw_starting,
        "the boot was never reported starting on /engine"
    );
    // ...and it comes down again. The first half is one-directional: a flag
    // hardwired to true rose and never had to fall (a reviewer wrote it and  comment-gate-ok: about this witness being one-directional, not the engine
    // the named witness stayed green; other tests caught it, this one did not).
    wait_connected(port).await;
    let settled = get(port, "/engine").await;
    assert_eq!(
        settled["data"]["starting"],
        json!(false),
        "the flag is still up with the browser connected: {settled}"
    );
}

/// The accept half of the profile policy: a derived value is resolved per
/// owner and the browser really uses that directory. Every display test
/// built its driver with `profile_dir: None`, so a reviewer cut the option
/// out of the engine's spawn and every suite stayed green — the feature
/// worked, was observable, and nothing asserted it.
///
/// MUT:profile-accepted -- hand the spawn `None` instead of the resolved
/// profile (or refuse every value), and the directory is never created.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the wry spawn path; run with xvfb-run"]
async fn an_accepted_profile_directory_is_the_one_the_browser_uses() {
    isolate_lease();
    teardown_webview().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    struct Restore(String, Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the suite runs one test at a time.
            unsafe {
                match &self.1 {
                    Some(value) => std::env::set_var(&self.0, value),
                    None => std::env::remove_var(&self.0),
                }
            }
        }
    }
    let _profile = Restore(
        "SHIRABE_PROFILE_DIR".to_string(),
        std::env::var_os("SHIRABE_PROFILE_DIR"),
    );
    let root =
        std::env::temp_dir().join(format!("shirabe-profile-accepted-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before this test's server starts; one test at a time.
    unsafe {
        std::env::set_var(
            "SHIRABE_PROFILE_DIR",
            format!("{}:workspace:team-1", root.display()),
        );
    }
    let port = free_port();
    serve(port).await;
    wait_connected(port).await;
    let derived = root.join("profiles").join("workspace").join("team-1");
    assert!(
        derived.is_dir(),
        "the browser did not use the derived profile directory: {}",
        derived.display()
    );
    let _ = std::fs::remove_dir_all(&root);
}
