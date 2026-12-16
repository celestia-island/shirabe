//! The MCP face over stateless streamable HTTP, exercised the way the
//! evernight node dials it: independent POSTs, no session header. Runs a
//! real server on loopback; no browser is needed (the tool roster is
//! served before any browser exists).

#![cfg(feature = "mcp")]

use serde_json::{Value, json};
use std::{
    io::{BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Server(Child, std::path::PathBuf);

impl Server {
    fn start(token: Option<&str>) -> (Self, u16) {
        Self::start_with(token, None)
    }

    /// `extra_hosts` sets `SHIRABE_MCP_ALLOWED_HOSTS`. `None` takes the variable
    /// out of the child's environment, so a value inherited from the test
    /// runner cannot admit a host nobody asked for.
    fn start_with(token: Option<&str>, extra_hosts: Option<&str>) -> (Self, u16) {
        Self::start_with_env(token, extra_hosts, &[])
    }

    /// With further environment variables for the child.
    fn start_with_env(
        token: Option<&str>,
        extra_hosts: Option<&str>,
        env: &[(&str, &str)],
    ) -> (Self, u16) {
        // The port is found by binding and released just before the child binds
        // it: in between, another server of this same file (its tests run in
        // parallel) can take it. A child that dies of "address already in use"
        // is started again on another port; anything else it dies of is a
        // failure, reported at once with what it said (measured: about one  comment-gate-ok: about this harness's port retry, not the engine
        // whole-file run in ten lost a test to that clash, after ninety
        // seconds of silence).
        for _ in 0..6 {
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let (mut child, log) = Self::spawn_on(port, token, extra_hosts, env);
            let settled = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < settled {
                if let Some(status) = child.try_wait().expect("the server is ours to wait on") {
                    let said = std::fs::read_to_string(&log).unwrap_or_default();
                    assert!(
                        said.contains("Address already in use"),
                        "the mcp server on :{port} exited with {status}; it said: {}",
                        said.trim()
                    );
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if child
                .try_wait()
                .expect("the server is ours to wait on")
                .is_none()
            {
                return (Self(child, log), port);
            }
        }
        panic!("six ports in a row were taken between the probe and the bind");
    }

    /// One server on the given port, its stderr in a file of its own.
    fn spawn_on(
        port: u16,
        token: Option<&str>,
        extra_hosts: Option<&str>,
        env: &[(&str, &str)],
    ) -> (std::process::Child, std::path::PathBuf) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_shirabe"));
        cmd.args(["mcp", "--http", &format!("0.0.0.0:{port}")])
            .env("SHIRABE_SKIP_BROWSER_FETCH", "1")
            .env("CHROME_PATH", "/nonexistent")
            .env("SHIRABE_BACKEND", "wry")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(token) = token {
            cmd.env("SHIRABE_MCP_TOKEN", token);
        }
        match extra_hosts {
            Some(hosts) => {
                cmd.env("SHIRABE_MCP_ALLOWED_HOSTS", hosts);
            }
            None => {
                cmd.env_remove("SHIRABE_MCP_ALLOWED_HOSTS");
            }
        }
        // The child takes a tab slot like any shirabe. With the machine-wide
        // lease file, a browser some other process has up can deny it ("tab cap
        // reached") and turn the display test into a coin toss.
        // One file per server, not per test binary: the tests run in parallel,
        // and seven servers counting themselves into one file hit the cap of
        // three (measured: the fourth was refused "tab cap reached (3/3)", in  comment-gate-ok: about this harness's lease files, not the engine
        // about one whole-file run in ten).
        let lease = std::env::temp_dir().join(format!(
            "shirabe-mcp-http-{}-{port}.lease.jsonl",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&lease);
        cmd.env("SHIRABE_LEASE_FILE", lease);
        for (name, value) in env {
            cmd.env(name, value);
        }
        // The child's stderr goes to a file of its own: if it dies before its
        // face is up, the test says why instead of waiting out its deadline.
        let log = std::env::temp_dir().join(format!(
            "shirabe-mcp-http-{}-{port}.log",
            std::process::id()
        ));
        let err = std::fs::File::create(&log).expect("create the server's stderr log");
        let child = cmd
            .stderr(Stdio::from(err))
            .spawn()
            .expect("spawn shirabe mcp --http");
        (child, log)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One POST on a fresh connection, with no session header anywhere, so the
/// test states exactly what goes on the wire. Returns (status, json body).
fn post(port: u16, method: &str, params: Value, id: u64, token: Option<&str>) -> (u16, Value) {
    let body =
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
    // Deliberately NO Accept header: that is what the evernight node sends
    // (its reqwest client defaults to */*). An earlier version of this test
    // sent "Accept: application/json, text/event-stream" and so could not see
    // the 406 that awaited the node. MUT:accept-shape — restore that header
    // here and a regression in the server-side normalisation goes invisible.
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default(),
        body.len(),
    );
    let response = exchange(port, &request).expect("the mcp face must accept the connection");
    let status = status_of(&response);
    let value =
        serde_json::from_str::<Value>(&body_after_headers(&response)).unwrap_or(Value::Null);
    (status, value)
}

/// Send one request, return the whole response text. Connection refused is
/// returned as None: it is the normal state while the face is still binding.
fn exchange(port: u16, request: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    stream.write_all(request.as_bytes()).ok()?;
    let mut text = String::new();
    BufReader::new(stream).read_to_string(&mut text).ok()?;
    Some(text)
}

fn status_of(response: &str) -> u16 {
    response
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// The JSON body after the blank line, with chunked framing unwound.
fn body_after_headers(response: &str) -> String {
    let rest = response
        .split_once("\r\n\r\n")
        .map(|(_, r)| r)
        .unwrap_or("");
    let chunked = response
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    if !chunked {
        return rest.to_string();
    }
    let mut out = String::new();
    let mut cursor = rest;
    while let Some((size_line, tail)) = cursor.split_once("\r\n") {
        let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or("0"), 16)
            .unwrap_or(0);
        if size == 0 {
            break;
        }
        if tail.len() < size {
            break;
        }
        out.push_str(&tail[..size]);
        cursor = &tail[size..];
        cursor = cursor.strip_prefix("\r\n").unwrap_or(cursor);
    }
    out
}

/// Wait until the face answers an MCP request. Deliberately not /health:
/// where no display exists no browser can ever come up, /health says so with
/// a 503, and the protocol tests below need only the face.
fn wait_face(server: &mut Server, port: u16, token: Option<&str>) {
    let deadline = Instant::now() + Duration::from_secs(90);
    // A server that exits never gets a face: say so at once, with what it  comment-gate-ok: about this harness's failure report, not the engine
    // printed, rather than after the deadline (one run in ten spent all of
    // it here without a word).
    let gone = |server: &mut Server| -> Option<String> {
        let status = server
            .0
            .try_wait()
            .expect("the server is ours to wait on")?;
        let said = std::fs::read_to_string(&server.1).unwrap_or_default();
        Some(format!("exited with {status}; it said: {}", said.trim()))
    };
    // The full JSON-RPC envelope, as post() builds it (initialize() alone is
    // only the params: sent bare, the face answers that the body is not a
    // JSON-RPC message — which is how that mistake was found).
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": initialize() })
        .to_string();
    let mut last = String::from("no answer at all");
    while Instant::now() < deadline {
        if let Some(why) = gone(server) {
            panic!("the mcp server on :{port} {why}");
        }
        // Not post(): the face has not bound yet on the first polls, and a
        // refused connection is the expected state, not a failure.
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        if let Some(answer) = exchange(port, &request) {
            if status_of(&answer) == 200 {
                return;
            }
            last = answer;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let why = gone(server)
        .map(|w| format!("; the server {w}"))
        .unwrap_or_default();
    panic!("the mcp face never answered on :{port}; last answer: {last}{why}");
}

fn health(port: u16) -> u16 {
    health_body(port).0
}

/// /health with its JSON body: (status, body).
fn health_body(port: u16) -> (u16, Value) {
    const HEALTH: &str = "GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    match exchange(port, HEALTH) {
        Some(response) => (
            status_of(&response),
            serde_json::from_str(&body_after_headers(&response)).unwrap_or(Value::Null),
        ),
        None => (0, Value::Null),
    }
}

/// The initialize body the node sends (evernight/src/mcp_tools.rs).
fn initialize() -> Value {
    json!({ "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "evernight", "version": "0" } })
}

/// The node's own sequence (evernight/src/mcp_tools.rs: probe = initialize +
/// tools/list, call = initialize + tools/call), each POST on its own
/// connection and with no session header anywhere.
///
/// MUT:sessionless — give the service a session manager and the second
/// request of each pair is refused for lack of a session id.
#[test]
fn node_sequence_works_without_sessions() {
    let (mut _server, port) = Server::start(None);
    wait_face(&mut _server, port, None);

    let (status, init) = post(port, "initialize", initialize(), 1, None);
    assert_eq!(status, 200, "initialize: {init}");
    assert_eq!(init["jsonrpc"], json!("2.0"), "{init}");
    assert_eq!(init["id"], json!(1), "the id must come back: {init}");
    assert!(init["result"]["serverInfo"]["name"].is_string(), "{init}");

    let (status, list) = post(port, "tools/list", json!({}), 2, None);
    assert_eq!(status, 200, "tools/list: {list}");
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"browser_navigate"), "roster: {names:?}");
    assert!(names.contains(&"browser_evaluate"), "roster: {names:?}");
    // The count is pinned so a silently dropped tool is caught; it moves
    // together with the #[tool] handlers in src/mcp.rs.
    assert_eq!(names.len(), 15, "roster: {names:?}");

    // The call half: a second, unrelated connection, again no session.
    let (status, _) = post(port, "initialize", initialize(), 1, None);
    assert_eq!(status, 200);
    let (status, call) = post(
        port,
        "tools/call",
        json!({ "name": "browser_evaluate", "arguments": { "expression": "1+1" } }),
        2,
        None,
    );
    assert_eq!(status, 200, "tools/call: {call}");
    assert_eq!(call["id"], json!(2), "{call}");
    // No display in this test, so no browser comes up and the tool answers
    // an honest error; what is pinned is that the sessionless second
    // request is served at all, in one of the two MCP answer shapes.
    assert!(
        call["result"]["isError"].is_boolean() || call["error"].is_object(),
        "unexpected answer shape: {call}"
    );
}

/// A token gates /mcp and only /mcp.
///
/// MUT:bearer — drop the authorization check and the 401s become 200s.
#[test]
fn bearer_gates_mcp_but_not_health() {
    let (mut _server, port) = Server::start(Some("s3cret"));
    wait_face(&mut _server, port, Some("s3cret"));
    assert_ne!(
        health(port),
        401,
        "/health stays public, whatever it says about the browser"
    );
    let (status, _) = post(port, "tools/list", json!({}), 1, None);
    assert_eq!(status, 401, "no credentials must be refused");
    let (status, _) = post(port, "tools/list", json!({}), 1, Some("wrong"));
    assert_eq!(status, 401, "wrong credentials must be refused");
    let (status, list) = post(port, "tools/list", json!({}), 1, Some("s3cret"));
    assert_eq!(status, 200, "with the token: {list}");
    assert!(list["result"]["tools"].is_array(), "{list}");
}

/// `SHIRABE_MCP_ALLOWED_HOSTS` is the knob for reaching the face under a
/// name other than loopback or its own address — a container's bridge IP, a
/// node's hostname — without switching the Host check off (this engine is a
/// browser; DNS rebinding against it is a real attack).
///
/// MUT:extra-hosts -- stop reading the variable in allowed_hosts_for and the
/// first status is 403; stop applying the list at all and the third is 200.
#[test]
fn an_extra_allowed_host_is_admitted_and_others_are_not() {
    let (mut _server, port) = Server::start_with(None, Some("engine.internal, 192.0.2.9"));
    wait_face(&mut _server, port, None);
    let body =
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }).to_string();
    let status_as = |host: &str| {
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        status_of(&exchange(port, &request).expect("the mcp face must accept the connection"))
    };
    assert_eq!(status_as("engine.internal"), 200);
    assert_eq!(status_as("192.0.2.9"), 200);
    assert_eq!(status_as("127.0.0.1"), 200, "loopback is always admitted");
    assert_eq!(
        status_as("evil.example"),
        403,
        "an unlisted Host must be refused"
    );
}

/// The one failure class that never heals by itself — a profile directory
/// the policy refuses — has to reach /health like any other: 503, engine
/// "none". It did not: the spawn returned from that check before the engine
/// label was touched, so an engine that could never start a browser answered
/// 200 "ok" for good (found by a reviewer who set exactly this variable).
///
/// MUT:label-on-early-return -- let the profile check return before
/// spawn_with_guard sets the label, and this reads 200 for the full minute.
#[test]
fn health_reports_a_refused_profile_directory() {
    let (mut _server, port) =
        Server::start_with_env(None, None, &[("SHIRABE_PROFILE_DIR", "/tmp:bogus:owner")]);
    wait_face(&mut _server, port, None);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, report) = health_body(port);
        if status == 503 {
            assert_eq!(report["engine"], json!("none"), "{report}");
            assert_eq!(report["status"], json!("unavailable"), "{report}");
            return;
        }
        assert!(status == 200, "unexpected health status {status}: {report}");
        assert!(
            Instant::now() < deadline,
            "health never reported the refused profile: {report}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// One tool call exactly as the node makes it: initialize, then tools/call,
/// each on its own connection.
#[cfg(feature = "wry-backend")]
fn call(port: u16, name: &str, arguments: Value) -> Value {
    let (status, _) = post(port, "initialize", initialize(), 1, None);
    assert_eq!(status, 200);
    let (status, answer) = post(
        port,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
        2,
        None,
    );
    assert_eq!(status, 200, "{answer}");
    answer
}

/// Wait until a page really answers. The browser boots in the background and
/// WebKitGTK can take tens of seconds on a loaded host, so early calls fail
/// for that reason alone; only a value that came from the page counts.
#[cfg(feature = "wry-backend")]
fn wait_for_page(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let answer = call(
            port,
            "browser_evaluate",
            json!({ "function": "(() => 1)()" }),
        );
        let text = answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        if text.contains("\"result\": 1") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the page never answered: {answer}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// A tool must not report an action that did not happen. The debug API
/// answers a refused action with HTTP 200 and ok:false, and the wry backend
/// refuses history navigation (WebKitGTK's history is not wired to the CDP
/// facade), so browser_navigate_back is the one tool that always fails
/// there. It used to answer "Navigated back" every time while the page never
/// moved, because the tool read only the status code.
///
/// Needs a display: the tool has to reach a real page to be refused by it.
/// MUT:ok-false -- let http_post_expect_ok ignore ok:false and this reads
/// "Navigated back" again.
#[cfg(feature = "wry-backend")]
#[test]
#[ignore = "needs a display; run with xvfb-run"]
fn a_refused_action_is_an_error_not_a_success() {
    let (mut _server, port) = Server::start(None);
    wait_face(&mut _server, port, None);
    wait_for_page(port);

    // With a browser up, /health is 200 and names the engine.
    let (status, report) = health_body(port);
    assert_eq!(status, 200, "{report}");
    assert_eq!(report["status"], json!("ok"), "{report}");
    assert_eq!(report["engine"], json!("wry"), "{report}");
    assert_eq!(report["connected"], json!(true), "{report}");

    let navigated = call(
        port,
        "browser_navigate",
        json!({ "url": "data:text/html,<title>one</title>first" }),
    );
    assert!(navigated["error"].is_null(), "{navigated}");
    assert!(navigated["result"]["isError"] != json!(true), "{navigated}");

    let back = call(port, "browser_navigate_back", json!({}));
    assert!(
        back["error"].is_object(),
        "navigate_back must report the refusal, not a success: {back}"
    );
    let message = back["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("Page.getNavigationHistory"),
        "the refusal must name what the backend cannot do: {message}"
    );

    // Console output is not captured on wry, and the tool says so rather than
    // answering an empty list that reads as a clean console.
    // MUT:console-honest -- let /console answer an empty list on wry and this
    // reads a result where the error should be.
    let console = call(port, "browser_console_messages", json!({}));
    let message = console["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("does not capture console output"),
        "{console}"
    );
}

/// /health says when no browser can be had, without being asked for
/// credentials and without waking anything: with no display the webview
/// cannot come up at all, and the answer is a 503 naming the engine "none".
/// A probe that stops at the listener calls such an engine healthy — which is
/// how a container whose webview had panicked at boot once passed its smoke.
///
/// MUT:health-engine -- let /health answer 200 whatever became of the browser
/// and this never sees the 503.
#[test]
fn health_says_so_when_no_browser_can_be_had() {
    // The premise is that no browser can be had at all. With a display one
    // can, /health stays 200, and the refusal test below covers that case.
    if std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()) {
        eprintln!("skipping: a display is available, so a browser can be had");
        return;
    }
    let (mut _server, port) = Server::start(None);
    wait_face(&mut _server, port, None);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, report) = health_body(port);
        if status == 503 {
            assert_eq!(report["status"], json!("unavailable"), "{report}");
            assert_eq!(report["engine"], json!("none"), "{report}");
            return;
        }
        assert!(status == 200, "unexpected health status {status}: {report}");
        assert!(
            Instant::now() < deadline,
            "health never reported the dead engine: {report}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// A page call sent as early as a node would send it — right after the face
/// answers — comes back within the node's own budget: served, if the boot is
/// quick, or told the browser is still starting. Never a transport failure
/// at the caller's 30 s, which is what a call that waited for the whole boot
/// used to become.
///
/// MUT:boot-wait -- let the debug API wait for the boot unbounded and this
/// call outlives the budget.
#[cfg(feature = "wry-backend")]
#[test]
#[ignore = "needs a display; run with xvfb-run"]
fn a_page_call_during_the_boot_is_answered_within_the_nodes_budget() {
    let (mut _server, port) = Server::start(None);
    wait_face(&mut _server, port, None);
    let began = Instant::now();
    let answer = call(
        port,
        "browser_evaluate",
        json!({ "function": "(() => 6 * 7)()" }),
    );
    let elapsed = began.elapsed();
    assert!(
        elapsed < Duration::from_secs(28),
        "the node gives a call 30 s; this took {elapsed:?}: {answer}"
    );
    let served = answer["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .contains("42");
    let told = answer["error"]["message"]
        .as_str()
        .unwrap_or("")
        .contains("still starting");
    // Seen about once in ten whole-file runs: neither answer, within the
    // budget. The server's own words come along, so the next one is legible.
    let said = std::fs::read_to_string(&_server.1).unwrap_or_default();
    assert!(served || told, "{answer}; the server said: {}", said.trim());
}
