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

struct Server(Child);

impl Server {
    fn start(token: Option<&str>) -> (Self, u16) {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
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
        let child = cmd.spawn().expect("spawn shirabe mcp --http");
        (Self(child), port)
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

fn wait_healthy(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if health(port) == 200 {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("the mcp face never became healthy on :{port}");
}

fn health(port: u16) -> u16 {
    const HEALTH: &str = "GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    exchange(port, HEALTH).map(|r| status_of(&r)).unwrap_or(0)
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
    let (_server, port) = Server::start(None);
    wait_healthy(port);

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
    let (_server, port) = Server::start(Some("s3cret"));
    wait_healthy(port);
    assert_eq!(health(port), 200, "/health is liveness and stays public");
    let (status, _) = post(port, "tools/list", json!({}), 1, None);
    assert_eq!(status, 401, "no credentials must be refused");
    let (status, _) = post(port, "tools/list", json!({}), 1, Some("wrong"));
    assert_eq!(status, 401, "wrong credentials must be refused");
    let (status, list) = post(port, "tools/list", json!({}), 1, Some("s3cret"));
    assert_eq!(status, 200, "with the token: {list}");
    assert!(list["result"]["tools"].is_array(), "{list}");
}
