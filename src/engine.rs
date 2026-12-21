use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{RwLock, mpsc, oneshot};

use crate::lease::{self, TabLease};

use axum::{
    Router,
    extract::{Json, Query, State},
    http::StatusCode,
    response::{IntoResponse, Json as ResponseJson},
    routing::{delete, get, post},
};
use tower_http::{
    compression::CompressionLayer,
    cors::{Any, CorsLayer},
};

const DEBUG_API_VERSION: &str = "0.1.0";
const DEFAULT_VIEWPORT_W: u32 = 1280;
const DEFAULT_VIEWPORT_H: u32 = 720;
const OP_TIMEOUT_SECS: u64 = 30;

// ── resource-guard defaults ───────────────────────────────────────────────
// Rigid by default. Each lock can be loosened (or disabled with 0) through
// the `SHIRABE_*` env namespace, i.e. the MCP server's env configuration.
const IDLE_RECYCLE_SECS: u64 = 300;
const TAB_MEM_LIMIT_MB: u64 = 150;
const FPS_CAP: u32 = 15;

/// How long a browser may sit without a single command before it is recycled.
fn idle_recycle_timeout() -> Duration {
    let secs = std::env::var("SHIRABE_IDLE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(IDLE_RECYCLE_SECS);
    Duration::from_secs(secs)
}

/// Per-tab JS-heap ceiling in bytes (0 disables the check).
fn tab_mem_limit_bytes() -> f64 {
    let mb = std::env::var("SHIRABE_TAB_MEM_LIMIT_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(TAB_MEM_LIMIT_MB);
    mb as f64 * 1024.0 * 1024.0
}

/// Cap on `requestAnimationFrame` callbacks per second (0 disables the cap).
fn fps_cap() -> u32 {
    std::env::var("SHIRABE_FPS_CAP")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(FPS_CAP)
}

/// `SHIRABE_DISABLE_PERF_LOCKS=1|true` turns the memory ceiling and the rAF
/// cap off in one go.
fn perf_locks_enabled() -> bool {
    !std::env::var("SHIRABE_DISABLE_PERF_LOCKS")
        .ok()
        .is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiResponse<T: Serialize> {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl<T: Serialize> ApiResponse<T> {
    fn ok(data: T) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
        }
    }
    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(msg.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HealthResponse {
    status: String,
    version: String,
    api_version: String,
    uptime_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InfoResponse {
    version: String,
    api_version: String,
    dev_port: u16,
    debug_port: u16,
    dist_dir: String,
    package_name: String,
    pid: u32,
    started_at_iso: String,
    uptime_secs: u64,
    browser_connected: bool,
    browser_engine: String,
    viewport: [u32; 2],
    /// Machine-wide concurrent-tab state (see `lease`).
    tabs_cap: usize,
    tabs_used: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    browser_error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct NavigateRequest {
    url: String,
    wait_for: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NavigateResponse {
    url: String,
    title: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ScreenshotParams {
    selector: Option<String>,
    full_page: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScreenshotResponse {
    data: String,
    mime_type: String,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Deserialize)]
struct ClickRequest {
    selector: String,
}

#[derive(Debug, Clone, Deserialize)]
struct TypeRequest {
    selector: String,
    text: String,
    clear_first: Option<bool>,
    submit: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct EvaluateRequest {
    expression: String,
    await_promise: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EvaluateResponse {
    result: serde_json::Value,
    r#type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ConsoleEntry {
    level: String,
    text: String,
    timestamp: String,
    source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConsoleResponse {
    entries: Vec<ConsoleEntry>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct DomQueryParams {
    selector: String,
    attribute: Option<String>,
    /// When true, include a default set of computed styles for the element.
    computed: Option<bool>,
    /// When true, describe every match (not just the first).
    all: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DomNodeResponse {
    tag: Option<String>,
    text: Option<String>,
    html: Option<String>,
    attributes: Option<serde_json::Map<String, serde_json::Value>>,
    visible: Option<bool>,
    count: usize,
    rect: Option<RectResponse>,
    computed: Option<serde_json::Map<String, serde_json::Value>>,
    /// Populated when `all=true`: every matching element (not just the first).
    matches: Option<Vec<DomMatchEntry>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DomMatchEntry {
    tag: Option<String>,
    text: Option<String>,
    html: Option<String>,
    attributes: Option<serde_json::Map<String, serde_json::Value>>,
    visible: Option<bool>,
    rect: Option<RectResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RectResponse {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    children_visible: Option<usize>,
    overflowing: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReadyResponse {
    ready: bool,
    wasm_loaded: bool,
    hydrated: bool,
    url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct PressRequest {
    key: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ScrollRequest {
    selector: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    direction: Option<String>,
    amount: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
struct ResizeRequest {
    width: Option<u32>,
    height: Option<u32>,
    preset: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ViewportResponse {
    width: u32,
    height: u32,
    device_pixel_ratio: f64,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ConsoleQueryParams {
    level: Option<String>,
    source: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ErrorEntry {
    message: String,
    stack: Option<String>,
    r#type: String,
    timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ErrorsResponse {
    errors: Vec<ErrorEntry>,
    unhandled_rejections: Vec<ErrorEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct DragRequest {
    from_selector: String,
    to_selector: String,
    steps: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct A11yQueryParams {
    selector: Option<String>,
    depth: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct A11yNode {
    name: Option<String>,
    role: Option<String>,
    description: Option<String>,
    states: Vec<String>,
    tag: Option<String>,
    children: Vec<A11yNode>,
}

#[derive(Debug, Clone, Deserialize)]
struct BatchRequest {
    operations: Vec<BatchOperation>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
enum BatchOperation {
    #[serde(rename = "navigate")]
    Navigate {
        url: String,
        wait_for: Option<String>,
    },
    #[serde(rename = "screenshot")]
    Screenshot {
        selector: Option<String>,
        full_page: Option<bool>,
        name: Option<String>,
    },
    #[serde(rename = "click")]
    Click { selector: String },
    #[serde(rename = "evaluate")]
    Evaluate { expression: String },
    #[serde(rename = "wait")]
    Wait { ms: u64 },
    #[serde(rename = "scroll")]
    Scroll {
        selector: Option<String>,
        direction: Option<String>,
        amount: Option<f64>,
    },
    #[serde(rename = "resize")]
    Resize {
        width: Option<u32>,
        height: Option<u32>,
        preset: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BatchResult {
    name: String,
    op_type: String,
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct NetworkResource {
    name: String,
    url: String,
    method: Option<String>,
    r#type: String,
    status: Option<u16>,
    duration: f64,
    size: f64,
    failed: Option<String>,
    /// CDP timestamp the request started (not serialized; used to order /network).
    #[serde(skip)]
    started: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NetworkResponse {
    resources: Vec<NetworkResource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PerformanceMetrics {
    dom_content_loaded_ms: Option<f64>,
    dom_complete_ms: Option<f64>,
    load_event_ms: Option<f64>,
    fcp_ms: Option<f64>,
    lcp_ms: Option<f64>,
    cls: Option<f64>,
    dom_nodes: u32,
    js_heap_used_mb: Option<f64>,
    wasm_loaded: bool,
    hydrated: bool,
    timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WebSocketInfo {
    active_count: u32,
    connections: Vec<WebSocketConn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WebSocketConn {
    url: String,
    state: String,
    created_at_ms: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
struct SourceMapRequest {
    stack: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceMapResponse {
    frames: Vec<StackFrame>,
    raw: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StackFrame {
    file: String,
    line: Option<u32>,
    col: Option<u32>,
    func: Option<String>,
    raw: String,
}

// ── Browser command channel ───────────────────────────────────────────────

enum BrowserCommand {
    Navigate {
        url: String,
        wait_for: Option<String>,
        resp: oneshot::Sender<Result<NavigateResponse, String>>,
    },
    Screenshot {
        selector: Option<String>,
        full_page: bool,
        resp: oneshot::Sender<Result<ScreenshotResponse, String>>,
    },
    Click {
        selector: String,
        resp: oneshot::Sender<Result<(), String>>,
    },
    TypeText {
        selector: String,
        text: String,
        clear_first: bool,
        submit: bool,
        resp: oneshot::Sender<Result<(), String>>,
    },
    Evaluate {
        expression: String,
        await_promise: bool,
        resp: oneshot::Sender<Result<EvaluateResponse, String>>,
    },
    DomQuery {
        selector: String,
        attribute: Option<String>,
        /// Fetch a default set of computed styles for the element.
        computed: bool,
        /// Describe every match (not just the first) into `matches`.
        all: bool,
        resp: oneshot::Sender<Result<DomNodeResponse, String>>,
    },
    IsReady {
        resp: oneshot::Sender<Result<ReadyResponse, String>>,
    },
    Press {
        key: String,
        resp: oneshot::Sender<Result<(), String>>,
    },
    Scroll {
        selector: Option<String>,
        x: f64,
        y: f64,
        resp: oneshot::Sender<Result<(), String>>,
    },
    Resize {
        width: u32,
        height: u32,
        resp: oneshot::Sender<Result<(), String>>,
    },
    Viewport {
        resp: oneshot::Sender<Result<ViewportResponse, String>>,
    },
    Drag {
        from_selector: String,
        to_selector: String,
        steps: u32,
        resp: oneshot::Sender<Result<(), String>>,
    },
    A11y {
        selector: Option<String>,
        depth: u32,
        resp: oneshot::Sender<Result<Vec<A11yNode>, String>>,
    },
    Performance {
        resp: oneshot::Sender<Result<PerformanceMetrics, String>>,
    },
    NavigateHistory {
        /// true = back, false = forward
        back: bool,
        resp: oneshot::Sender<Result<(), String>>,
    },
    /// Internal teardown: idle recycle, manual close, or crash recovery.
    /// The dispatch loop exits on this: the CDP path reaps Chrome through
    /// kill_on_drop, the wry path closes its webview first (dropping the
    /// driver alone leaves it alive in the process-wide GTK loop).
    Shutdown,
}

pub(crate) struct BrowserHandle {
    tx: mpsc::Sender<BrowserCommand>,
    connected: Arc<RwLock<bool>>,
}

impl BrowserHandle {
    async fn send(&self, cmd: BrowserCommand) -> Result<(), String> {
        self.tx.send(cmd).await.map_err(|e| e.to_string())
    }
    async fn is_connected(&self) -> bool {
        *self.connected.read().await
    }
    /// Ask the dispatch loop to exit, and return only once it has. The loop
    /// is where teardown runs (Chrome is reaped by kill_on_drop there; the
    /// wry backend closes its webview there), so a caller that starts a
    /// replacement before it has finished hands that replacement a browser
    /// that is still being dismantled. Measured: /browser/close followed at
    /// once by a tool call rebuilt on the old, already-cleared webview and
    /// then waited 25 s for a script reply. Bounded, so a loop that cannot
    /// exit does not hang the caller; it reports disconnected either way.
    async fn shutdown(&self) {
        let _ = self.send(BrowserCommand::Shutdown).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), self.tx.closed()).await;
    }
}

// ── Chromium-based Browser Engine (minimal raw-CDP client) ──────────────────
//
// A small, dependency-light CDP client: launch headless chromium, open its
// devtools websocket, and speak only the handful of CDP domains the debug API
// needs (Page / Runtime / Emulation). Outbound commands carry an `id`; inbound
// messages are dispatched by `id` and **everything else (events) is ignored**.
// Unlike a codegen'd CDP schema — which hard-breaks when Chrome ships a new
// event variant (the failure that killed chromiumoxide on Chrome ≥147) — this
// stays compatible across Chrome versions by construction: unknown events are
// dropped, never deserialized into a closed enum.
/// Anti-detection JS injected into every page before any site script runs.
/// Patches the most common headless-detection vectors.
const STEALTH_JS: &str = r#"
// Patch navigator.webdriver
Object.defineProperty(navigator, 'webdriver', { get: () => undefined });

// Restore window.chrome (headless removes it)
if (!window.chrome) {
    window.chrome = { runtime: {}, loadTimes: function(){}, csi: function(){} };
}

// Override permissions query for 'notifications' (headless returns 'denied')
const origQuery = window.navigator.permissions.query;
window.navigator.permissions.query = (parameters) =>
    parameters.name === 'notifications'
        ? Promise.resolve({ state: Notification.permission })
        : origQuery(parameters);

// Fake plugins array (headless has empty plugins)
Object.defineProperty(navigator, 'plugins', {
    get: () => [1, 2, 3, 4, 5],
});

// Fake languages (headless sometimes has empty languages)
Object.defineProperty(navigator, 'languages', {
    get: () => ['en-US', 'en'],
});
"#;

/// Performance lock injected into every page: throttles `requestAnimationFrame`
/// to the shirabe fps cap (default 15 fps, `SHIRABE_FPS_CAP`). Callbacks are
/// coalesced into at most one flush per throttle window, so a runaway
/// animation loop can't burn the CPU while the page is being automated. It
/// also serves as the *only* working rAF in environments where the native one
/// never fires (e.g. headless Chromium on `data:` documents).
fn perf_lock_js(fps: u32) -> String {
    format!(
        r#"(function () {{
    const CAP_MS = 1000 / {fps};
    const pending = new Map();
    let nextId = 0;
    let lastFire = 0;
    let timer = null;
    window.requestAnimationFrame = function (cb) {{
        const id = ++nextId;
        pending.set(id, cb);
        const now = performance.now();
        const wait = Math.max(0, CAP_MS - (now - lastFire));
        if (timer === null) {{
            timer = setTimeout(function () {{
                timer = null;
                lastFire = performance.now();
                const batch = Array.from(pending.values());
                pending.clear();
                for (const fn of batch) {{ try {{ fn(lastFire); }} catch (e) {{}} }}
            }}, wait);
        }}
        return id;
    }};
    window.cancelAnimationFrame = function (id) {{ pending.delete(id); }};
}})();"#
    )
}

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

const DEVTOOLS_POLL: Duration = Duration::from_millis(200);
// Chrome in --single-process needs 8-10s for devtools, 30s for operations.
const DEVTOOLS_TIMEOUT: Duration = Duration::from_secs(20);
const CMD_TIMEOUT: Duration = Duration::from_secs(30);

// ── CDP client core ──────────────────────────────────────────────────────

#[derive(Clone)]
struct CdpClient {
    inner: Arc<CdpInner>,
}

struct CdpInner {
    outbox: mpsc::UnboundedSender<String>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    next_id: AtomicU64,
}

impl CdpClient {
    fn new(outbox: mpsc::UnboundedSender<String>) -> Self {
        Self {
            inner: Arc::new(CdpInner {
                outbox,
                pending: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(0),
            }),
        }
    }

    /// Send a CDP command and await its response (correlated by id).
    async fn command(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let payload = json!({ "id": id, "method": method, "params": params });
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);
        let raw = serde_json::to_string(&payload).map_err(|e| format!("cdp encode: {e}"))?;
        self.inner
            .outbox
            .send(raw)
            .map_err(|_| "cdp writer closed".to_string())?;
        let result = match tokio::time::timeout(CMD_TIMEOUT, rx).await {
            Ok(Ok(v)) => v?,
            Ok(Err(_)) => return Err("cdp response channel closed".into()),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                return Err(format!("cdp command '{method}' timed out"));
            }
        };
        Ok(result)
    }

    /// `Runtime.evaluate` with `returnByValue`; returns the JS value (or the
    /// exception message on throw). The workhorse — most cmd_* below are
    /// thin wrappers over this.
    async fn evaluate(&self, expression: &str) -> Result<Value, String> {
        let resp = self
            .command(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                    "userGesture": true,
                }),
            )
            .await?;
        if let Some(exc) = resp.get("exceptionDetails") {
            let msg = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(|d| d.as_str())
                .or_else(|| exc.get("text").and_then(|t| t.as_str()))
                .unwrap_or("runtime exception");
            return Err(msg.to_string());
        }
        let result = resp.get("result").cloned().unwrap_or(Value::Null);
        Ok(result.get("value").cloned().unwrap_or(Value::Null))
    }
}

// ── event/payload helpers ────────────────────────────────────────────────

/// Render a CDP `RemoteObject` (e.g. a `console.log` argument) to a string.
fn remote_object_text(o: &Value) -> String {
    if let Some(val) = o.get("value") {
        match val {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    } else if let Some(d) = o.get("description").and_then(|d| d.as_str()) {
        d.to_string()
    } else if let Some(t) = o.get("type").and_then(|t| t.as_str()) {
        format!("[{t}]")
    } else {
        String::new()
    }
}

/// Convert a CDP timestamp to an RFC3339 string; falls back to "now" if
/// absent. CDP emits some timestamps in seconds-since-epoch and others in
/// milliseconds-since-epoch (the Runtime.consoleAPICalled/exceptionThrown
/// ones are ms); auto-detect so both render sanely.
fn cdp_ts(ts: Option<f64>) -> String {
    let raw = match ts {
        Some(t) => t,
        None => return chrono::Utc::now().to_rfc3339(),
    };
    let secs = if raw > 4_000_000_000.0 {
        raw / 1000.0
    } else {
        raw
    };
    let whole = secs.floor() as i64;
    let nanos = ((secs - secs.floor()) * 1e9) as u32;
    chrono::DateTime::from_timestamp(whole, nanos)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339())
}

/// Keep a buffer bounded so a chatty page can't grow it without limit.
fn truncate_vec<T>(v: &mut Vec<T>, cap: usize) {
    if v.len() > cap {
        v.drain(0..v.len() - cap);
    }
}

/// Same idea for the network/websocket capture maps (evict arbitrary
/// entries once over the cap — order isn't load-bearing for the snapshot).
fn cap_map<K: std::hash::Hash + Eq + Clone, V>(m: &mut HashMap<K, V>, cap: usize) {
    while m.len() > cap {
        let k = match m.keys().next().cloned() {
            Some(k) => k,
            None => break,
        };
        m.remove(&k);
    }
}

// ── launch + connect ─────────────────────────────────────────────────────

/// Tunables for a browser spawn. Defaults are the rigid resource locks
/// (tab cap, idle recycle, memory ceiling, fps cap) from the `SHIRABE_*` env
/// namespace; `tab_override` is the one per-spawn knob.
#[derive(Debug, Clone, Default)]
pub(super) struct SpawnOptions {
    /// Optional proxy server for Chrome (e.g. "http://localhost:7890").
    pub proxy: Option<String>,
    /// Bypass the machine-wide tab cap (SHIRABE_MAX_TABS, default 3).
    pub tab_override: bool,
    /// Persistent profile directory. None keeps every browser on a scratch
    /// profile that dies with the process (the historical behaviour); a path
    /// pins cookies and storage so a later browser on the same directory
    /// resumes the same logins. Resolve it through profile_dir_for.
    pub profile_dir: Option<PathBuf>,
    /// Attach to an already-running browser instead of spawning one. See
    /// DebugServerConfig::connect.
    pub connect: Option<String>,
}

/// Who owns a browser profile.
///
/// The split is a policy, not a naming convention: a workspace profile is
/// poolable and may be reclaimed when idle, while a user profile holds a
/// person's own logins and must never be taken away implicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerKind {
    Workspace,
    User,
}

impl OwnerKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            OwnerKind::Workspace => "workspace",
            OwnerKind::User => "user",
        }
    }
}

/// Reject anything that could escape the profile root: the owner id names a
/// directory, so it is restricted to a conservative alphabet.
pub(crate) fn valid_owner_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// <root>/profiles/<workspace|user>/<owner_id>.
///
/// Returns None for an invalid owner id -- callers must refuse the request
/// rather than fall back to a shared directory.
pub(crate) fn profile_dir_for(root: &Path, kind: OwnerKind, owner_id: &str) -> Option<PathBuf> {
    if !valid_owner_id(owner_id) {
        return None;
    }
    Some(root.join("profiles").join(kind.as_str()).join(owner_id))
}

/// How a `SHIRABE_PROFILE_DIR` value is to be read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProfileSpec {
    /// A directory to use as it stands.
    Plain(PathBuf),
    /// `<root>:<workspace|user>:<owner_id>`, resolved per owner.
    Derived {
        root: PathBuf,
        kind: OwnerKind,
        owner: String,
    },
}

/// Read one `SHIRABE_PROFILE_DIR` value.
///
/// Any value with a colon is the derived form, so a mistyped one (a missing
/// kind, an unknown kind, a missing owner) is refused rather than taken for a
/// path: silently putting two owners on one profile would hand one owner's
/// logins to the other. The one exception is a Windows drive letter, and it is
/// only a prefix: `C:\profiles` is a path (not a root named `C`), while
/// `C:\data:workspace:team-1` is the derived form with the root `C:\data`.
pub(crate) fn parse_profile_dir(raw: &str, windows: bool) -> Result<ProfileSpec, String> {
    let bytes = raw.as_bytes();
    // A drive letter is a prefix, not a statement about the rest: after it the
    // value is read exactly like any other. So C:\profiles is a path, and
    // C:\data:workspace:team-1 is the derived form with the root C:\data. (The
    // first version exempted the whole value, which silently dropped the
    // per-owner split for every Windows root that was not a UNC path.)
    let drive = windows && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let (prefix, rest) = if drive {
        let (head, tail) = raw.split_at(2);
        (head, tail)
    } else {
        ("", raw)
    };
    if !rest.contains(':') {
        return Ok(ProfileSpec::Plain(PathBuf::from(raw)));
    }
    let mut parts = rest.splitn(3, ':');
    let root = format!("{prefix}{}", parts.next().unwrap_or_default());
    let kind = match parts.next() {
        Some("workspace") => OwnerKind::Workspace,
        Some("user") => OwnerKind::User,
        Some(other) => {
            return Err(format!(
                "SHIRABE_PROFILE_DIR: unknown owner kind {other:?} (workspace | user)"
            ));
        }
        None => unreachable!("a value with a colon has a first field"),
    };
    Ok(ProfileSpec::Derived {
        root: PathBuf::from(root),
        kind,
        owner: parts.next().unwrap_or_default().to_string(),
    })
}

pub(crate) fn profile_dir_from_env() -> Result<Option<PathBuf>, String> {
    let Some(raw) = std::env::var_os("SHIRABE_PROFILE_DIR") else {
        return Ok(None);
    };
    match parse_profile_dir(&raw.to_string_lossy(), cfg!(windows))? {
        ProfileSpec::Plain(dir) => Ok(Some(dir)),
        ProfileSpec::Derived { root, kind, owner } => profile_dir_for(&root, kind, &owner)
            .map(Some)
            .ok_or_else(|| {
                "SHIRABE_PROFILE_DIR: the owner id may only use letters, digits, '_' and '-' (1..=64)"
                    .to_string()
            }),
    }
}

pub(super) async fn spawn_browser(
    base_url: String,
    _initial_url: Option<String>,
    console_log: Arc<RwLock<Vec<ConsoleEntry>>>,
    errors: Arc<RwLock<Vec<ErrorEntry>>>,
    network: Arc<RwLock<HashMap<String, NetworkResource>>>,
    websockets: Arc<RwLock<HashMap<String, WebSocketConn>>>,
    opts: SpawnOptions,
) -> Result<BrowserHandle, String> {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<BrowserCommand>(64);
    let connected = Arc::new(RwLock::new(false));
    // Idle watchdog input: bumped by the dispatch loop on every command.
    let last_activity = Arc::new(Mutex::new(Instant::now()));

    // Resource guard: every browser shirabe *starts* occupies a slot in the
    // machine-wide tab lease (SHIRABE_MAX_TABS, default 3); denied unless the
    // caller explicitly overrides the cap. Attaching takes no slot: the
    // browser (and its tab) belongs to whoever started it.
    let attach = opts.connect.clone();
    let lease = match attach.is_some() {
        true => None,
        false => Some(TabLease::acquire(opts.tab_override)?),
    };

    // The wry backend has no browser binary, no devtools socket and no child
    // process: everything below this branch (resolve, port picking, CDP) is
    // Chromium choreography. The lease, the dispatch loop and the idle
    // watchdog above and below are shared by both.
    #[cfg(feature = "wry-backend")]
    if matches!(
        crate::backend::Backend::from_env(),
        crate::backend::Backend::Wry
    ) {
        let Some(lease) = lease else {
            return Err("SHIRABE_BACKEND=wry cannot attach to an existing browser".to_string());
        };
        return spawn_wry(
            opts,
            cmd_tx,
            cmd_rx,
            connected,
            last_activity,
            lease,
            base_url,
        )
        .await;
    }
    // Selected without the feature: refuse. Falling through would spawn a
    // Chromium and report success, which is the one outcome a caller who
    // asked for wry must never get.
    #[cfg(not(feature = "wry-backend"))]
    if matches!(
        crate::backend::Backend::from_env(),
        crate::backend::Backend::Wry
    ) {
        drop(lease);
        return Err(
            "SHIRABE_BACKEND=wry was requested but this build has no wry-backend feature; \
             rebuild with --features wry-backend"
                .to_string(),
        );
    }

    // pick_free_port hands Chromium a port number through a TOCTOU window
    // (bind :0 → drop → Chrome rebinds); a sibling that grabs the port in
    // between leaves devtools dead. Detect that (devtools never answers)
    // and retry on a fresh port instead of failing the spawn outright.
    // kill_on_drop reaps the lost-race child when the loop iteration's
    // binding goes out of scope.
    // Two ways to get a browser: attach to one that already runs (rule 10.6
    // asks for that first) or start our own. The tuple shape keeps the rest of
    // this function identical for both: in attach mode there is no child to
    // reap and no devtools port of ours to close.
    let (child, port, ws_url): (Option<Child>, Option<u16>, String) = if let Some(endpoint) =
        attach.clone()
    {
        (None, None, attach_ws_url(&endpoint).await?)
    } else {
        let exe = resolve_executable_blocking().await?;

        let mut last_err = None;
        let mut outcome = None;
        for _ in 0..3 {
            let port = pick_free_port().ok_or_else(|| "no free port for devtools".to_string())?;
            let child: Child = {
                // Try normal multi-process mode first for best stability.
                // Single-process is a fallback for sandboxed envs where fork is blocked.
                // Honour the SHIRABE_* namespace; the legacy TAIRITSU_SINGLE_PROCESS
                // name is still accepted for backwards compatibility.
                let use_single_process = std::env::var("SHIRABE_SINGLE_PROCESS").is_ok()
                    || std::env::var("TAIRITSU_SINGLE_PROCESS").is_ok();
                let mut args = vec![
                    "--headless=new".to_string(),
                    "--no-sandbox".to_string(),
                    "--disable-gpu".to_string(),
                    "--no-first-run".to_string(),
                    format!("--remote-debugging-port={port}"),
                    format!("--window-size={DEFAULT_VIEWPORT_W},{DEFAULT_VIEWPORT_H}"),
                ];
                if use_single_process {
                    args.push("--no-zygote".to_string());
                    args.push("--single-process".to_string());
                }
                if let Some(ref p) = opts.proxy {
                    args.push(format!("--proxy-server={p}"));
                }
                // A pinned profile keeps cookies and storage across browsers;
                // without it every spawn starts from a scratch directory, so a
                // re-open could never resume a login.
                if let Some(ref dir) = opts.profile_dir {
                    args.push(format!("--user-data-dir={}", dir.display()));
                }
                args.push(base_url.clone());
                Command::new(&exe)
                    .args(&args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| format!("failed to launch chrome ({exe}): {e}"))?
            };

            // Wait for the devtools HTTP endpoint, then read the browser ws URL.
            match wait_for_devtools(port).await {
                Ok(url) => {
                    outcome = Some((child, port, url));
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    continue; // drop reaps the child; a fresh port next round
                }
            }
        }
        outcome
            .map(|(child, port, url)| (Some(child), Some(port), url))
            .ok_or_else(|| {
                format!(
                    "devtools never answered on 3 fresh ports — last error: {}",
                    last_err.unwrap_or_else(|| "unknown".into())
                )
            })?
    };

    let (ws, _resp) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .map_err(|e| format!("devtools ws connect failed: {e}"))?;
    tracing::info!("Debug browser connected (chromium raw-CDP)");

    let (mut sink, mut stream) = ws.split();
    let (outbox, mut inbox) = mpsc::unbounded_channel::<String>();
    let client = CdpClient::new(outbox);
    // A local close signal: in attach mode a teardown must drop the
    // connection without killing the browser, and nothing in the spawned
    // browser's own lifecycle closes this socket for us.
    let (ws_close_tx, ws_close_rx) = mpsc::unbounded_channel::<()>();

    // Writer: drain outbound JSON → ws sink.
    let ws_close_tx = ws_close_tx;
    tokio::spawn(async move {
        while let Some(raw) = inbox.recv().await {
            if sink.send(Message::Text(raw.into())).await.is_err() {
                break;
            }
        }
        let _ = sink.send(Message::Close(None)).await;
    });

    // Reader: dispatch command responses by id; capture the few events we
    // actually need (console output + uncaught exceptions); ignore
    // everything else. Handling known events while dropping unknown ones
    // is precisely what keeps this client skew-proof across Chrome
    // versions — a brand-new event variant never crashes the deserializer.
    let pending = client.inner.clone();
    let conn_reader = connected.clone();
    let console_buf = console_log;
    let error_buf = errors;
    let network_buf = network;
    let ws_buf = websockets;
    // On a disconnect the reader signals the dispatch loop to exit so Chrome
    // is reaped immediately (it crashed, was killed, or was told to shut
    // down) — not just when the last BrowserHandle is dropped.
    let shutdown_tx = cmd_tx.clone();
    let mut ws_close_rx = ws_close_rx;
    tokio::spawn(async move {
        loop {
            let text = tokio::select! {
                msg = stream.next() => match msg {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Ping(_))) => continue, // auto-ponged by the runtime
                    Some(Ok(_)) => continue,
                    Some(Err(_)) => break,
                    None => break,
                },
                _ = ws_close_rx.recv() => break,
            };
            let v: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue, // not JSON / partial — ignore
            };
            // Command response — resolve by id.
            if let Some(id) = v.get("id").and_then(|i| i.as_u64()) {
                if let Some(tx) = pending.pending.lock().await.remove(&id) {
                    let result = if let Some(err) = v.get("error") {
                        Err(err
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("cdp error")
                            .to_string())
                    } else {
                        Ok(v.get("result").cloned().unwrap_or(Value::Null))
                    };
                    let _ = tx.send(result);
                }
                continue;
            }
            // Event — handle the ones we need, ignore the rest.
            let method = match v.get("method").and_then(|m| m.as_str()) {
                Some(m) => m,
                None => continue,
            };
            match method {
                "Runtime.consoleAPICalled" => {
                    if let Some(p) = v.get("params") {
                        let level = p
                            .get("type")
                            .and_then(|t| t.as_str())
                            .unwrap_or("log")
                            .to_string();
                        let text = p
                            .get("args")
                            .and_then(|a| a.as_array())
                            .map(|args| {
                                args.iter()
                                    .map(remote_object_text)
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            })
                            .unwrap_or_default();
                        let mut buf = console_buf.write().await;
                        buf.push(ConsoleEntry {
                            level,
                            text,
                            timestamp: cdp_ts(p.get("timestamp").and_then(|t| t.as_f64())),
                            source: Some("runtime".into()),
                        });
                        truncate_vec(&mut buf, 500);
                    }
                }
                "Runtime.exceptionThrown" => {
                    if let Some(ed) = v.get("params").and_then(|p| p.get("exceptionDetails")) {
                        let message = ed
                            .get("exception")
                            .and_then(|e| e.get("description"))
                            .and_then(|d| d.as_str())
                            .or_else(|| ed.get("text").and_then(|t| t.as_str()))
                            .unwrap_or("uncaught exception")
                            .to_string();
                        let stack = ed
                            .get("stackTrace")
                            .and_then(|s| s.get("callFrames"))
                            .and_then(|f| f.as_array())
                            .map(|frames| {
                                frames
                                    .iter()
                                    .map(|f| {
                                        let fn_ = f
                                            .get("functionName")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or("<anon>");
                                        let url =
                                            f.get("url").and_then(|x| x.as_str()).unwrap_or("");
                                        let ln = f
                                            .get("lineNumber")
                                            .and_then(|x| x.as_i64())
                                            .unwrap_or(0);
                                        let co = f
                                            .get("columnNumber")
                                            .and_then(|x| x.as_i64())
                                            .unwrap_or(0);
                                        format!("    at {fn_} ({url}:{ln}:{co})")
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            });
                        let mut buf = error_buf.write().await;
                        buf.push(ErrorEntry {
                            message,
                            stack,
                            r#type: "exception".into(),
                            timestamp: cdp_ts(
                                v.get("params")
                                    .and_then(|p| p.get("timestamp"))
                                    .and_then(|t| t.as_f64()),
                            ),
                        });
                        truncate_vec(&mut buf, 500);
                    }
                }
                // Network request lifecycle → /network buffer (real CDP
                // capture, replacing the old performance-API polyfill).
                "Network.requestWillBeSent" => {
                    if let Some(p) = v.get("params") {
                        if let Some(id) = p.get("requestId").and_then(|x| x.as_str()) {
                            let req = p.get("request");
                            let url = req
                                .and_then(|r| r.get("url"))
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            let method = req
                                .and_then(|r| r.get("method"))
                                .and_then(|x| x.as_str())
                                .map(String::from);
                            let typ = p
                                .get("type")
                                .and_then(|x| x.as_str())
                                .unwrap_or("Other")
                                .to_string();
                            let started =
                                p.get("timestamp").and_then(|t| t.as_f64()).unwrap_or(0.0);
                            let mut buf = network_buf.write().await;
                            buf.insert(
                                id.to_string(),
                                NetworkResource {
                                    name: url.clone(),
                                    url,
                                    method,
                                    r#type: typ,
                                    status: None,
                                    duration: 0.0,
                                    size: 0.0,
                                    failed: None,
                                    started,
                                },
                            );
                            cap_map(&mut buf, 300);
                        }
                    }
                }
                "Network.responseReceived" => {
                    if let Some(p) = v.get("params") {
                        if let Some(id) = p.get("requestId").and_then(|x| x.as_str()) {
                            let mut buf = network_buf.write().await;
                            if let Some(entry) = buf.get_mut(id) {
                                if let Some(resp) = p.get("response") {
                                    entry.status = resp
                                        .get("status")
                                        .and_then(|s| s.as_u64())
                                        .map(|s| s as u16);
                                    if let Some(mt) = resp.get("mimeType").and_then(|x| x.as_str())
                                    {
                                        entry.r#type = mt.to_string();
                                    }
                                }
                            }
                        }
                    }
                }
                "Network.loadingFinished" => {
                    if let Some(p) = v.get("params") {
                        if let Some(id) = p.get("requestId").and_then(|x| x.as_str()) {
                            let finished_ts =
                                p.get("timestamp").and_then(|t| t.as_f64()).unwrap_or(0.0);
                            let size = p
                                .get("encodedDataLength")
                                .and_then(|x| x.as_f64())
                                .unwrap_or(0.0);
                            let mut buf = network_buf.write().await;
                            if let Some(entry) = buf.get_mut(id) {
                                entry.size = size;
                                entry.duration = (finished_ts - entry.started).max(0.0);
                            }
                        }
                    }
                }
                "Network.loadingFailed" => {
                    if let Some(p) = v.get("params") {
                        if let Some(id) = p.get("requestId").and_then(|x| x.as_str()) {
                            let err = p
                                .get("errorText")
                                .and_then(|x| x.as_str())
                                .unwrap_or("failed")
                                .to_string();
                            let mut buf = network_buf.write().await;
                            if let Some(entry) = buf.get_mut(id) {
                                entry.failed = Some(err);
                            }
                        }
                    }
                }
                // WebSocket lifecycle → /websocket buffer (real CDP capture,
                // replacing the old app-side _wsTracker polyfill).
                "Network.webSocketCreated" => {
                    if let Some(p) = v.get("params") {
                        if let Some(id) = p.get("requestId").and_then(|x| x.as_str()) {
                            let url = p
                                .get("url")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            let ts = p.get("timestamp").and_then(|t| t.as_f64());
                            let mut buf = ws_buf.write().await;
                            buf.insert(
                                id.to_string(),
                                WebSocketConn {
                                    url,
                                    state: "connecting".into(),
                                    created_at_ms: ts,
                                },
                            );
                            cap_map(&mut buf, 100);
                        }
                    }
                }
                "Network.webSocketHandshakeResponseReceived" => {
                    if let Some(p) = v.get("params") {
                        if let Some(id) = p.get("requestId").and_then(|x| x.as_str()) {
                            let mut buf = ws_buf.write().await;
                            if let Some(c) = buf.get_mut(id) {
                                c.state = "open".into();
                            }
                        }
                    }
                }
                "Network.webSocketClosed" => {
                    if let Some(p) = v.get("params") {
                        if let Some(id) = p.get("requestId").and_then(|x| x.as_str()) {
                            let mut buf = ws_buf.write().await;
                            if let Some(c) = buf.get_mut(id) {
                                c.state = "closed".into();
                            }
                        }
                    }
                }
                _ => {} // unknown event — deliberately ignored (skew-proof)
            }
        }
        *conn_reader.write().await = false;
        // Chrome's WebSocket closed — it crashed or was killed.
        // Signal the dispatch loop to exit and reap the child; a stale
        // BrowserHandle then reports disconnected and is lazily restarted.
        let _ = shutdown_tx.send(BrowserCommand::Shutdown).await;
        tracing::warn!("Chrome WebSocket disconnected — browser lost");
    });

    // Enable the domains we use — with short timeout so we don't block
    // for 60s if Chrome is unresponsive in a constrained environment.
    let init_timeout = Duration::from_secs(5);
    let page_ok =
        tokio::time::timeout(init_timeout, client.command("Page.enable", json!({}))).await;
    if page_ok.is_err() {
        tracing::warn!("Page.enable timed out — Chrome may be unstable in this environment");
    }
    let _ = tokio::time::timeout(init_timeout, client.command("Runtime.enable", json!({}))).await;
    let _ = tokio::time::timeout(init_timeout, client.command("Network.enable", json!({}))).await;

    // Verify Chrome is actually responsive with a simple evaluate.
    let ping = tokio::time::timeout(Duration::from_secs(3), client.evaluate("1+1")).await;
    match ping {
        Ok(Ok(val)) if val.as_u64() == Some(2) => {
            tracing::info!("Chrome CDP verified responsive");
        }
        _ => {
            tracing::warn!("Chrome CDP not responsive — browser operations may fail");
            // Don't return error — let the server start; user can retry.
        }
    }

    // Anti-detection: inject stealth script before any page script runs.
    // This patches navigator.webdriver, window.chrome, permissions API,
    // plugins, and other telltale signs of headless automation.
    let _ = client
        .command(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({
                "source": STEALTH_JS
            }),
        )
        .await;

    // Performance locks: throttle requestAnimationFrame to the fps cap on
    // every future document AND on the already-loaded page.
    let locks_enabled = perf_locks_enabled();
    let fps = fps_cap();
    if locks_enabled && fps > 0 {
        let lock_js = perf_lock_js(fps);
        let _ = client
            .command(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": lock_js.clone() }),
            )
            .await;
        let _ = client.evaluate(&lock_js).await;
        tracing::info!("Perf locks active: rAF capped at {fps} fps");
    }

    *connected.write().await = true;

    // Resource-guard watchdog: refreshes the tab-lease heartbeat every 2s,
    // recycles the browser after the idle timeout, and force-crashes the tab
    // when its JS heap exceeds the per-tab ceiling (default 150 MiB).
    let idle_timeout = idle_recycle_timeout();
    let mem_limit = tab_mem_limit_bytes();
    let watch_lease: Option<TabLease> = lease.clone();
    let watch_activity = last_activity.clone();
    let watch_client = client.clone();
    let watch_tx = cmd_tx.clone();
    let watch_attach = attach.is_some();
    tokio::spawn(async move {
        loop {
            if !watchdog_tick(&watch_tx, Duration::from_secs(2)).await {
                break;
            }
            if let Some(lease) = watch_lease.as_ref() {
                lease.refresh();
            }
            // An attached browser belongs to whoever started it: shirabe
            // never recycles it for idling and never crashes its page for
            // memory — both are the owner's calls, not the attachee's.
            if watch_attach {
                continue;
            }
            if should_recycle(true, watch_activity.lock().await.elapsed(), idle_timeout) {
                tracing::info!("Browser idle for {idle_timeout:?} — recycling");
                let _ = watch_tx.send(BrowserCommand::Shutdown).await;
                break;
            }
            if locks_enabled && mem_limit > 0.0 {
                let used = watch_client
                    .evaluate("performance.memory.usedJSHeapSize")
                    .await
                    .ok()
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                if used > mem_limit {
                    tracing::warn!(
                        "Tab JS heap {:.1} MiB exceeds {:.0} MiB ceiling — crashing tab",
                        used / 1048576.0,
                        mem_limit / 1048576.0
                    );
                    let _ = watch_client.command("Page.crash", json!({})).await;
                    break; // ws closes → reader reaps Chrome via Shutdown
                }
            }
        }
    });

    // Per-command dispatch loop. Holds the child so chrome is reaped when
    // the loop exits (Shutdown / disconnect / all handles dropped).
    tokio::spawn(async move {
        // One driver for the whole loop: the CDP client is cheap to clone and
        // the wry driver is shared behind an Arc, so both dispatch through the
        // same two-method seam.
        let client = std::sync::Arc::new(PageDriver::Cdp(client));
        while let Some(cmd) = cmd_rx.recv().await {
            *last_activity.lock().await = Instant::now();
            if matches!(cmd, BrowserCommand::Shutdown) {
                // Prefer a graceful `Browser.close` on the browser-level
                // devtools socket: it makes the whole Chromium process tree
                // exit, whereas killing only the main process orphans the
                // renderer/gpu/network children on Windows. Falls back to
                // kill_on_drop when Chrome is already unreachable.
                if let Some(port) = port {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(8), graceful_browser_close(port))
                            .await;
                } else {
                    // Attach mode: the browser belongs to whoever started
                    // it. Drop our own connection (the reader task ends and
                    // marks us disconnected); the next tool call re-attaches.
                    // The send is also the lifetime anchor: dropping this
                    // clone would close the channel the moment spawn_browser
                    // returns, and the attach arm would be dead on arrival.
                    let _ = ws_close_tx.send(());
                }
                break;
            }
            let c = std::sync::Arc::clone(&client);
            tokio::spawn(async move {
                dispatch_command(c.as_ref(), cmd).await;
            });
        }
        drop(child); // kill_on_drop reaps chrome here.
        drop(lease); // release the tab slot exactly when the browser dies.
    });

    Ok(BrowserHandle {
        tx: cmd_tx,
        connected,
    })
}

/// The `/json/version` URL for an attach target.
///
/// The value is either a devtools HTTP endpoint ("http://127.0.0.1:9222") or an
/// already-resolved browser WebSocket URL ("ws://..."). A WebSocket URL is used
/// as given (None); otherwise the version endpoint is built from the origin,
/// so a trailing slash, a json/version path or a bare host:port all resolve the
/// same way. Anything else is refused with the reason: falling back to spawning
/// would hide a typo in the endpoint the caller asked to attach to.
pub(super) fn attach_version_url(endpoint: &str) -> Result<Option<String>, String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err("connect: the browser endpoint is empty".to_string());
    }
    if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        return Ok(None);
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let rest = with_scheme
        .split_once("://")
        .map(|(_, rest)| rest)
        .ok_or_else(|| format!("connect: {endpoint} has no scheme"))?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, path.trim_matches('/')),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("connect: {endpoint} names no host"));
    }
    let version_path = if path.is_empty() {
        "json/version".to_string()
    } else if path.ends_with("json/version") {
        path.to_string()
    } else {
        format!("{path}/json/version")
    };
    Ok(Some(format!("http://{authority}/{version_path}")))
}

/// Resolve an attach target to a page WebSocket URL to connect to.
///
/// A direct ws:// value is used as given. An HTTP endpoint is probed through
/// its target list: the browser-level socket that /json/version hands out
/// only serves Target.*/Browser.* - Page.navigate on it answers "wasn't
/// found" - so the first page target in the list is the one this run reuses.
async fn attach_ws_url(endpoint: &str) -> Result<String, String> {
    if endpoint.trim().starts_with("ws://") || endpoint.trim().starts_with("wss://") {
        return Ok(endpoint.trim().to_string());
    }
    let base = attach_version_url(endpoint)?
        .ok_or_else(|| "connect: the endpoint resolved to itself".to_string())?;
    let list_url = base
        .split_once("/json/")
        .map(|(origin, _)| format!("{origin}/json/list"))
        .unwrap_or_else(|| base.clone());
    // DevTools endpoints live on loopback; a proxy env var (HTTP(S)_PROXY)
    // must never intercept them — no_proxy() disables every proxy
    // source, so the request reaches the endpoint exactly as written, which
    // is also why --connect targets beyond a proxy are out of scope here.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let body = tokio::time::timeout(Duration::from_secs(5), async {
        let response = client.get(&list_url).send().await?;
        response.text().await
    })
    .await
    .map_err(|_| format!("connect: {list_url} timed out after 5s"))?
    .map_err(|e: reqwest::Error| format!("connect: {list_url} failed: {e}"))?;
    let targets: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("connect: {list_url} is not JSON: {e}"))?;
    pick_page_target(&targets, &list_url)
}

/// The page a run reuses: the first `type=page` target that carries a
/// WebSocket URL. Non-page targets and socketless pages are skipped, so a
/// browser_ui entry or a socketless page in front never wins.
pub(super) fn pick_page_target(
    targets: &serde_json::Value,
    list_url: &str,
) -> Result<String, String> {
    targets
        .as_array()
        .and_then(|list| {
            list.iter()
                .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
                .find_map(|t| t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()))
                .map(|s| s.to_string())
        })
        .ok_or_else(|| format!("connect: {list_url} lists no page to reuse"))
}

/// The label `/info` reports for the backend this process drives.
/// The label a selected backend reports: what this build was asked to drive,
/// feature or no feature. A process that asked for wry on a build without the
/// feature cannot come up at all, and reading it as "chromium" here let
/// /console fall through to an empty list for it — the shape the refusal
/// exists to remove, one build flag away (a reviewer built --features mcp
/// alone). MUT:backend-label -- map Wry elsewhere, or Auto to something that
/// is not "chromium", and the label test fails.
fn backend_label_for(selected: crate::backend::Backend) -> &'static str {
    match selected {
        crate::backend::Backend::Wry => "wry",
        crate::backend::Backend::Chrome => "chrome",
        crate::backend::Backend::Chromium => "chromium",
        crate::backend::Backend::Edge => "edge",
        crate::backend::Backend::Firefox => "firefox",
        crate::backend::Backend::Servo => "servo",
        _ => "chromium",
    }
}

fn active_backend_label() -> String {
    backend_label_for(crate::backend::Backend::from_env()).to_string()
}

/// Whether a watchdog recycles the browser now. Only a browser that is up can
/// be idle: while it is still starting the clock has no meaning yet. With a
/// short timeout and a slow boot the wry watchdog, which runs from the moment
/// the lease is taken, shut the browser down the moment it came up (measured
/// by the idle test on a loaded host: 1 s timeout, 30 s boot, never connected).
fn should_recycle(connected: bool, idle_for: Duration, idle_timeout: Duration) -> bool {
    connected && !idle_timeout.is_zero() && idle_for >= idle_timeout
}

/// One watchdog interval, or an early return: false once the dispatch loop
/// has dropped its receiver, i.e. the browser this watchdog belongs to is
/// gone. Both backends go through here. A watchdog that outlives its browser
/// keeps refreshing the tab lease, and refresh() re-inserts a missing entry:
/// the slot the loop just released would be pinned until the next recycle.
/// No machine that runs these tests has a Chromium for the CDP watchdog, so
/// its use of this is pinned here rather than through a browser.
async fn watchdog_tick(tx: &mpsc::Sender<BrowserCommand>, every: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(every) => true,
        _ = tx.closed() => false,
    }
}

/// Spawn the wry (WebKitGTK) driver and serve commands from it.
///
/// Everything the Chromium path does around the browser — resolve the
/// executable, pick a devtools port, wait for it, connect the websocket — has
/// no counterpart here: the webview lives in this process. What is kept is
/// what callers depend on: the machine-wide lease, the idle watchdog and the
/// per-command dispatch loop.
#[cfg(feature = "wry-backend")]
#[allow(clippy::too_many_arguments)]
async fn spawn_wry(
    opts: SpawnOptions,
    cmd_tx: mpsc::Sender<BrowserCommand>,
    mut cmd_rx: mpsc::Receiver<BrowserCommand>,
    connected: Arc<RwLock<bool>>,
    last_activity: Arc<Mutex<Instant>>,
    lease: TabLease,
    base_url: String,
) -> Result<BrowserHandle, String> {
    // Resource-guard watchdog, with the same duties as the Chromium one:
    // refresh the tab-lease heartbeat every 2 s (the entry is evicted as
    // stale after 10 s without one, so a wry browser that never refreshed
    // reported tabs_used:0 while its webview was alive), recycle after the
    // idle timeout (0 disables it), and stop when the dispatch loop is gone.
    // That last duty is the one that was missing: refresh() re-inserts a
    // missing entry, so a watchdog that outlives its browser pins the tab
    // slot for good (measured: three close/rebuild rounds and the fourth
    // spawn answered "tab cap reached (3/3)" every time after).
    // It starts before the webview is built on purpose: that build can take
    // tens of seconds, and a lease nobody refreshes for ten is evicted as stale
    // while the browser is still coming up (measured: tabs_used read 0 from the
    // 11th second of a 19-second boot).
    let idle_secs: u64 = std::env::var("SHIRABE_IDLE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(300);
    let watch_lease = lease.clone();
    let watch_activity = Arc::clone(&last_activity);
    let watch_tx = cmd_tx.clone();
    let watch_connected = Arc::clone(&connected);
    let idle_timeout = Duration::from_secs(idle_secs);
    tokio::spawn(async move {
        loop {
            if !watchdog_tick(&watch_tx, Duration::from_secs(2)).await {
                break;
            }
            watch_lease.refresh();
            let up = *watch_connected.read().await;
            if should_recycle(up, watch_activity.lock().await.elapsed(), idle_timeout) {
                tracing::info!(idle_secs, "idle timeout — closing the webview");
                let _ = watch_tx.send(BrowserCommand::Shutdown).await;
                break;
            }
        }
    });

    if opts.proxy.is_some() {
        tracing::warn!(
            "a proxy was requested, but the wry backend does not apply one: its pages go out directly"
        );
    }
    let viewport = (DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H);
    // start(), not new(): the build blocks for as long as the webview takes to
    // come up, and on a runtime thread that froze the watchdog spawned above
    // until the build was over — the lease went stale while the browser was
    // still starting, and a second process took the slot (measured).
    let driver = crate::wry_backend::WryDriver::start(crate::wry_backend::WryOptions {
        viewport: Some(viewport),
        profile_dir: opts.profile_dir.clone(),
        user_agent: None,
        url: Some(base_url),
    })
    .await?;
    // The idle clock starts now, not when the spawn began: the watchdog has
    // been running (and refreshing the lease) since before the build.
    // MUT:no-activity-reset -- delete this reset and a browser that took
    // long to come up is recycled the moment it is up (the idle test sees it).
    *last_activity.lock().await = Instant::now();
    *connected.write().await = true;
    tracing::info!(backend = "wry", "webview ready");

    let loop_connected = Arc::clone(&connected);
    tokio::spawn(async move {
        let driver = std::sync::Arc::new(PageDriver::Wry(std::sync::Arc::new(driver)));
        while let Some(cmd) = cmd_rx.recv().await {
            *last_activity.lock().await = Instant::now();
            if matches!(cmd, BrowserCommand::Shutdown) {
                // Shut the webview down for real before letting the loop
                // end. wry keeps the webview in a process-wide GTK loop, so
                // merely dropping the driver leaves it alive — and the next
                // spawn then handed back the very same page (measured: a
                // global set before /browser/close was still readable after).
                let _ = driver.command("Browser.close", json!({})).await;
                break;
            }
            let c = std::sync::Arc::clone(&driver);
            tokio::spawn(async move {
                dispatch_command(c.as_ref(), cmd).await;
            });
        }
        drop(driver);
        drop(lease);
        // Mark the browser gone from the loop itself, not from a timer: every
        // tool goes through ensure_browser, which only rebuilds a browser it
        // sees as disconnected, so a flag left set after an idle recycle made
        // that recycle permanent (measured: /evaluate answered "Browser channel
        // closed" forever while /info still said browser_connected:true).
        *loop_connected.write().await = false;
    });

    Ok(BrowserHandle {
        tx: cmd_tx,
        connected,
    })
}

/// Ask Chrome to shut itself down cleanly via `Browser.close` on the
/// browser-level devtools websocket (`/json/version`). Unlike killing the
/// main process, this makes the entire Chromium tree — renderers, GPU,
/// network service — exit, so recycling can't orphan child processes on
/// Windows. No-op failure: callers fall back to `kill_on_drop`.
async fn graceful_browser_close(port: u16) -> Result<(), String> {
    let version_url = format!("http://127.0.0.1:{port}/json/version");
    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(2));
    if let Some(ref p) = crate::detect_proxy() {
        if let Ok(proxy) = reqwest::Proxy::all(p) {
            builder = builder.proxy(proxy);
        }
    }
    let client = builder.build().map_err(|e| format!("http client: {e}"))?;
    let v: Value = client
        .get(&version_url)
        .send()
        .await
        .map_err(|e| format!("json/version: {e}"))?
        .json()
        .await
        .map_err(|e| format!("json/version parse: {e}"))?;
    let ws_url = v
        .get("webSocketDebuggerUrl")
        .and_then(|u| u.as_str())
        .ok_or_else(|| "no browser websocket url".to_string())?
        .to_string();
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .map_err(|e| format!("browser ws connect: {e}"))?;
    let _ = ws
        .send(Message::Text(r#"{"id":1,"method":"Browser.close"}"#.into()))
        .await;
    // Chrome closes the socket as it shuts down; a short grace period covers
    // both outcomes.
    let _ = tokio::time::timeout(Duration::from_secs(3), ws.next()).await;
    tracing::info!("Browser.close sent on :{port} — graceful shutdown");
    Ok(())
}

async fn wait_for_devtools(port: u16) -> Result<String, String> {
    // We need a PAGE-level devtools endpoint: the browser-level ws served
    // by /json/version only handles Target.*/Browser.*, and rejects
    // Page.*/Runtime.* with "<method> wasn't found". Poll /json/list for
    // the first page target's websocket URL instead.
    let list_url = format!("http://127.0.0.1:{port}/json/list");
    let mut client_builder = reqwest::Client::builder().timeout(Duration::from_secs(2));
    if let Some(ref p) = crate::detect_proxy() {
        if let Ok(proxy) = reqwest::Proxy::all(p) {
            // DevTools endpoints live on loopback; a proxy env var (HTTP(S)_PROXY)
            // must never intercept them — honor the standard NO_PROXY env list (set NO_PROXY=127.0.0.1,localhost to bypass).
            client_builder = client_builder.proxy(proxy).no_proxy();
        }
    }
    let client = client_builder
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let deadline = std::time::Instant::now() + DEVTOOLS_TIMEOUT;
    loop {
        if std::time::Instant::now() > deadline {
            return Err(format!("devtools never came up on :{port}"));
        }
        if let Ok(resp) = client.get(&list_url).send().await {
            if resp.status().is_success() {
                if let Ok(text) = resp.text().await {
                    if let Ok(Value::Array(targets)) = serde_json::from_str::<Value>(&text) {
                        for t in &targets {
                            if t.get("type").and_then(|v| v.as_str()) == Some("page") {
                                if let Some(ws) = t
                                    .get("webSocketDebuggerUrl")
                                    .and_then(|w| w.as_str())
                                    .map(|s| s.to_string())
                                {
                                    return Ok(ws);
                                }
                            }
                        }
                    }
                }
            }
        }
        tokio::time::sleep(DEVTOOLS_POLL).await;
    }
}

fn pick_free_port() -> Option<u16> {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
}

fn resolve_executable() -> Result<String, String> {
    // Honour the multi-backend resolver: SHIRABE_BACKEND chooses the Chromium
    // family member (Chrome / Chromium / Edge), with the ort-style fallbacks
    // (env override → build-time path → system PATH → runtime fetch).
    let (backend, path) = crate::backend::resolve()
        .map_err(|e| format!("no browser backend could be resolved: {e}"))?;
    tracing::info!(target: "shirabe", backend = backend.label(), "resolved browser backend");
    Ok(path.to_string_lossy().to_string())
}

/// Async wrapper: resolve() may perform a blocking HTTP download + zip
/// extraction (runtime-fetch fallback), so it must NOT run on a tokio
/// worker thread. Offload it to spawn_blocking.
async fn resolve_executable_blocking() -> Result<String, String> {
    match tokio::task::spawn_blocking(resolve_executable).await {
        Ok(res) => res,
        Err(join_err) => Err(format!("browser resolver task failed: {join_err}")),
    }
}

// ── command dispatch ─────────────────────────────────────────────────────

// -- page driver ---------------------------------------------------------
//
// Every command below talks to the page through exactly two operations:
// command(method, params) (a raw protocol call) and evaluate(js) (run a
// script and read its value). Keeping the seam that narrow is what lets a
// second backend exist at all: the wry driver implements the same two
// methods over WebKitGTK, and none of the fifteen cmd_* functions need to
// know which one it is talking to.
//
// The wry driver presents itself as a CDP facade (same method names, same
// parameter shapes) because the page-level JavaScript in this file --
// element rectangles, native setters, scroll helpers, the a11y fallback --
// is backend-neutral and must not be forked.

/// Which page backend a dispatcher owns.
enum PageDriver {
    /// Chromium-family browser driven over CDP (the default).
    Cdp(CdpClient),
    /// WebKitGTK webview driven in-process (feature wry-backend).
    #[cfg(feature = "wry-backend")]
    Wry(std::sync::Arc<crate::wry_backend::WryDriver>),
}

impl PageDriver {
    /// Raw protocol call. On the wry backend this is the CDP facade.
    async fn command(&self, method: &str, params: Value) -> Result<Value, String> {
        match self {
            PageDriver::Cdp(client) => client.command(method, params).await,
            #[cfg(feature = "wry-backend")]
            PageDriver::Wry(driver) => driver.command(method, params).await,
        }
    }

    /// Run a script and return its JSON value.
    async fn evaluate(&self, expression: &str) -> Result<Value, String> {
        match self {
            PageDriver::Cdp(client) => client.evaluate(expression).await,
            #[cfg(feature = "wry-backend")]
            PageDriver::Wry(driver) => driver.evaluate(expression).await,
        }
    }
}

async fn dispatch_command(client: &PageDriver, cmd: BrowserCommand) {
    match cmd {
        // Intercepted by the dispatch loop before reaching dispatch_command.
        BrowserCommand::Shutdown => {} // unreachable — keeps the match exhaustive
        BrowserCommand::Navigate {
            url,
            wait_for,
            resp,
        } => {
            let r = cmd_navigate(client, &url, wait_for.as_deref()).await;
            let _ = resp.send(r);
        }
        BrowserCommand::Screenshot {
            selector,
            full_page,
            resp,
        } => {
            let r = cmd_screenshot(client, selector.as_deref(), full_page).await;
            let _ = resp.send(r);
        }
        BrowserCommand::Click { selector, resp } => {
            let r = cmd_click(client, &selector).await;
            let _ = resp.send(r);
        }
        BrowserCommand::TypeText {
            selector,
            text,
            clear_first,
            submit,
            resp,
        } => {
            let r = cmd_type(client, &selector, &text, clear_first, submit).await;
            let _ = resp.send(r);
        }
        BrowserCommand::Evaluate {
            expression,
            await_promise,
            resp,
        } => {
            let r = cmd_evaluate(client, &expression, await_promise).await;
            let _ = resp.send(r);
        }
        BrowserCommand::DomQuery {
            selector,
            attribute,
            computed,
            all,
            resp,
        } => {
            let r = cmd_dom_query(client, &selector, attribute.as_deref(), computed, all).await;
            let _ = resp.send(r);
        }
        BrowserCommand::IsReady { resp } => {
            let r = cmd_is_ready(client).await;
            let _ = resp.send(r);
        }
        BrowserCommand::Press { key, resp, .. } => {
            let r = cmd_press(client, &key).await;
            let _ = resp.send(r);
        }
        BrowserCommand::Scroll {
            selector,
            x,
            y,
            resp,
        } => {
            let r = cmd_scroll(client, selector.as_deref(), x, y).await;
            let _ = resp.send(r);
        }
        BrowserCommand::Resize {
            width,
            height,
            resp,
        } => {
            let r = cmd_resize(client, width, height).await;
            let _ = resp.send(r);
        }
        BrowserCommand::Viewport { resp } => {
            let r = cmd_viewport(client).await;
            let _ = resp.send(r);
        }
        BrowserCommand::A11y {
            selector,
            depth,
            resp,
        } => {
            let r = cmd_a11y(client, selector.as_deref(), depth).await;
            let _ = resp.send(r);
        }
        BrowserCommand::Performance { resp } => {
            let r = cmd_performance(client).await;
            let _ = resp.send(r);
        }
        BrowserCommand::Drag {
            from_selector,
            to_selector,
            steps,
            resp,
        } => {
            let r = cmd_drag(client, &from_selector, &to_selector, steps).await;
            let _ = resp.send(r);
        }
        BrowserCommand::NavigateHistory { back, resp } => {
            let r = cmd_navigate_history(client, back).await;
            let _ = resp.send(r);
        }
    }
}

/// Poll `document.readyState` until "complete" or `timeout_ms` elapses.
/// Replaces fixed sleeps — faster on quick pages, robust against slow ones.
/// Gives up (returns Ok) rather than failing the navigation on a timeout.
async fn wait_ready_state(client: &PageDriver, timeout_ms: u64) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    // Let the navigation kick in before the first read (avoids reading the
    // previous document's readyState immediately after Page.navigate).
    tokio::time::sleep(Duration::from_millis(50)).await;
    loop {
        let done = client
            .evaluate("document.readyState")
            .await
            .ok()
            .and_then(|v| v.as_str().map(|s| s == "complete"))
            .unwrap_or(false);
        if done || std::time::Instant::now() > deadline {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn cmd_navigate(
    client: &PageDriver,
    url: &str,
    wait_for: Option<&str>,
) -> Result<NavigateResponse, String> {
    let resp = client
        .command("Page.navigate", json!({ "url": url }))
        .await
        .map_err(|e| format!("navigate: {e}"))?;
    if let Some(err) = resp.get("errorText").and_then(|t| t.as_str()) {
        return Err(format!("navigate: {err}"));
    }
    if matches!(wait_for, Some("hydration") | Some("ready")) {
        // Wait for the new document to finish loading, then poll the
        // tairitsu hydration marker (set after WASM hydrates the tree).
        let _ = wait_ready_state(client, 8_000).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let hydrated = client
                .evaluate("document.documentElement.dataset.tairitsuReady === 'hydrated'")
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if hydrated || std::time::Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    } else {
        // Default / "load": just wait for the document to finish loading.
        let _ = wait_ready_state(client, 8_000).await;
    }
    let title = client
        .evaluate("document.title")
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    Ok(NavigateResponse {
        url: url.to_string(),
        title,
    })
}

/// Navigate the page history back (back=true) or forward (back=false) via
/// `Page.getNavigationHistory` + `Page.navigateToHistoryEntry`. No-op (not
/// an error) when already at the start/end of the history.
async fn cmd_navigate_history(client: &PageDriver, back: bool) -> Result<(), String> {
    let resp = client
        .command("Page.getNavigationHistory", json!({}))
        .await
        .map_err(|e| format!("history: {e}"))?;
    let entries = resp
        .get("entries")
        .and_then(|e| e.as_array())
        .ok_or_else(|| "history: no entries".to_string())?;
    let curr = resp
        .get("currentIndex")
        .and_then(|i| i.as_u64())
        .ok_or_else(|| "history: no currentIndex".to_string())?;
    let target = if back {
        curr.checked_sub(1)
    } else {
        curr.checked_add(1)
    };
    let target = match target {
        Some(t) if (t as usize) < entries.len() => t,
        _ => return Ok(()), // at the start/end of history — nothing to do
    };
    let entry_id = entries[target as usize]
        .get("id")
        .and_then(|i| i.as_u64())
        .ok_or_else(|| "history: entry has no id".to_string())?;
    client
        .command(
            "Page.navigateToHistoryEntry",
            json!({ "entryId": entry_id }),
        )
        .await
        .map_err(|e| format!("history nav: {e}"))?;
    let _ = wait_ready_state(client, 8_000).await;
    Ok(())
}

async fn cmd_screenshot(
    client: &PageDriver,
    selector: Option<&str>,
    full_page: bool,
) -> Result<ScreenshotResponse, String> {
    if let Some(sel) = selector {
        let rect_js = format!(
            r#"(() => {{ const e = document.querySelector({sel:?}); if (!e) throw 'element not found'; const r = e.getBoundingClientRect(); const dpr = window.devicePixelRatio || 1; return JSON.stringify({{ x: r.x, y: r.y, width: r.width, height: r.height, scale: dpr }}); }})()"#,
        );
        let raw = client
            .evaluate(&rect_js)
            .await
            .map_err(|e| format!("screenshot rect: {e}"))?;
        let s = raw
            .as_str()
            .ok_or_else(|| "screenshot rect: non-string".to_string())?;
        let rect: Value =
            serde_json::from_str(s).map_err(|e| format!("screenshot rect parse: {e}"))?;
        let clip = json!({
            "x": rect["x"], "y": rect["y"],
            "width": rect["width"], "height": rect["height"],
            "scale": rect["scale"],
        });
        let resp = client
            .command(
                "Page.captureScreenshot",
                json!({ "format": "png", "clip": clip }),
            )
            .await
            .map_err(|e| format!("screenshot element: {e}"))?;
        return screenshot_response_from(&resp);
    }
    let params = if full_page {
        json!({ "format": "png", "captureBeyondViewport": true, "fromSurface": true })
    } else {
        json!({ "format": "png" })
    };
    let resp = client
        .command("Page.captureScreenshot", params)
        .await
        .map_err(|e| format!("screenshot: {e}"))?;
    screenshot_response_from(&resp)
}

fn screenshot_response_from(resp: &Value) -> Result<ScreenshotResponse, String> {
    let data = resp
        .get("data")
        .and_then(|d| d.as_str())
        .ok_or_else(|| "screenshot: no data".to_string())?
        .to_string();
    // The reported dimensions must match the actual PNG, not a hardcoded
    // viewport — element crops, full-page captures and post-/resize captures
    // all differ. Decode the IHDR; fall back to the default viewport only if
    // the PNG is unreadable.
    let (width, height) =
        png_dimensions_from_base64(&data).unwrap_or((DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H));
    Ok(ScreenshotResponse {
        data,
        mime_type: "image/png".into(),
        width,
        height,
    })
}

/// Decode a PNG's width/height from a base64-encoded PNG by reading its IHDR
/// chunk (the 8-byte signature, then a chunk carrying big-endian u32 width and
/// height at fixed offsets). Returns `None` for malformed/truncated input.
fn png_dimensions_from_base64(b64: &str) -> Option<(u32, u32)> {
    use base64::Engine;
    let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    // PNG signature is 8 bytes; the IHDR chunk follows with a 4-byte length +
    // 4-byte type, then 4-byte width + 4-byte height (big-endian).
    if raw.len() < 24 {
        return None;
    }
    if &raw[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let width = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);
    let height = u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]);
    Some((width, height))
}

async fn cmd_click(client: &PageDriver, selector: &str) -> Result<(), String> {
    // Scroll the element into view and read its center in viewport
    // coordinates — that's where the real mouse events land.
    let rect_js = format!(
        r#"(() => {{ const el = document.querySelector({sel:?}); if (!el) throw 'element not found'; el.scrollIntoView({{ block: 'center', inline: 'center' }}); const r = el.getBoundingClientRect(); return JSON.stringify({{ x: r.x + r.width / 2, y: r.y + r.height / 2 }}); }})()"#,
        sel = selector,
    );
    let v = client
        .evaluate(&rect_js)
        .await
        .map_err(|e| format!("click: {e}"))?;
    let s = v
        .as_str()
        .ok_or_else(|| "click: rect not a string".to_string())?;
    let xy: Value = serde_json::from_str(s).map_err(|e| format!("click rect parse: {e}"))?;
    let x = xy
        .get("x")
        .and_then(|n| n.as_f64())
        .ok_or_else(|| "click: no x".to_string())?;
    let y = xy
        .get("y")
        .and_then(|n| n.as_f64())
        .ok_or_else(|| "click: no y".to_string())?;
    dispatch_mouse_click(client, x, y).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

/// Dispatch a real left-button click (move → press → release) via CDP input
/// events at viewport coords (x, y). Unlike a synthetic `el.click()`, this
/// fires the full mousedown/mouseup/pointer sequence at real coordinates,
/// so components driven by pointer events or hit-testing behave correctly.
async fn dispatch_mouse_click(client: &PageDriver, x: f64, y: f64) -> Result<(), String> {
    client
        .command(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
        )
        .await
        .map_err(|e| format!("click move: {e}"))?;
    client
        .command(
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
        )
        .await
        .map_err(|e| format!("click press: {e}"))?;
    client
        .command(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
        )
        .await
        .map_err(|e| format!("click release: {e}"))?;
    Ok(())
}

async fn cmd_type(
    client: &PageDriver,
    selector: &str,
    text: &str,
    clear_first: bool,
    submit: bool,
) -> Result<(), String> {
    // Focus the field (and clear it if asked) via the DOM, then type the
    // text through the browser's real insertion path — fires input events
    // and handles unicode / IME / caret like a real user (previously this
    // stomped el.value directly, bypassing the keyboard entirely).
    let focus_js = format!(
        r#"(() => {{ const el = document.querySelector({sel:?}); if (!el) throw 'element not found'; el.focus(); if ({clear}) {{ el.value = ''; el.dispatchEvent(new Event('input', {{ bubbles: true }})); }} }})()"#,
        sel = selector,
        clear = clear_first,
    );
    client
        .evaluate(&focus_js)
        .await
        .map_err(|e| format!("type focus: {e}"))?;
    if !text.is_empty() {
        client
            .command("Input.insertText", json!({ "text": text }))
            .await
            .map_err(|e| format!("type: {e}"))?;
    }
    if submit {
        // Press Enter to submit the surrounding form.
        for ty in ["keyDown", "keyUp"] {
            client
                    .command(
                        "Input.dispatchKeyEvent",
                        json!({ "type": ty, "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13 }),
                    )
                    .await
                    .map_err(|e| format!("type submit ({ty}): {e}"))?;
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

async fn cmd_evaluate(
    client: &PageDriver,
    expression: &str,
    await_promise: bool,
) -> Result<EvaluateResponse, String> {
    let resp = client
        .command(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": await_promise,
                "userGesture": true,
            }),
        )
        .await
        .map_err(|e| format!("evaluate: {e}"))?;
    if let Some(exc) = resp.get("exceptionDetails") {
        let msg = exc
            .get("exception")
            .and_then(|e| e.get("description"))
            .and_then(|d| d.as_str())
            .or_else(|| exc.get("text").and_then(|t| t.as_str()))
            .unwrap_or("runtime exception");
        return Err(msg.to_string());
    }
    let val = resp
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(Value::Null);
    let type_name = match &val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) | Value::Object(_) => "object",
    };
    Ok(EvaluateResponse {
        result: val,
        r#type: type_name.into(),
    })
}

async fn cmd_dom_query(
    client: &PageDriver,
    selector: &str,
    attribute: Option<&str>,
    computed: bool,
    all: bool,
) -> Result<DomNodeResponse, String> {
    if let Some(attr) = attribute {
        let js = format!(
            "(() => {{ const el = document.querySelector({sel:?}); if (!el) return null; return el.getAttribute({attr:?}); }})()",
            sel = selector,
            attr = attr,
        );
        let val = client
            .evaluate(&js)
            .await
            .map_err(|e| format!("dom query: {e}"))?;
        let r = val.as_str().map(|s| s.to_string());
        let count = if r.is_some() { 1 } else { 0 };
        return Ok(DomNodeResponse {
            tag: None,
            text: r,
            html: None,
            attributes: None,
            visible: None,
            count,
            rect: None,
            computed: None,
            matches: None,
        });
    }
    // Describe every match (list query) — returns {count, matches:[…]}.
    if all {
        let js_all = r#"
(() => {
  const els = document.querySelectorAll(__SEL__);
  const matches = Array.from(els).map(el => {
    const r = el.getBoundingClientRect();
    return { tag: el.tagName.toLowerCase(), text: (el.textContent || '').trim().substring(0, 500), html: el.outerHTML.substring(0, 2000), attributes: Object.fromEntries(Array.from(el.attributes).map(a => [a.name, a.value])), visible: r.width > 0 && r.height > 0, rect: { x: r.x, y: r.y, width: r.width, height: r.height } };
  });
  if (!matches.length) throw 'not found';
  return JSON.stringify({ count: matches.length, matches: matches });
})()
"#.replace("__SEL__", &format!("{selector:?}"));
        let val = client
            .evaluate(&js_all)
            .await
            .map_err(|e| format!("dom query: {e}"))?;
        let json_str = val
            .as_str()
            .ok_or_else(|| "dom query: non-string result".to_string())?;
        return serde_json::from_str::<DomNodeResponse>(json_str)
            .map_err(|e| format!("dom query deserialize: {e}"));
    }
    // Full element description. `attributes` (not `attrs`) so it maps to the
    // DomNodeResponse field; `computed` fetches a default property set when
    // requested (folding the old /dom/computed endpoint into /dom).
    let js_body = r#"
(() => {
  const els = document.querySelectorAll(__SEL__);
  if (!els.length) throw 'not found';
  const el = els[0];
  const r = el.getBoundingClientRect();
  const attributes = Object.fromEntries(Array.from(el.attributes).map(a => [a.name, a.value]));
  var computed = null;
  if (__COMPUTED__) {
    const cs = getComputedStyle(el);
    const props = ['display','visibility','opacity','color','background-color','width','height','margin-top','margin-right','margin-bottom','margin-left','padding-top','padding-right','padding-bottom','padding-left','border-width','border-radius','font-size','font-weight','line-height','position','z-index','overflow','cursor'];
    computed = Object.fromEntries(props.map(p => [p, cs.getPropertyValue(p)]));
  }
  return JSON.stringify({ tag: el.tagName.toLowerCase(), text: (el.textContent || '').trim().substring(0, 2000), html: el.outerHTML.substring(0, 5000), attributes: attributes, visible: r.width > 0 && r.height > 0, count: els.length, rect: { x: r.x, y: r.y, width: r.width, height: r.height }, computed: computed });
})()
"#.replace("__SEL__", &format!("{selector:?}"))
   .replace("__COMPUTED__", &computed.to_string());
    let val = client
        .evaluate(&js_body)
        .await
        .map_err(|e| format!("dom query: {e}"))?;
    let json_str = val
        .as_str()
        .ok_or_else(|| "dom query: non-string result".to_string())?;
    serde_json::from_str::<DomNodeResponse>(json_str)
        .map_err(|e| format!("dom query deserialize: {e}"))
}

async fn cmd_is_ready(client: &PageDriver) -> Result<ReadyResponse, String> {
    let js = r#"(() => { const w = !!globalThis.__wasmExports; const h = document.documentElement.dataset.tairitsuReady === 'hydrated'; return JSON.stringify({ ready: w && h, wasm_loaded: w, hydrated: h, url: location.href }); })()"#;
    let val = client
        .evaluate(js)
        .await
        .map_err(|e| format!("is_ready: {e}"))?;
    let json_str = val
        .as_str()
        .ok_or_else(|| "is_ready: non-string".to_string())?;
    serde_json::from_str::<ReadyResponse>(json_str)
        .map_err(|e| format!("is_ready deserialize: {e}"))
}

async fn cmd_press(client: &PageDriver, key: &str) -> Result<(), String> {
    let k = resolve_key(key)?;
    // A bare printable char (no modifiers) is inserted via the real text
    // path; everything else (special keys, modifier combos) goes through
    // raw keyDown/keyUp dispatch. The keyDown carries `text` ("\r" for
    // Enter, "\t" for Tab, …) so the browser performs its default action
    // (form-submit, focus-traverse). All real CDP input — not the
    // synthetic JS KeyboardEvent this used to dispatch on `document`.
    if k.printable && k.modifiers == 0 {
        client
            .command("Input.insertText", json!({ "text": k.text }))
            .await
            .map_err(|e| format!("press: {e}"))?;
    } else {
        // type "keyDown" (not "rawKeyDown") when there's text, matching
        // how Playwright dispatches keys that carry a text payload — this
        // is what lets default actions (form submit on Enter, focus
        // traversal on Tab) actually fire.
        let key_type = if k.text.is_empty() {
            "rawKeyDown"
        } else {
            "keyDown"
        };
        let mut down = json!({
            "type": key_type, "key": k.key, "code": k.code, "modifiers": k.modifiers
        });
        if k.vk != 0 {
            down["windowsVirtualKeyCode"] = json!(k.vk);
        }
        if !k.text.is_empty() {
            down["text"] = json!(k.text);
        }
        client
            .command("Input.dispatchKeyEvent", down)
            .await
            .map_err(|e| format!("press down: {e}"))?;
        let mut up = json!({
            "type": "keyUp", "key": k.key, "code": k.code, "modifiers": k.modifiers
        });
        if k.vk != 0 {
            up["windowsVirtualKeyCode"] = json!(k.vk);
        }
        client
            .command("Input.dispatchKeyEvent", up)
            .await
            .map_err(|e| format!("press up: {e}"))?;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    Ok(())
}

struct KeySpec {
    modifiers: u8,
    key: String,
    code: String,
    vk: u32,
    /// `text` to carry on the keyDown (e.g. "\r" for Enter, "\t" for Tab,
    /// the char itself for printable keys). Drives the browser's default
    /// actions (form-submit on Enter, focus traversal on Tab, …).
    text: String,
    /// A bare printable character with no modifiers — type it via
    /// `Input.insertText` rather than keyDown/keyUp.
    printable: bool,
}

/// Resolve a press-key spec (e.g. "Enter", "ArrowUp", "Ctrl+a", "F2") into
/// the CDP input fields. Modifier prefixes (Alt/Ctrl/Control/Meta/Command/
/// Cmd/Shift) are parsed off; the remainder is matched against the named
/// keys (Enter, Tab, arrows, F1-F12, …) or treated as a single printable
/// character.
fn resolve_key(spec: &str) -> Result<KeySpec, String> {
    let mut modifiers: u8 = 0;
    let mut name = String::new();
    for part in spec.split('+') {
        match part.trim() {
            "Alt" | "AltGraph" => modifiers |= 1,
            "Control" | "Ctrl" => modifiers |= 2,
            "Meta" | "Command" | "Cmd" => modifiers |= 4,
            "Shift" => modifiers |= 8,
            other => {
                if !name.is_empty() {
                    name.push('+');
                }
                name.push_str(other);
            }
        }
    }
    if name.is_empty() {
        return Err(format!("empty key spec: {spec}"));
    }
    // (key, code, vk, text, printable)
    let (key, code, vk, text, printable): (String, String, u32, String, bool) = match name.as_str()
    {
        "Enter" | "Return" => ("Enter".into(), "Enter".into(), 13, "\r".into(), false),
        "Tab" => ("Tab".into(), "Tab".into(), 9, "\t".into(), false),
        "Escape" | "Esc" => ("Escape".into(), "Escape".into(), 27, String::new(), false),
        "Backspace" => (
            "Backspace".into(),
            "Backspace".into(),
            8,
            String::new(),
            false,
        ),
        "Delete" => ("Delete".into(), "Delete".into(), 46, String::new(), false),
        "ArrowUp" => ("ArrowUp".into(), "ArrowUp".into(), 38, String::new(), false),
        "ArrowDown" => (
            "ArrowDown".into(),
            "ArrowDown".into(),
            40,
            String::new(),
            false,
        ),
        "ArrowLeft" => (
            "ArrowLeft".into(),
            "ArrowLeft".into(),
            37,
            String::new(),
            false,
        ),
        "ArrowRight" => (
            "ArrowRight".into(),
            "ArrowRight".into(),
            39,
            String::new(),
            false,
        ),
        "Home" => ("Home".into(), "Home".into(), 36, String::new(), false),
        "End" => ("End".into(), "End".into(), 35, String::new(), false),
        "PageUp" => ("PageUp".into(), "PageUp".into(), 33, String::new(), false),
        "PageDown" => (
            "PageDown".into(),
            "PageDown".into(),
            34,
            String::new(),
            false,
        ),
        "Space" => (" ".into(), "Space".into(), 32, " ".into(), false),
        f if f.starts_with('F') && f.len() >= 2 => {
            let n: u32 = f[1..]
                .parse()
                .map_err(|_| format!("bad function key: {f}"))?;
            if !(1..=12).contains(&n) {
                return Err(format!("unsupported function key: {f}"));
            }
            (f.to_string(), f.to_string(), 111 + n, String::new(), false)
        }
        c if c.chars().count() == 1 => {
            let ch = c.chars().next().unwrap();
            let code = match ch {
                'a'..='z' => format!("Key{}", ch.to_ascii_uppercase()),
                'A'..='Z' => format!("Key{ch}"),
                '0'..='9' => format!("Digit{ch}"),
                _ => String::new(),
            };
            (c.to_string(), code, 0, c.to_string(), true)
        }
        other => return Err(format!("unknown key: {other}")),
    };
    Ok(KeySpec {
        modifiers,
        key,
        code,
        vk,
        text,
        printable,
    })
}

async fn cmd_scroll(
    client: &PageDriver,
    selector: Option<&str>,
    x: f64,
    y: f64,
) -> Result<(), String> {
    let js = if let Some(sel) = selector {
        format!(
            r#"(() => {{ const el = document.querySelector({sel:?}); if (el) el.scrollBy({x}, {y}); }})()"#
        )
    } else {
        format!(r#"window.scrollBy({x}, {y})"#)
    };
    client
        .evaluate(&js)
        .await
        .map_err(|e| format!("scroll: {e}"))?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

async fn cmd_resize(client: &PageDriver, width: u32, height: u32) -> Result<(), String> {
    client
        .command(
            "Emulation.setDeviceMetricsOverride",
            json!({ "width": width, "height": height, "deviceScaleFactor": 1, "mobile": false }),
        )
        .await
        .map_err(|e| format!("resize: {e}"))?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

async fn cmd_viewport(client: &PageDriver) -> Result<ViewportResponse, String> {
    let js = r#"(() => { const dpr = window.devicePixelRatio || 1; return JSON.stringify({ width: window.innerWidth, height: window.innerHeight, device_pixel_ratio: dpr }); })()"#;
    let val = client
        .evaluate(js)
        .await
        .map_err(|e| format!("viewport: {e}"))?;
    let json_str = val
        .as_str()
        .ok_or_else(|| "viewport: non-string".to_string())?;
    serde_json::from_str::<ViewportResponse>(json_str)
        .map_err(|e| format!("viewport deserialize: {e}"))
}

async fn cmd_a11y(
    client: &PageDriver,
    selector: Option<&str>,
    depth: u32,
) -> Result<Vec<A11yNode>, String> {
    // Selector-scoped snapshots keep the JS walker (it scopes to an element
    // easily). Whole-page snapshots prefer the browser's real accessibility
    // tree — accurate computed names/roles, shadow-DOM aware — and fall
    // back to the JS walker if the CDP tree is unavailable or empty.
    if selector.is_some() {
        return a11y_via_js(client, selector, depth).await;
    }
    match a11y_via_cdp(client, depth).await {
        Ok(nodes) if !nodes.is_empty() => Ok(nodes),
        _ => a11y_via_js(client, selector, depth).await,
    }
}

/// Whole-page accessibility tree from the browser's real a11y domain — more
/// accurate than the JS walker (computed names, implicit/ARIA roles, shadow
/// DOM). Ignored nodes are hoisted so structural wrappers don't consume the
/// caller's depth budget.
async fn a11y_via_cdp(client: &PageDriver, depth: u32) -> Result<Vec<A11yNode>, String> {
    let resp = client
        .command("Accessibility.getFullAXTree", json!({}))
        .await
        .map_err(|e| format!("a11y cdp: {e}"))?;
    let nodes = resp
        .get("nodes")
        .and_then(|n| n.as_array())
        .cloned()
        .unwrap_or_default();
    if nodes.is_empty() {
        return Ok(vec![]);
    }
    let by_id: HashMap<String, Value> = nodes
        .iter()
        .filter_map(|n| {
            n.get("nodeId")
                .and_then(|v| v.as_str())
                .map(|id| (id.to_string(), n.clone()))
        })
        .collect();
    // Roots: nodes with no parent (or a parent absent from the tree).
    let mut root_ids: Vec<String> = nodes
        .iter()
        .filter_map(|n| {
            let id = n.get("nodeId").and_then(|v| v.as_str())?;
            let pid = n.get("parentId").and_then(|v| v.as_str());
            match pid {
                None => Some(id.to_string()),
                Some(p) if !by_id.contains_key(p) => Some(id.to_string()),
                _ => None,
            }
        })
        .collect();
    if root_ids.is_empty() {
        if let Some(id) = nodes
            .first()
            .and_then(|n| n.get("nodeId"))
            .and_then(|v| v.as_str())
        {
            root_ids.push(id.to_string());
        }
    }
    Ok(root_ids
        .iter()
        .flat_map(|id| a11y_collect(id, &by_id, 0, depth))
        .collect())
}

fn a11y_collect(
    id: &str,
    by_id: &HashMap<String, Value>,
    depth: u32,
    max_depth: u32,
) -> Vec<A11yNode> {
    let n = match by_id.get(id) {
        Some(n) => n,
        None => return vec![],
    };
    let child_ids: Vec<String> = n
        .get("childIds")
        .and_then(|c| c.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    // Ignored nodes aren't exposed to assistive tech — surface their
    // children at the same depth instead of emitting the wrapper.
    if n.get("ignored").and_then(|v| v.as_bool()).unwrap_or(false) {
        return child_ids
            .iter()
            .flat_map(|c| a11y_collect(c, by_id, depth, max_depth))
            .collect();
    }
    if depth > max_depth {
        return vec![];
    }
    let children: Vec<A11yNode> = if depth < max_depth {
        child_ids
            .iter()
            .flat_map(|c| a11y_collect(c, by_id, depth + 1, max_depth))
            .collect()
    } else {
        vec![]
    };
    vec![A11yNode {
        name: a11y_str(n, "name"),
        role: a11y_str(n, "role"),
        description: a11y_str(n, "description"),
        states: a11y_states(n),
        tag: None,
        children,
    }]
}

fn a11y_str(n: &Value, field: &str) -> Option<String> {
    n.get(field)
        .and_then(|o| o.get("value"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

fn a11y_states(n: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(props) = n.get("properties").and_then(|p| p.as_array()) else {
        return out;
    };
    for p in props {
        let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let val = p.get("value").and_then(|v| v.get("value"));
        match name {
            "disabled" if val.and_then(|v| v.as_bool()).unwrap_or(false) => {
                out.push("disabled".into())
            }
            "expanded" => match val.and_then(|v| v.as_bool()) {
                Some(true) => out.push("expanded".into()),
                Some(false) => out.push("collapsed".into()),
                _ => {}
            },
            "checked" => match val {
                Some(v) if v.as_bool() == Some(true) => out.push("checked".into()),
                Some(v) if v.as_str() == Some("mixed") => out.push("mixed".into()),
                _ => {}
            },
            "selected" if val.and_then(|v| v.as_bool()).unwrap_or(false) => {
                out.push("selected".into())
            }
            "focused" if val.and_then(|v| v.as_bool()).unwrap_or(false) => {
                out.push("focused".into())
            }
            "hidden" if val.and_then(|v| v.as_bool()).unwrap_or(false) => out.push("hidden".into()),
            _ => {}
        }
    }
    out
}

async fn a11y_via_js(
    client: &PageDriver,
    selector: Option<&str>,
    depth: u32,
) -> Result<Vec<A11yNode>, String> {
    let sel_js = match selector {
        Some(s) => format!("document.querySelector({s:?})"),
        None => "document.body".to_string(),
    };
    let js_body = r#"
(function(){
function getA11y(el,d,maxD){
if(!el||d>maxD)return null;
var tagRoles={BUTTON:'button',SELECT:'listbox',OPTION:'option',A:'link',H1:'heading',H2:'heading',H3:'heading',H4:'heading',H5:'heading',H6:'heading',NAV:'navigation',MAIN:'main',HEADER:'banner',FOOTER:'contentinfo',ASIDE:'complementary',FORM:'form',TABLE:'table',UL:'list',OL:'list',LI:'listitem',IMG:'img',SVG:'img',PROGRESS:'progressbar',METER:'meter',DIALOG:'dialog',DETAILS:'group',SUMMARY:'button',FIELDSET:'group'};
var inputRoles={checkbox:'checkbox',radio:'radio'};
var role=el.getAttribute('role')||(el.tagName?(tagRoles[el.tagName]||(el.tagName==='INPUT'?(inputRoles[el.getAttribute('type')]||'textbox'):(el.tagName==='TEXTAREA'?'textbox':undefined))):undefined);
var name=el.getAttribute('aria-label')||el.getAttribute('title')||((el.tagName==='INPUT'||el.tagName==='TEXTAREA')?el.getAttribute('placeholder'):null)||(el.tagName==='IMG'?el.getAttribute('alt'):null)||null;
var desc=el.getAttribute('aria-description')||null;
var states=[];
if(el.disabled)states.push('disabled');
if(el.getAttribute('aria-hidden')==='true')states.push('hidden');
if(el.getAttribute('aria-expanded')==='true')states.push('expanded');
if(el.getAttribute('aria-expanded')==='false')states.push('collapsed');
if(el.getAttribute('aria-selected')==='true')states.push('selected');
if(el.getAttribute('aria-checked')==='true')states.push('checked');
if(el.getAttribute('aria-checked')==='mixed')states.push('mixed');
var children=[];
if(d<maxD){for(var i=0;i<el.children.length;i++){var child=getA11y(el.children[i],d+1,maxD);if(child)children.push(child)}}
return{name:name,role:role||null,description:desc,states:states,tag:el.tagName?el.tagName.toLowerCase():null,children:children}
}
var root=SEL_JS;
if(!root)throw'element not found';
var tree=getA11y(root,0,DEPTH);
return JSON.stringify([tree])
})()
"#.replace("SEL_JS", &sel_js).replace("DEPTH", &depth.to_string());
    let val = client
        .evaluate(&js_body)
        .await
        .map_err(|e| format!("a11y: {e}"))?;
    let json_str = val.as_str().ok_or_else(|| "a11y: non-string".to_string())?;
    serde_json::from_str::<Vec<A11yNode>>(json_str).map_err(|e| format!("a11y deserialize: {e}"))
}

async fn cmd_performance(client: &PageDriver) -> Result<PerformanceMetrics, String> {
    let js = r#"(() => { var nav = performance.getEntriesByType('navigation')[0] || {}; var fcp = null; try { fcp = performance.getEntriesByName('first-contentful-paint')[0].startTime || null; } catch(e) {} var dn = document.querySelectorAll('*').length; var heap = null; try { heap = Math.round((performance.memory ? performance.memory.usedJSHeapSize : 0) / 1048576 * 100) / 100; } catch(e) {} return JSON.stringify({ dom_content_loaded_ms: Math.round((nav.domContentLoadedEventEnd - nav.startTime) * 100) / 100 || null, dom_complete_ms: Math.round((nav.domComplete - nav.startTime) * 100) / 100 || null, load_event_ms: Math.round((nav.loadEventEnd - nav.startTime) * 100) / 100 || null, fcp_ms: fcp ? Math.round(fcp * 100) / 100 : null, lcp_ms: null, cls: null, dom_nodes: dn, js_heap_used_mb: heap, wasm_loaded: !!globalThis.__wasmExports, hydrated: document.documentElement.dataset.tairitsuReady === 'hydrated', timestamp: new Date().toISOString() }); })()"#;
    let val = client
        .evaluate(js)
        .await
        .map_err(|e| format!("performance: {e}"))?;
    let json_str = val
        .as_str()
        .ok_or_else(|| "performance: non-string".to_string())?;
    serde_json::from_str::<PerformanceMetrics>(json_str)
        .map_err(|e| format!("performance deserialize: {e}"))
}

async fn cmd_drag(
    client: &PageDriver,
    from_selector: &str,
    to_selector: &str,
    steps: u32,
) -> Result<(), String> {
    let js = format!(
        r#"(() => {{ var src = document.querySelector({from:?}); var dst = document.querySelector({to:?}); if (!src || !dst) throw 'element not found'; var sr = src.getBoundingClientRect(); var dr = dst.getBoundingClientRect(); var sx = sr.x + sr.width/2, sy = sr.y + sr.height/2; var dx = dr.x + dr.width/2, dy = dr.y + dr.height/2; src.dispatchEvent(new MouseEvent('mousedown', {{clientX: sx, clientY: sy, bubbles: true}})); for (var i = 1; i <= {steps}; i++) {{ var t = i/{steps}; var cx = sx + (dx - sx)*t, cy = sy + (dy - sy)*t; document.dispatchEvent(new MouseEvent('mousemove', {{clientX: cx, clientY: cy, bubbles: true}})); }} dst.dispatchEvent(new MouseEvent('mouseup', {{clientX: dx, clientY: dy, bubbles: true}})); dst.dispatchEvent(new MouseEvent('drop', {{clientX: dx, clientY: dy, bubbles: true}})); }})()"#,
        from = from_selector,
        to = to_selector,
        steps = steps,
    );
    client
        .evaluate(&js)
        .await
        .map_err(|e| format!("drag: {e}"))?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

// ── DebugState ────────────────────────────────────────────────────────────

#[derive(Clone)]
struct DebugState {
    dist_dir: String,
    package_name: String,
    dev_port: u16,
    debug_port: u16,
    start_time: Instant,
    base_url: String,
    console_log: Arc<RwLock<Vec<ConsoleEntry>>>,
    errors: Arc<RwLock<Vec<ErrorEntry>>>,
    rejections: Arc<RwLock<Vec<ErrorEntry>>>,
    network: Arc<RwLock<HashMap<String, NetworkResource>>>,
    websockets: Arc<RwLock<HashMap<String, WebSocketConn>>>,
    /// Live browser handle, or the slot it used to occupy. Replaced lazily by
    /// [`ensure_browser`] after a recycle / crash, and by `/browser/restart`.
    browser: Arc<RwLock<Option<Arc<BrowserHandle>>>>,
    /// Reason the last spawn attempt failed (tab cap, missing backend, …).
    spawn_error: Arc<RwLock<Option<String>>>,
    /// Serialises spawn/close/restart so a lazy restart can't race a manual one.
    browser_lock: Arc<tokio::sync::Mutex<()>>,
    /// Spawns in flight, from any caller. /engine reports `starting` from this:
    /// it says a browser is being brought up, which the lock alone cannot (a
    /// close holds the lock without starting anything).
    spawns_in_progress: Arc<AtomicU64>,
    /// Shared, not cloned per handle: the browser boots in a background task
    /// that reports "none" on failure, and every clone of the state (the
    /// router's included) must see that write.
    browser_engine: Arc<std::sync::RwLock<String>>,
    proxy: Option<String>,
    /// Endpoint to attach to instead of spawning (DebugServerConfig::connect).
    connect: Option<String>,
}

impl DebugState {
    fn engine_label(&self) -> String {
        self.browser_engine.read().unwrap().clone()
    }

    fn set_engine_label(&self, label: String) {
        *self.browser_engine.write().unwrap() = label;
    }
}

impl DebugState {
    fn uptime_secs(&self) -> u64 {
        self.start_time.elapsed().as_secs()
    }
}

// ── Server startup ───────────────────────────────────────────────────────

/// Inputs needed to launch the standalone debug API + browser. Carries only
/// what the debug surface actually uses — deliberately decoupled from any
/// host application so the debug server can run without an app project (see
/// the `shirabe debug` subcommand).
#[derive(Debug, Clone)]
pub struct DebugServerConfig {
    /// URL the browser opens on launch, and the base used to resolve any
    /// relative path passed to `/navigate`.
    pub base_url: String,
    /// Informational only (surfaced via `/info`): the app dev-server port, or
    /// 0 when running standalone (`tairitsu debug`).
    pub dev_port: u16,
    /// Informational only (surfaced via `/info`): the build output dir label.
    pub dist_dir: String,
    /// Informational only (surfaced via `/info`): the package name label.
    pub package_name: String,
    /// Optional proxy server for Chrome (e.g. "http://localhost:7890").
    pub proxy: Option<String>,
    /// Attach to a browser that is already running instead of starting one:
    /// a devtools HTTP endpoint ("http://127.0.0.1:9222") or a browser
    /// WebSocket URL ("ws://..."). This is rule 10.6 first step in code:
    /// probe the endpoint and reuse it. None keeps the historical
    /// behaviour. A browser shirabe attached to is never closed by shirabe.
    pub connect: Option<String>,
}

pub async fn start_debug_server(cfg: DebugServerConfig, debug_port: u16) -> anyhow::Result<()> {
    // Install ring crypto provider for rustls
    crate::tls::install_ring_provider();
    let base_url = cfg.base_url.clone();
    let dev_port = cfg.dev_port;
    let console_log = Arc::new(RwLock::new(Vec::new()));
    let errors = Arc::new(RwLock::new(Vec::new()));
    let network = Arc::new(RwLock::new(HashMap::new()));
    let websockets = Arc::new(RwLock::new(HashMap::new()));

    let state = DebugState {
        dist_dir: cfg.dist_dir.clone(),
        package_name: cfg.package_name.clone(),
        dev_port,
        debug_port,
        base_url,
        console_log,
        errors,
        rejections: Arc::new(RwLock::new(Vec::new())),
        network,
        websockets,
        browser: Arc::new(RwLock::new(None)),
        spawn_error: Arc::new(RwLock::new(None)),
        browser_lock: Arc::new(tokio::sync::Mutex::new(())),
        spawns_in_progress: Arc::new(AtomicU64::new(0)),
        browser_engine: Arc::new(std::sync::RwLock::new(String::new())),
        proxy: cfg.proxy.clone(),
        connect: cfg.connect.clone(),
        start_time: Instant::now(),
    };

    // Report the backend that will actually be used, not a fixed name: the
    // wry backend is selected through SHIRABE_BACKEND just like the CDP ones.
    state.set_engine_label(active_backend_label());
    tracing::info!(backend = %state.engine_label(), "Debug browser engine selected");

    let addr = SocketAddr::from(([127, 0, 0, 1], debug_port));
    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/info", get(info_handler))
        .route("/engine", get(engine_handler))
        .route("/ready", get(ready_handler))
        .route("/navigate", post(navigate_handler))
        .route("/back", post(back_handler))
        .route("/forward", post(forward_handler))
        .route("/screenshot", post(screenshot_handler))
        .route("/click", post(click_handler))
        .route("/type", post(type_handler))
        .route("/press", post(press_handler))
        .route("/scroll", post(scroll_handler))
        .route("/evaluate", post(evaluate_handler))
        .route("/wait-for-selector", post(wait_for_selector_handler))
        .route("/console", get(console_handler))
        .route("/console", delete(console_clear_handler))
        .route("/dom", get(dom_query_handler))
        .route("/viewport", get(viewport_handler))
        .route("/resize", post(resize_handler))
        .route("/errors", get(errors_handler))
        .route("/drag", post(drag_handler))
        .route("/a11y", get(a11y_handler))
        .route("/batch", post(batch_handler))
        .route("/network", get(network_handler))
        .route("/performance", get(performance_handler))
        .route("/websocket", get(websocket_handler))
        .route("/source-map", post(source_map_handler))
        .route("/browser/close", post(browser_close_handler))
        .route("/browser/restart", post(browser_restart_handler))
        .layer(CompressionLayer::new())
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .with_state(state.clone());

    // Boot the browser in the background, after the API is bound. Bringing a
    // browser up can take tens of seconds (WebKitGTK spawns its processes
    // first; a first run may even download a Chromium), and a caller's health
    // probe gives up long before that — so the API has to answer while the
    // browser is still on its way. A failed boot is recorded here and
    // retried lazily by ensure_browser, which every tool already goes through.
    {
        let boot_state = state;
        boot_state
            .spawns_in_progress
            .fetch_add(1, Ordering::Relaxed);
        let spawn_count_guard = InFlight(Arc::clone(&boot_state.spawns_in_progress));
        tokio::spawn(async move {
            // Hold the same lock ensure_browser takes: a request that lands
            // during the boot must wait for it, not start a second browser.
            let _guard = boot_state.browser_lock.lock().await;
            let handle = spawn_with_guard(&boot_state, false, spawn_count_guard).await;
            *boot_state.browser.write().await = handle;
        });
    }

    tracing::info!(
        "Debug API v{} listening on http://localhost:{}",
        DEBUG_API_VERSION,
        debug_port
    );
    tracing::info!(
        "Endpoints: /health /info /ready /navigate /back /forward /screenshot /click /type /press /scroll /evaluate /console /dom /viewport /resize /errors /drag /a11y /batch /network /performance /websocket /source-map"
    );

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

// ── browser lifecycle guard ────────────────────────────────────────────────

/// One spawn attempt, and then the engine label is made to follow its outcome
/// — from here, so that no early return inside the attempt can skip it. One
/// did: a SHIRABE_PROFILE_DIR the policy refuses returned before the label was
/// touched, and the MCP face's /health then called an engine that could
/// never start a browser healthy, for good.
/// Lowers the in-flight spawn count when dropped. Made where the count is
/// raised and handed to the attempt, so the count comes back down on every
/// path between the two: awaits stand between a raise and the task that owns
/// the spawn, and a caller that went away in them dropped the future with the
/// count still up (measured: /engine said starting for the life of the
/// process, and every real failure behind it answered still starting).
struct InFlight(Arc<AtomicU64>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One spawn attempt under the engine-label discipline. The count is the
/// caller's to raise; the guard that lowers it is made at the raise and handed
/// in here, so a call site that forgets it does not compile.
async fn spawn_with_guard(
    state: &DebugState,
    tab_override: bool,
    in_flight: InFlight,
) -> Option<Arc<BrowserHandle>> {
    let _in_flight = in_flight;
    let spawned = spawn_attempt(state, tab_override).await;
    state.set_engine_label(if spawned.is_some() {
        active_backend_label()
    } else {
        "none".to_string()
    });
    spawned
}

/// Spawn a browser under the tab-cap lease, recording failures on `state`.
/// Runs to completion rather than under a timeout (see the note in the body);
/// the in-flight count carries "still starting" to callers meanwhile. Returns
/// without touching the engine label: spawn_with_guard does that, for every
/// way out of here.
async fn spawn_attempt(state: &DebugState, tab_override: bool) -> Option<Arc<BrowserHandle>> {
    // Opt-in: the default stays scratch-and-gone so nothing changes for
    // callers that never asked for a persistent profile. A malformed value is
    // an error, never a fallback to a shared directory.
    let profile_dir = match profile_dir_from_env() {
        Ok(dir) => dir,
        Err(e) => {
            tracing::error!("[debug-browser] {e}");
            *state.spawn_error.write().await = Some(e);
            return None;
        }
    };
    let opts = SpawnOptions {
        proxy: state.proxy.clone(),
        tab_override,
        profile_dir,
        connect: state.connect.clone(),
    };
    // No timeout around the attempt. A timeout cancelled the future, and the
    // tab lease lives in it: a boot that outlived the bound went on building
    // in the blocking pool with its lease dropped (/info read tabs_used 0
    // with a webview alive), and the call that waited got
    // "browser spawn timed out after 45s" — neither served nor still
    // starting (a reviewer saw it twice in ten whole-file runs). The attempt
    // now runs to completion: the in-flight count answers "still starting"
    // while it does, and the lease goes with the browser it built.
    match spawn_browser(
        state.base_url.clone(),
        None,
        state.console_log.clone(),
        state.errors.clone(),
        state.network.clone(),
        state.websockets.clone(),
        opts,
    )
    .await
    {
        Ok(b) => {
            *state.spawn_error.write().await = None;
            Some(Arc::new(b))
        }
        Err(e) => {
            tracing::error!("[debug-browser] Failed: {e}");
            *state.spawn_error.write().await = Some(e);
            None
        }
    }
}

/// How long a request waits for a browser that is still starting before it is
/// told so. The node that calls this engine gives a tool call thirty seconds;
/// a boot can take longer than that on a loaded machine, and a request that
/// waited for the whole boot used to die at the caller's timeout as a
/// transport failure, with nothing said about the engine.
fn boot_wait() -> Duration {
    boot_wait_from(std::env::var("SHIRABE_BOOT_WAIT_SECS").ok().as_deref())
}

/// The wait a request gets, from the variable's value: whole seconds, capped
/// at 300 (a value near u64::MAX would overflow the instant arithmetic
/// deadlines are built on, and panic the request task); anything unreadable is
/// the default.
fn boot_wait_from(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.min(300)))
        .unwrap_or(Duration::from_secs(20))
}

/// What a caller is told when the wait for a starting browser ran out.
fn still_starting_message() -> String {
    format!(
        "the browser is still starting (waited {} s); call again shortly",
        boot_wait().as_secs()
    )
}

/// The browser lock, or an error once [`boot_wait`] has passed.
///
/// Every handler that answers a request goes through here; the one other
/// taker is the boot task at startup, which finds the lock free and holds it
/// for as long as the boot takes. Two handlers that did not —
/// close and restart — sat behind a boot until the caller's own timeout
/// reported a transport failure (measured: 30 s, where the same calls take
/// 22 ms once the browser is up).
async fn lock_bounded(state: &DebugState) -> Result<tokio::sync::OwnedMutexGuard<()>, ()> {
    tokio::time::timeout(boot_wait(), Arc::clone(&state.browser_lock).lock_owned())
        .await
        .map_err(|_| ())
}

/// The connected browser, if there is one right now.
async fn connected_browser(state: &DebugState) -> Option<Arc<BrowserHandle>> {
    let b = state.browser.read().await.as_ref().cloned()?;
    b.is_connected().await.then_some(b)
}

/// Return the live browser, lazily restarting it when it is missing or dead
/// (idle recycle, memory crash, manual close, backend failure, …).
///
/// Never waits longer than [`boot_wait`] for a browser that is still
/// starting. A spawn happens in the background under the same lock the boot
/// and the restart handler hold, so a request that lands while one is under
/// way waits a little and either gets the browser or is told that it is still
/// coming — an answer the caller can act on, within its own budget. Waiting
/// for the lock unbounded made such a request stall for the whole boot
/// (measured on a loaded machine: a call sent 1.2 s after start died at the
/// caller's 30 s timeout in four runs out of five, as an HTTP failure).
async fn ensure_browser(state: &DebugState) -> Result<Arc<BrowserHandle>, String> {
    let deadline = tokio::time::Instant::now() + boot_wait();
    let mut spawn_started = false;
    loop {
        if let Some(b) = connected_browser(state).await {
            return Ok(b);
        }
        if !spawn_started {
            match tokio::time::timeout_at(deadline, Arc::clone(&state.browser_lock).lock_owned())
                .await
            {
                // The lock was free: nobody is starting a browser, so this
                // request starts one, and does not wait for it here.
                Ok(guard) => {
                    if let Some(b) = connected_browser(state).await {
                        return Ok(b);
                    }
                    // Dead or missing: drop the stale handle (releases its tab
                    // slot) and spawn a replacement under the lease.
                    // The count is up before the stale handle is dropped (the
                    // connected_browser read above it is the last await before): a
                    // call that lands after the stale handle is dropped but
                    // before the raise reads no browser, no failure and no
                    // spawn in flight, and answers "No browser available"
                    // (measured in the gap after the drop, widened: 261 of
                    // 288; before the raise was moved over the clear, 492 of
                    // 500 in that one).
                    state.spawns_in_progress.fetch_add(1, Ordering::Relaxed);
                    // Made here, not in the task: two awaits stand between the
                    // raise and the task, and a caller that went away in them
                    // dropped the future with the count still up.
                    let spawn_count_guard = InFlight(Arc::clone(&state.spawns_in_progress));
                    state.browser.write().await.take();
                    *state.spawn_error.write().await = None;
                    let boot_state = state.clone();
                    tokio::spawn(async move {
                        let _guard = guard;
                        let handle = spawn_with_guard(&boot_state, false, spawn_count_guard).await;
                        *boot_state.browser.write().await = handle;
                    });
                    spawn_started = true;
                }
                // Still locked: a boot or a restart is under way and the wait
                // is over.
                Err(_) => break,
            }
        } else if let Some(why) = state.spawn_error.read().await.clone() {
            // The spawn this request started has finished, and it failed:
            // report why rather than "still starting" — the reason is read
            // here, once, and returned; the shared slot is not read again
            // after this (a concurrent spawn clears it; round 39, seams lane).
            return Err(why);
        }
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
    if let Some(b) = connected_browser(state).await {
        return Ok(b);
    }
    // Say "still starting" only while something really is: a spawn in flight.
    // Otherwise why the browser is missing is whatever the last failure said,
    // and /info reports that. Overwriting it hid a real refusal behind a
    // message about a start that was not happening (a reviewer probed it: the
    // wait ran out behind a lock no spawn held, and /engine said starting
    // false while /info said still starting).
    // MUT:still-starting-only-in-flight -- write "still starting" regardless
    // of whether a spawn is in flight, and /info reports a start that is not
    // happening over a real refusal.
    // The flag and the slot are read under one write guard, and the flag is read
    // inside it: read outside (round 41, mutation lane, 2 in 96,000 at the natural
    // width), a spawn could raise the count and clear the slot between the flag
    // load and the guard, and the fold then saw (false, None) and answered "No
    // browser available" over a refusal. A spawn raises before it clears, and
    // the clear takes this same lock, so inside the guard a false flag means no
    // clear has landed; a true one means one has or is about to, and "still
    // starting" is then the honest answer. The store keeps /info in step; the
    // return keeps the caller off the shared slot (round 39).
    let reason = {
        let mut slot = state.spawn_error.write().await;
        let in_flight = state.spawns_in_progress.load(Ordering::Relaxed) > 0;
        let reason = exhausted_wait_reason(slot.as_deref(), in_flight);
        *slot = Some(reason.clone());
        reason
    };
    // The reason travels in the return value, not through the shared slot: a
    // concurrent spawn clears that slot (the `= None` where a new attempt
    // begins) between this write and the caller's read, and the
    // caller then said "No browser available" over a real refusal (8 in
    // 10,000 under burst; round 39, seams lane, bound by a diagnostic build).
    Err(reason)
}

/// What /info says once a request's wait for a starting browser ran out:
/// that it is still starting, but only while a spawn really is in flight —
/// otherwise the last failure stands, or the plain fact that there is none.
fn exhausted_wait_reason(last_failure: Option<&str>, spawn_in_flight: bool) -> String {
    if spawn_in_flight {
        still_starting_message()
    } else {
        last_failure
            .map(str::to_string)
            .unwrap_or_else(|| "No browser available".to_string())
    }
}

/// `503` response carrying the spawn failure (tab cap warnings included).
async fn browser_unavailable<T: Serialize>(
    reason: String,
) -> (StatusCode, ResponseJson<ApiResponse<T>>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        ResponseJson(ApiResponse::<T>::err(reason)),
    )
}

/// `{cap, used, remaining}` — machine-wide tab slot state (see `lease`).
fn tab_slots_json() -> serde_json::Value {
    let (cap, used, remaining) = lease::snapshot();
    serde_json::json!({ "cap": cap, "used": used, "remaining": remaining })
}

#[derive(Deserialize)]
struct BrowserRestartRequest {
    /// Bypass the tab cap (SHIRABE_MAX_TABS, default 3) for this spawn.
    #[serde(default, rename = "override")]
    r#override: bool,
}

/// POST /browser/close — kill Chrome and release its tab slot. The next
/// browser command lazily restarts it.
async fn browser_close_handler(State(state): State<DebugState>) -> impl IntoResponse {
    // MUT:close-bounded -- take the lock unbounded here and a close that lands
    // during a boot again ends at the caller's timeout, not at the wait.
    let _guard = match lock_bounded(&state).await {
        Ok(guard) => guard,
        Err(()) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                ResponseJson(ApiResponse::<serde_json::Value>::err(
                    still_starting_message(),
                )),
            );
        }
    };
    let br = state.browser.write().await.take();
    let closed = br.is_some();
    if let Some(b) = br {
        b.shutdown().await;
    }
    (
        StatusCode::OK,
        ResponseJson(ApiResponse::ok(serde_json::json!({
            "closed": closed,
            "tabs": tab_slots_json(),
        }))),
    )
}

/// POST /browser/restart — tear down the current browser (if any) and start a
/// fresh one, optionally bypassing the tab cap.
async fn browser_restart_handler(
    State(state): State<DebugState>,
    Json(req): Json<BrowserRestartRequest>,
) -> impl IntoResponse {
    // The lock, bounded like every other taker of it.
    let guard = match lock_bounded(&state).await {
        Ok(guard) => guard,
        Err(()) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                ResponseJson(ApiResponse::<serde_json::Value>::err(
                    still_starting_message(),
                )),
            );
        }
    };
    let old = state.browser.write().await.take();
    if let Some(b) = old {
        b.shutdown().await;
    }
    // The new browser is started in the background, under the same lock, and
    // this request waits for it only as long as a request may. Synchronous, a
    // restart sat through the whole boot (measured: the init tool, 30 s, the
    // node's entire budget). A failure that lands inside the wait — a refused
    // profile, a missing backend — is still reported here, with its reason.
    // MUT:restart-bounded -- await the spawn in the request again and a
    // restart that lands in a boot ends at the caller's timeout.
    // The task reports Ok, or the failure's reason read once inside the task
    // -- not through the shared spawn_error afterwards, which a concurrent
    // spawn clears (the round-40 seams lane: init 12 in 1,016 under burst said
    // "No browser available" over a refused profile; the evaluate path was
    // fixed in 85c0e66 and this one was missed).
    let outcome = Arc::new(std::sync::Mutex::new(None::<Result<(), String>>));
    let slot = Arc::clone(&outcome);
    let boot_state = state.clone();
    boot_state
        .spawns_in_progress
        .fetch_add(1, Ordering::Relaxed);
    let spawn_count_guard = InFlight(Arc::clone(&boot_state.spawns_in_progress));
    tokio::spawn(async move {
        let _guard = guard;
        let handle = spawn_with_guard(&boot_state, req.r#override, spawn_count_guard).await;
        let result = if handle.is_some() {
            Ok(())
        } else {
            // Read here, in the task, right after the spawn returned: nothing
            // else can clear the slot between the failure and this read.
            Err(boot_state
                .spawn_error
                .read()
                .await
                .clone()
                .unwrap_or_else(|| "No browser available".to_string()))
        };
        *boot_state.browser.write().await = handle;
        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
    });
    let deadline = tokio::time::Instant::now() + boot_wait();
    let spawned = loop {
        if let Some(done) = outcome.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            break Some(done);
        }
        if tokio::time::Instant::now() >= deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    match spawned {
        Some(Ok(())) => {
            let (cap, used, _) = lease::snapshot();
            let warning = if req.r#override && used > cap {
                Some(format!(
                    "tab cap exceeded ({used}/{cap}) via override — close some browsers when \
                     done to stay within the limit"
                ))
            } else {
                None
            };
            (
                StatusCode::OK,
                ResponseJson(ApiResponse::ok(serde_json::json!({
                    "started": true,
                    "pending": false,
                    "tabs": tab_slots_json(),
                    "warning": warning,
                }))),
            )
        }
        // Still starting when the wait ran out: it is being brought up, and
        // the next request will find it, or say so again.
        None => (
            StatusCode::OK,
            ResponseJson(ApiResponse::ok(serde_json::json!({
                "started": true,
                "pending": true,
                "note": still_starting_message(),
                "tabs": tab_slots_json(),
            }))),
        ),
        Some(Err(reason)) => {
            let msg = reason;
            (
                StatusCode::SERVICE_UNAVAILABLE,
                ResponseJson(ApiResponse::<serde_json::Value>::err(msg)),
            )
        }
    }
}

// ── HTTP handlers ─────────────────────────────────────────────────────────

async fn health_handler(State(state): State<DebugState>) -> impl IntoResponse {
    ResponseJson(ApiResponse::ok(HealthResponse {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        api_version: DEBUG_API_VERSION.into(),
        uptime_secs: state.uptime_secs(),
    }))
}

/// `GET /engine` — which page backend this process drives and whether a browser is up,
/// read from state alone.
///
/// Unlike `/info` this sends nothing to the browser. /info asks it for its viewport,
/// which counts as activity, so a periodic probe built on /info would keep an
/// idle browser from ever being recycled. A health check polls this instead.
/// `starting` is true while a browser is being brought up: the MCP face turns
/// it into status "starting", which is what a smoke waits out before its first
/// page call.
async fn engine_handler(State(state): State<DebugState>) -> impl IntoResponse {
    let br = state.browser.read().await.clone();
    let connected = match br {
        Some(b) => b.is_connected().await,
        None => false,
    };
    ResponseJson(ApiResponse::ok(serde_json::json!({
        "engine": state.engine_label(),
        "connected": connected,
        // A spawn is in flight (the boot, a restart, a spawn a request started).
        // Counted where spawns happen, not read off the lock: a close holds the
        // lock without starting anything.
        // MUT:starting-flag -- report it always false and a health check takes
        // a starting engine for a ready one; always true and one that is up
        // never looks ready.
        "starting": state.spawns_in_progress.load(Ordering::Relaxed) > 0,
    })))
}

async fn info_handler(State(state): State<DebugState>) -> impl IntoResponse {
    let tabs_cap = lease::max_tabs();
    let tabs_used = lease::used_slots();
    let spawn_error = state.spawn_error.read().await.clone();
    let br = state.browser.read().await.clone();
    let no_browser = || {
        ResponseJson(ApiResponse::ok(InfoResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            api_version: DEBUG_API_VERSION.into(),
            dev_port: state.dev_port,
            debug_port: state.debug_port,
            dist_dir: state.dist_dir.clone(),
            package_name: state.package_name.clone(),
            pid: std::process::id(),
            started_at_iso: chrono::Utc::now().to_rfc3339(),
            uptime_secs: state.uptime_secs(),
            browser_connected: false,
            browser_engine: state.engine_label(),
            viewport: [DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H],
            tabs_cap,
            tabs_used,
            browser_error: spawn_error.clone(),
        }))
    };
    let Some(br) = br else {
        // No browser: report defaults honestly.
        return no_browser();
    };
    // Await the connection flag on the runtime instead of block_on-ing a tokio
    // lock on a worker thread (which can stall under contention).
    let connected = br.is_connected().await;
    // Query the live viewport so /info reflects any /resize (not a constant).
    let live_viewport = {
        let (vtx, vrx) = oneshot::channel();
        if br
            .send(BrowserCommand::Viewport { resp: vtx })
            .await
            .is_ok()
        {
            match vrx.await {
                Ok(Ok(v)) => [v.width, v.height],
                _ => [DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H],
            }
        } else {
            [DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H]
        }
    };
    ResponseJson(ApiResponse::ok(InfoResponse {
        version: env!("CARGO_PKG_VERSION").to_string(),
        api_version: DEBUG_API_VERSION.into(),
        dev_port: state.dev_port,
        debug_port: state.debug_port,
        dist_dir: state.dist_dir.clone(),
        package_name: state.package_name.clone(),
        pid: std::process::id(),
        started_at_iso: chrono::Utc::now().to_rfc3339(),
        uptime_secs: state.uptime_secs(),
        browser_connected: connected,
        browser_engine: state.engine_label(),
        viewport: live_viewport,
        tabs_cap,
        tabs_used,
        browser_error: spawn_error,
    }))
}

async fn ready_handler(State(state): State<DebugState>) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<ReadyResponse>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br.send(BrowserCommand::IsReady { resp: tx }).await.is_err() {
        return chan_closed::<ReadyResponse>();
    }
    await_op(rx).await
}

/// Resolve a URL against the dev-server base. Absolute schemes (http, https,
/// data, about, blob, file) and protocol-relative URLs (`//...`) pass through
/// verbatim; anything else is joined to `base_url`. Scheme matching is
/// case-insensitive (browsers treat `HTTP://` and `https://` identically).
/// Shared by the single `/navigate` handler and the batch op so both accept the
/// same set of schemes.
fn resolve_url(base_url: &str, url: &str) -> String {
    if url.starts_with("//") {
        return url.to_string();
    }
    const SCHEMES: &[&str] = &["http:", "https:", "data:", "about:", "blob:", "file:"];
    if SCHEMES
        .iter()
        .any(|s| url.len() >= s.len() && url[..s.len()].eq_ignore_ascii_case(s))
    {
        url.to_string()
    } else {
        format!("{base_url}{url}")
    }
}

async fn navigate_handler(
    State(state): State<DebugState>,
    Json(req): Json<NavigateRequest>,
) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<NavigateResponse>(reason).await,
    };
    // Treat absolute schemes as-is; only relative paths get resolved against
    // the app's dev-server base_url.
    let target = resolve_url(&state.base_url, &req.url);
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::Navigate {
            url: target,
            wait_for: req.wait_for,
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<NavigateResponse>();
    }
    await_op(rx).await
}

async fn back_handler(State(state): State<DebugState>) -> impl IntoResponse {
    history_step(&state, true).await
}

async fn forward_handler(State(state): State<DebugState>) -> impl IntoResponse {
    history_step(&state, false).await
}

async fn history_step(
    state: &DebugState,
    back: bool,
) -> ResponseJson<ApiResponse<serde_json::Value>> {
    let br = match ensure_browser(state).await {
        Ok(br) => br,
        Err(reason) => return ResponseJson(ApiResponse::err(reason)),
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::NavigateHistory { back, resp: tx })
        .await
        .is_err()
    {
        return ResponseJson(ApiResponse::err("browser channel closed"));
    }
    match rx.await {
        Ok(Ok(())) => ResponseJson(ApiResponse::ok(serde_json::Value::Null)),
        Ok(Err(e)) => ResponseJson(ApiResponse::err(e)),
        Err(_) => ResponseJson(ApiResponse::err("browser channel closed")),
    }
}

async fn screenshot_handler(
    State(state): State<DebugState>,
    Json(params): Json<ScreenshotParams>,
) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<ScreenshotResponse>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::Screenshot {
            selector: params.selector,
            full_page: params.full_page.unwrap_or(false),
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<ScreenshotResponse>();
    }
    await_op(rx).await
}

async fn click_handler(
    State(state): State<DebugState>,
    Json(req): Json<ClickRequest>,
) -> (StatusCode, ResponseJson<ApiResponse<()>>) {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<()>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::Click {
            selector: req.selector,
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<()>();
    }
    await_op(rx).await
}

async fn type_handler(
    State(state): State<DebugState>,
    Json(req): Json<TypeRequest>,
) -> (StatusCode, ResponseJson<ApiResponse<()>>) {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<()>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::TypeText {
            selector: req.selector,
            text: req.text,
            clear_first: req.clear_first.unwrap_or(true),
            submit: req.submit.unwrap_or(false),
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<()>();
    }
    await_op(rx).await
}

async fn press_handler(
    State(state): State<DebugState>,
    Json(req): Json<PressRequest>,
) -> (StatusCode, ResponseJson<ApiResponse<()>>) {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<()>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::Press {
            key: req.key,
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<()>();
    }
    await_op(rx).await
}

async fn scroll_handler(
    State(state): State<DebugState>,
    Json(req): Json<ScrollRequest>,
) -> (StatusCode, ResponseJson<ApiResponse<()>>) {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<()>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    let (x, y) = match req.direction.as_deref() {
        Some("up") => (0.0, -(req.amount.unwrap_or(300.0))),
        Some("down") => (0.0, req.amount.unwrap_or(300.0)),
        Some("left") => (-(req.amount.unwrap_or(300.0)), 0.0),
        Some("right") => (req.amount.unwrap_or(300.0), 0.0),
        _ => (req.x.unwrap_or(0.0), req.y.unwrap_or(0.0)),
    };
    if br
        .send(BrowserCommand::Scroll {
            selector: req.selector,
            x,
            y,
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<()>();
    }
    await_op(rx).await
}

async fn evaluate_handler(
    State(state): State<DebugState>,
    Json(req): Json<EvaluateRequest>,
) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<EvaluateResponse>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::Evaluate {
            expression: req.expression,
            await_promise: req.await_promise.unwrap_or(false),
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<EvaluateResponse>();
    }
    await_op(rx).await
}

/// Wait for a CSS selector to appear in the DOM. Polls every 200ms up to a
/// configurable timeout. Returns the element count found.
#[derive(serde::Deserialize)]
struct WaitForSelectorRequest {
    selector: String,
    #[serde(default = "default_wait_timeout")]
    timeout_ms: u64,
}

fn default_wait_timeout() -> u64 {
    10_000
}

#[derive(serde::Serialize)]
struct WaitForSelectorResponse {
    selector: String,
    found: bool,
    count: usize,
    elapsed_ms: u64,
}

async fn wait_for_selector_handler(
    State(state): State<DebugState>,
    Json(req): Json<WaitForSelectorRequest>,
) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<WaitForSelectorResponse>(reason).await,
    };

    let start = std::time::Instant::now();
    let deadline = start + Duration::from_millis(req.timeout_ms);
    let check_js = format!(
        "document.querySelectorAll({}).length",
        serde_json::to_string(&req.selector).unwrap_or_else(|_| "''".into())
    );

    let result: Result<WaitForSelectorResponse, String> = loop {
        let (tx, rx) = oneshot::channel();
        if br
            .send(BrowserCommand::Evaluate {
                expression: check_js.clone(),
                await_promise: false,
                resp: tx,
            })
            .await
            .is_err()
        {
            return chan_closed::<WaitForSelectorResponse>();
        }

        let (status, json) = await_op::<EvaluateResponse>(rx).await;
        if status.is_success() {
            if let Some(ref data) = json.0.data {
                let count = data.result.as_u64().unwrap_or(0) as usize;
                if count > 0 {
                    break Ok(WaitForSelectorResponse {
                        selector: req.selector.clone(),
                        found: true,
                        count,
                        elapsed_ms: start.elapsed().as_millis() as u64,
                    });
                }
            }
        }

        if std::time::Instant::now() >= deadline {
            break Ok(WaitForSelectorResponse {
                selector: req.selector.clone(),
                found: false,
                count: 0,
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    match result {
        Ok(data) => (StatusCode::OK, ResponseJson(ApiResponse::ok(data))),
        Err(e) => (StatusCode::BAD_REQUEST, ResponseJson(ApiResponse::err(e))),
    }
}

async fn console_handler(
    State(state): State<DebugState>,
    Query(params): Query<ConsoleQueryParams>,
) -> impl IntoResponse {
    // Only the CDP backends feed this buffer: console and exception entries
    // arrive as websocket events. The wry backend has no event channel, so an
    // empty buffer there means "not captured", not "nothing was logged" —
    // answer that instead of an empty list that reads as a clean console.
    //
    // The question is which backend this build was *configured* to drive, not
    // whether one is up: `engine_label()` reads "none" after a failed boot,
    // and the refusal then fell through to an empty list — the very shape this
    // branch exists to remove (a reviewer started a wry engine with no display
    // and /console answered 200 with no entries).
    if active_backend_label() == "wry" {
        return ResponseJson(ApiResponse::err(
            "the wry backend does not capture console output; hook console.* with /evaluate and read it back",
        ));
    }
    let entries = state.console_log.read().await;
    let mut filtered: Vec<ConsoleEntry> = entries
        .iter()
        .filter(|e| {
            if let Some(ref levels) = params.level {
                let allowed: Vec<&str> = levels.split(',').collect();
                if !allowed.contains(&e.level.as_str()) {
                    return false;
                }
            }
            if let Some(ref src) = params.source {
                if e.source.as_deref() != Some(src.as_str()) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();
    if let Some(limit) = params.limit {
        filtered.truncate(limit);
    }
    ResponseJson(ApiResponse::ok(ConsoleResponse { entries: filtered }))
}

async fn console_clear_handler(State(state): State<DebugState>) -> impl IntoResponse {
    state.console_log.write().await.clear();
    ResponseJson(ApiResponse::ok(serde_json::json!({"cleared": true})))
}

async fn dom_query_handler(
    State(state): State<DebugState>,
    Query(params): Query<DomQueryParams>,
) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<DomNodeResponse>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::DomQuery {
            selector: params.selector,
            attribute: params.attribute,
            computed: params.computed.unwrap_or(false),
            all: params.all.unwrap_or(false),
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<DomNodeResponse>();
    }
    await_op(rx).await
}

async fn viewport_handler(State(state): State<DebugState>) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<ViewportResponse>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::Viewport { resp: tx })
        .await
        .is_err()
    {
        return chan_closed::<ViewportResponse>();
    }
    await_op(rx).await
}

async fn resize_handler(
    State(state): State<DebugState>,
    Json(req): Json<ResizeRequest>,
) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<()>(reason).await,
    };
    let (w, h) = match req.preset.as_deref() {
        Some("mobile") => (375, 812),
        Some("tablet") => (768, 1024),
        Some("desktop") => (1280, 720),
        Some("wide") => (1920, 1080),
        _ => (
            req.width.unwrap_or(DEFAULT_VIEWPORT_W),
            req.height.unwrap_or(DEFAULT_VIEWPORT_H),
        ),
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::Resize {
            width: w,
            height: h,
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<()>();
    }
    await_op(rx).await
}

async fn errors_handler(State(state): State<DebugState>) -> impl IntoResponse {
    ResponseJson(ApiResponse::ok(ErrorsResponse {
        errors: state.errors.read().await.clone(),
        unhandled_rejections: state.rejections.read().await.clone(),
    }))
}

async fn drag_handler(
    State(state): State<DebugState>,
    Json(req): Json<DragRequest>,
) -> (StatusCode, ResponseJson<ApiResponse<()>>) {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<()>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::Drag {
            from_selector: req.from_selector,
            to_selector: req.to_selector,
            steps: req.steps.unwrap_or(10),
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<()>();
    }
    await_op(rx).await
}

async fn a11y_handler(
    State(state): State<DebugState>,
    Query(params): Query<A11yQueryParams>,
) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<Vec<A11yNode>>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::A11y {
            selector: params.selector,
            depth: params.depth.unwrap_or(5),
            resp: tx,
        })
        .await
        .is_err()
    {
        return chan_closed::<Vec<A11yNode>>();
    }
    await_op(rx).await
}

async fn batch_handler(
    State(state): State<DebugState>,
    Json(req): Json<BatchRequest>,
) -> impl IntoResponse {
    let mut results = Vec::with_capacity(req.operations.len());
    for (i, op) in req.operations.into_iter().enumerate() {
        let start = Instant::now();
        let name = match &op {
            BatchOperation::Screenshot { name, .. } => {
                name.clone().unwrap_or_else(|| format!("screenshot_{}", i))
            }
            _ => format!("op_{}", i),
        };
        let op_type = match &op {
            BatchOperation::Navigate { .. } => "navigate",
            BatchOperation::Screenshot { .. } => "screenshot",
            BatchOperation::Click { .. } => "click",
            BatchOperation::Evaluate { .. } => "evaluate",
            BatchOperation::Wait { .. } => "wait",
            BatchOperation::Scroll { .. } => "scroll",
            BatchOperation::Resize { .. } => "resize",
        }
        .to_string();

        let (success, data, error) = match execute_batch_op(&state, op).await {
            Ok(d) => (true, Some(d), None),
            Err(e) => (false, None, Some(e)),
        };
        results.push(BatchResult {
            name,
            op_type,
            success,
            data,
            error,
            duration_ms: start.elapsed().as_millis() as u64,
        });
    }
    ResponseJson(ApiResponse::ok(serde_json::json!({ "results": results })))
}

async fn execute_batch_op(
    state: &DebugState,
    op: BatchOperation,
) -> Result<serde_json::Value, String> {
    let br = match ensure_browser(state).await {
        Ok(br) => br,
        Err(reason) => return Err(reason),
    };
    match op {
        BatchOperation::Navigate { url, wait_for } => {
            let target = resolve_url(&state.base_url, &url);
            let (tx, rx) = oneshot::channel();
            br.send(BrowserCommand::Navigate {
                url: target,
                wait_for,
                resp: tx,
            })
            .await
            .map_err(|e| e.to_string())?;
            let r = tokio::time::timeout(Duration::from_secs(OP_TIMEOUT_SECS), rx)
                .await
                .map_err(|_| "timeout".to_string())?
                .map_err(|_| "channel closed".to_string())?;
            r.map(|nav| serde_json::to_value(nav).unwrap_or_default())
        }
        BatchOperation::Screenshot {
            selector,
            full_page,
            ..
        } => {
            let (tx, rx) = oneshot::channel();
            br.send(BrowserCommand::Screenshot {
                selector,
                full_page: full_page.unwrap_or(false),
                resp: tx,
            })
            .await
            .map_err(|e| e.to_string())?;
            let r = tokio::time::timeout(Duration::from_secs(OP_TIMEOUT_SECS), rx)
                .await
                .map_err(|_| "timeout".to_string())?
                .map_err(|_| "channel closed".to_string())?;
            r.map(|ss| serde_json::json!({ "width": ss.width, "height": ss.height, "data_len": ss.data.len() }))
        }
        BatchOperation::Click { selector } => {
            let (tx, rx) = oneshot::channel();
            br.send(BrowserCommand::Click { selector, resp: tx })
                .await
                .map_err(|e| e.to_string())?;
            tokio::time::timeout(Duration::from_secs(OP_TIMEOUT_SECS), rx)
                .await
                .map_err(|_| "timeout".to_string())?
                .map_err(|_| "channel closed".to_string())??;
            Ok(serde_json::json!({ "clicked": true }))
        }
        BatchOperation::Evaluate { expression } => {
            let (tx, rx) = oneshot::channel();
            br.send(BrowserCommand::Evaluate {
                expression,
                await_promise: false,
                resp: tx,
            })
            .await
            .map_err(|e| e.to_string())?;
            let r = tokio::time::timeout(Duration::from_secs(OP_TIMEOUT_SECS), rx)
                .await
                .map_err(|_| "timeout".to_string())?
                .map_err(|_| "channel closed".to_string())?;
            r.map(|ev| serde_json::json!({ "result": ev.result, "type": ev.r#type }))
        }
        BatchOperation::Wait { ms } => {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(serde_json::json!({ "waited_ms": ms }))
        }
        BatchOperation::Scroll {
            selector,
            direction,
            amount,
        } => {
            let (x, y) = match direction.as_deref() {
                Some("up") => (0.0, -(amount.unwrap_or(300.0))),
                Some("down") => (0.0, amount.unwrap_or(300.0)),
                Some("left") => (-(amount.unwrap_or(300.0)), 0.0),
                Some("right") => (amount.unwrap_or(300.0), 0.0),
                _ => (0.0, amount.unwrap_or(300.0)),
            };
            let (tx, rx) = oneshot::channel();
            br.send(BrowserCommand::Scroll {
                selector,
                x,
                y,
                resp: tx,
            })
            .await
            .map_err(|e| e.to_string())?;
            tokio::time::timeout(Duration::from_secs(OP_TIMEOUT_SECS), rx)
                .await
                .map_err(|_| "timeout".to_string())?
                .map_err(|_| "channel closed".to_string())??;
            Ok(serde_json::json!({ "scrolled": true }))
        }
        BatchOperation::Resize {
            width,
            height,
            preset,
        } => {
            let (w, h) = match preset.as_deref() {
                Some("mobile") => (375, 812),
                Some("tablet") => (768, 1024),
                Some("desktop") => (1280, 720),
                Some("wide") => (1920, 1080),
                _ => (
                    width.unwrap_or(DEFAULT_VIEWPORT_W),
                    height.unwrap_or(DEFAULT_VIEWPORT_H),
                ),
            };
            let (tx, rx) = oneshot::channel();
            br.send(BrowserCommand::Resize {
                width: w,
                height: h,
                resp: tx,
            })
            .await
            .map_err(|e| e.to_string())?;
            tokio::time::timeout(Duration::from_secs(OP_TIMEOUT_SECS), rx)
                .await
                .map_err(|_| "timeout".to_string())?
                .map_err(|_| "channel closed".to_string())??;
            Ok(serde_json::json!({ "resized": [w, h] }))
        }
    }
}

async fn network_handler(State(state): State<DebugState>) -> impl IntoResponse {
    let map = state.network.read().await;
    let mut resources: Vec<NetworkResource> = map.values().cloned().collect();
    resources.sort_by(|a, b| {
        a.started
            .partial_cmp(&b.started)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ResponseJson(ApiResponse::ok(NetworkResponse { resources }))
}

async fn performance_handler(State(state): State<DebugState>) -> impl IntoResponse {
    let br = match ensure_browser(&state).await {
        Ok(br) => br,
        Err(reason) => return browser_unavailable::<PerformanceMetrics>(reason).await,
    };
    let (tx, rx) = oneshot::channel();
    if br
        .send(BrowserCommand::Performance { resp: tx })
        .await
        .is_err()
    {
        return chan_closed::<PerformanceMetrics>();
    }
    await_op(rx).await
}

async fn websocket_handler(State(state): State<DebugState>) -> impl IntoResponse {
    let map = state.websockets.read().await;
    let connections: Vec<WebSocketConn> = map.values().cloned().collect();
    let active_count = connections
        .iter()
        .filter(|c| c.state == "open" || c.state == "connecting")
        .count() as u32;
    ResponseJson(ApiResponse::ok(WebSocketInfo {
        active_count,
        connections,
    }))
}

async fn source_map_handler(Json(req): Json<SourceMapRequest>) -> impl IntoResponse {
    let frames = parse_wasm_stack(&req.stack);
    ResponseJson(ApiResponse::ok(SourceMapResponse {
        frames,
        raw: req.stack,
    }))
}

fn parse_wasm_stack(stack: &str) -> Vec<StackFrame> {
    let mut frames = Vec::new();
    for line in stack.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let raw = line.to_string();
        let (func, rest) = if let Some(at_pos) = line.find(" at ") {
            (Some(line[..at_pos].trim().to_string()), &line[at_pos + 4..])
        } else {
            (None, line)
        };
        let (file, line_num, col) = if let Some(paren_start) = rest.find('(') {
            let inner = if let Some(paren_end) = rest.rfind(')') {
                &rest[paren_start + 1..paren_end]
            } else {
                &rest[paren_start + 1..]
            };
            parse_location(inner)
        } else {
            parse_location(rest)
        };
        frames.push(StackFrame {
            file,
            line: line_num,
            col,
            func,
            raw,
        });
    }
    frames
}

fn parse_location(s: &str) -> (String, Option<u32>, Option<u32>) {
    let s = s.trim();
    if let Some(colon_pos) = s.rfind(':') {
        let after_colon = &s[colon_pos + 1..];
        if let Ok(col) = after_colon.parse::<u32>() {
            let before_col = &s[..colon_pos];
            if let Some(colon2) = before_col.rfind(':') {
                if let Ok(line) = before_col[colon2 + 1..].parse::<u32>() {
                    return (before_col[..colon2].to_string(), Some(line), Some(col));
                }
            }
            return (before_col.to_string(), None, Some(col));
        }
    }
    (s.to_string(), None, None)
}

// ── Helpers ───────────────────────────────────────────────────────────────

fn chan_closed<T: Serialize>() -> (StatusCode, ResponseJson<ApiResponse<T>>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        ResponseJson(ApiResponse::<T>::err("Browser channel closed")),
    )
}

async fn await_op<T: Serialize>(
    rx: oneshot::Receiver<Result<T, String>>,
) -> (StatusCode, ResponseJson<ApiResponse<T>>) {
    match tokio::time::timeout(Duration::from_secs(OP_TIMEOUT_SECS), rx).await {
        Ok(Ok(Ok(d))) => (StatusCode::OK, ResponseJson(ApiResponse::ok(d))),
        Ok(Ok(Err(e))) => (StatusCode::BAD_REQUEST, ResponseJson(ApiResponse::err(e))),
        Ok(Err(_)) => chan_closed::<T>(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            ResponseJson(ApiResponse::err("Operation timed out")),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BrowserCommand, OwnerKind, ProfileSpec, attach_version_url, backend_label_for,
        parse_profile_dir, pick_page_target, png_dimensions_from_base64, profile_dir_for,
        profile_dir_from_env, resolve_url, valid_owner_id, watchdog_tick,
    };
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// The label every backend reports. `Auto` is how a default build ships,
    /// so its "chromium" is load-bearing for `/info`; the wry arm is the one
    /// /console asks, and an untested arm let a wry request read as chromium.
    #[test]
    fn each_backend_reports_its_own_label() {
        use crate::backend::Backend;
        assert_eq!(backend_label_for(Backend::Wry), "wry");
        assert_eq!(backend_label_for(Backend::Chrome), "chrome");
        assert_eq!(backend_label_for(Backend::Chromium), "chromium");
        assert_eq!(backend_label_for(Backend::Edge), "edge");
        assert_eq!(backend_label_for(Backend::Firefox), "firefox");
        assert_eq!(backend_label_for(Backend::Servo), "servo");
        assert_eq!(backend_label_for(Backend::Auto), "chromium");
    }

    /// The count comes back down when the raiser goes away before the spawn
    /// task is started: the guard is made at the raise, and it lowers the
    /// count wherever it is dropped. MUT:in-flight-leak -- make the guard
    /// inside the spawned task instead, and a caller dropped before the task
    /// leaks the count for the life of the process (every later failure then
    /// reads as still starting). The first half is the behaviour; the second
    /// pins where every guard is made, in the source.
    #[test]
    fn the_in_flight_count_does_not_leak_when_the_raiser_goes_away() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        let count = Arc::new(AtomicU64::new(0));
        count.fetch_add(1, Ordering::Relaxed);
        {
            let _guard = super::InFlight(Arc::clone(&count));
            assert_eq!(count.load(Ordering::Relaxed), 1);
        }
        assert_eq!(
            count.load(Ordering::Relaxed),
            0,
            "the count stayed up after the guard was dropped"
        );
        // ...and at every raise, not only the one in ensure_browser: a guard
        // made in two of the three tasks left the third counting for good
        // (measured: a failed boot's `starting` never came down, and two
        // display tests redded). Each raise is followed by its guard, before
        // the task that hands it to the attempt.
        let code = include_str!("engine.rs");
        let mut plain = String::new();
        let mut rest = code;
        while let Some(at) = rest.find("//") {
            plain.push_str(&rest[..at]);
            let end = rest[at..].find('\n').unwrap_or(rest.len() - at);
            rest = &rest[at + end..];
        }
        plain.push_str(rest);
        // Only the engine's own code: this test's string literals name the
        // same spellings and would count as raises.
        let plain = &plain[..plain.find("mod tests {").expect("the tests")];
        let raises = plain.matches(".fetch_add(1, Ordering::Relaxed);").count();
        assert_eq!(raises, 3, "one raise per spawn site: {raises}");
        let guards = plain.matches("let spawn_count_guard = InFlight(").count();
        assert_eq!(guards, raises, "every raise makes its guard");
        let handed = plain.matches(", spawn_count_guard)").count();
        assert_eq!(
            handed, raises,
            "every attempt is handed the guard its raise made"
        );
        let mut rest = plain;
        for _ in 0..raises {
            let raise = rest
                .find(".fetch_add(1, Ordering::Relaxed);")
                .expect("the raise");
            let guard = rest[raise..]
                .find("let spawn_count_guard = InFlight(")
                .expect("the guard");
            let spawn = rest[raise..]
                .find("tokio::spawn(async move {")
                .expect("the spawn");
            assert!(
                guard < spawn,
                "a raise without its guard before the task: {raise} {guard} {spawn}"
            );
            // ...and no await between the raise and the guard: that window is
            // the leak (a caller that goes away in an await drops the future
            // with the count still up). A guard made after the awaits passed
            // the check above (a reviewer moved it and this stayed green).
            assert!(
                !rest[raise..raise + guard].contains(".await"),
                "the guard is made across an await: {:?}",
                &rest[raise..raise + guard]
            );
            rest = &rest[raise + spawn..];
        }
    }

    /// The attach resolution: endpoint forms, page choice, and the refusal
    /// cases. These are the pure halves of attach_ws_url; the proxy-free
    /// client is the same construction wait_for_devtools already pins.
    ///
    /// MUT:attach-empty-endpoint-accepted -- dropping the empty check makes
    /// the empty endpoint fall through to the host check; the refusal case
    /// below is the one witness.
    #[test]
    fn attach_endpoint_forms_resolve_and_refuse() {
        // bare host:port, full URL, trailing json/version: same list URL.
        for endpoint in [
            "127.0.0.1:9222",
            "http://127.0.0.1:9222",
            "http://127.0.0.1:9222/",
            "http://127.0.0.1:9222/json/version",
        ] {
            assert_eq!(
                attach_version_url(endpoint).unwrap(),
                Some("http://127.0.0.1:9222/json/version".to_string()),
                "endpoint form {endpoint} resolves to the version URL",
            );
        }
        // a ws target is used as given (no probing).
        assert_eq!(
            attach_version_url("ws://127.0.0.1:9222/devtools/page/1").unwrap(),
            None,
        );
        // refusals name the problem.
        assert!(attach_version_url("").is_err());
        assert!(attach_version_url("   ").is_err());
        // a bare word still parses as a hostname (curl-compatible); the real
        // refusals are the empty/whitespace forms.
    }

    /// MUT:attach-browser-level-ws — selecting the /json/version socket (or
    /// a non-page target) reds the page-choice case.
    #[test]
    fn attach_picks_the_first_page_target() {
        // MUT:attach-browser-level-ws -- taking the first entry regardless
        // of type (the browser-level socket first) reds the first case.
        let with_browser = r#"[
            {"type":"browser","webSocketDebuggerUrl":"ws://b"},
            {"type":"page","webSocketDebuggerUrl":"ws://p1"}
        ]"#;
        let parsed: serde_json::Value = serde_json::from_str(with_browser).unwrap();
        assert_eq!(
            pick_page_target(&parsed, "http://x/json/list").unwrap(),
            "ws://p1",
        );
        // MUT:attach-socketless-page-fatal -- a socketless page in front
        // must be skipped, not fatal: find+and_then stops at it and answers
        // no page, so dropping the filter-and-find_map reds this case.
        let socketless_first = r#"[
            {"type":"page"},
            {"type":"page","webSocketDebuggerUrl":"ws://p9"}
        ]"#;
        let parsed: serde_json::Value = serde_json::from_str(socketless_first).unwrap();
        assert_eq!(
            pick_page_target(&parsed, "http://x/json/list").unwrap(),
            "ws://p9",
        );
    }

    /// No clock ends a build. A timeout here returned Err while the GTK thread
    /// kept building, and the tab lease in spawn_wry went with the Err: a
    /// webview came up with no slot, and the waiting call got a 503 about a
    /// bound instead of still starting (rounds 26-29). The blocking waits in
    /// wry_backend end when the thread answers or dies. MUT:build-timeout --
    /// put a `recv_timeout` (or a `timeout(` around the attempt) back, and
    /// this fails: the suite's own boots are too quick to reach any bound,
    /// so this is the one witness the fix has.
    #[test]
    fn no_clock_ends_a_build() {
        // A name list cannot be complete, and this one is at its limit: six
        // rounds of review each found the next spelling or the next way to hide
        // one (a bare `use` import, a brace `select!`, a module alias, a
        // `type` alias, a helper that wraps a timer). What it does catch is
        // every shape a real regression here has taken, and the two realistic
        // ones -- a plain timeout, and a wrapper -- are caught and stated in the
        // PR body as a residual risk. A structural replacement (a `send`-style
        // capability so the lease chain *cannot* call a timer) is the right
        // shape if this is ever revisited; a seventh name is not.
        // A clock by its identifier, not by its spelling: six rounds of adding
        // tokens (tokio::time::timeout, recv_timeout, select!(, time::sleep(,
        // Instant::now() +) each met the next alias — a `select!` in brace
        // form, a `sleep` brought in by a `use`, an `Instant` under another
        // name. Any identifier in CLOCK that can end a wait on a timer,
        // however it is spelled or imported, is refused — within the limit
        // stated above; the watchdog's own lines are the one allowance,
        // listed by their text.
        fn idents(s: &str) -> Vec<&str> {
            let mut out = Vec::new();
            let mut start = None;
            for (i, ch) in s.char_indices() {
                let word = ch.is_ascii_alphanumeric() || ch == '_';
                match (word, start) {
                    (true, None) => start = Some(i),
                    (false, Some(a)) => {
                        out.push(&s[a..i]);
                        start = None;
                    }
                    _ => {}
                }
            }
            if let Some(a) = start {
                let end = s.len();
                out.push(&s[a..end]);
            }
            out
        }
        const CLOCK: &[&str] = &[
            "select",
            "timeout",
            "sleep",
            "sleep_until",
            "recv_timeout",
            "timeout_at",
            "interval",
            "Instant",
            "SystemTime",
            "Duration",
            "deadline",
            "elapsed",
            "duration_since",
            "checked_add",
            "checked_sub",
            "as_secs",
            "as_millis",
            "as_micros",
            "as_nanos",
            "TimeDelta",
            "Utc",
            "Local",
            "timestamp",
            "wait_timeout",
            "wait_until",
            "park_timeout",
            "try_recv",
        ];
        // An alias counts: `use std::time::{Duration as Span, Instant as Tog}`
        // at the top of the file gave the body two names the list never saw
        // (a reviewer wrote it and every suite stayed green). Any name the
        // file imports a clock under is read as the clock.
        // The names a `use` gives a clock. The prefix is dropped first: a blind
        // split on commas left `use std::time::` attached to the first item, so
        // `use std::time::Instant as Tog;` registered nothing (a reviewer wrote
        // exactly that and every suite stayed green).
        let aliases = |code: &str| -> Vec<String> {
            let mut out = Vec::new();
            for line in code.lines() {
                let t = line.trim();
                let Some(rest) = t.strip_prefix("use ") else {
                    continue;
                };
                let rest = rest.trim_end_matches(';').trim();
                // The items: what a brace group holds, or the whole path.
                let items: Vec<&str> = match (rest.find('{'), rest.rfind('}')) {
                    (Some(a), Some(b)) if a < b => rest[a + 1..b].split(',').collect(),
                    _ => vec![rest],
                };
                for item in items {
                    let Some((from, to)) = item.split_once(" as ") else {
                        continue;
                    };
                    // The last path segment is the name: `std::time::Instant`
                    // is the clock called `Instant`.
                    let from = from.trim().rsplit(':').next().unwrap_or("").trim();
                    let to = to.trim().trim_end_matches(['}', ';']).trim();
                    if CLOCK.contains(&from) {
                        out.push(to.to_string());
                    }
                }
            }
            out
        };
        let has_clock_in = |body: &str, code: &str| {
            let extra = aliases(code);
            idents(body)
                .iter()
                .any(|w| CLOCK.contains(w) || extra.iter().any(|a| a == w))
        };
        let has_clock = |s: &str| has_clock_in(s, s);
        // The watchdog's own lines in spawn_wry — the idle clock, which is its
        // business and not a bound on the build — by their text, and nothing
        // else: a clock anywhere else in that function is refused.
        const SPAWN_WRY_ALLOWED: &[&str] = &[
            "last_activity: Arc<Mutex<Instant>>,",
            "let idle_timeout = Duration::from_secs(idle_secs);",
            "if !watchdog_tick(&watch_tx, Duration::from_secs(2)).await {",
            "if should_recycle(up, watch_activity.lock().await.elapsed(), idle_timeout) {",
            "tracing::info!(idle_secs, \"idle timeout — closing the webview\");",
            "*last_activity.lock().await = Instant::now();",
        ];
        let has_clock_wry = |s: &str, code: &str| {
            s.lines().any(|line| {
                let t = line.trim();
                has_clock_in(t, code) && !SPAWN_WRY_ALLOWED.contains(&t)
            })
        };
        let strip = |s: &str| -> String {
            s.lines()
                .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // The five build functions of wry_backend use no clock at all: no timer,
        // no Instant, no Duration. A hand-rolled deadline there (Instant plus a
        // loop) left every suite green — the four spellings above do not see it.
        // A function's body by its braces, from the first `{` after its name to
        // the one that closes it. The earlier cut ran to the next `async fn` and
        // so swallowed a plain `fn` that followed (spawn_attempt's body read as
        // holding boot_wait's Duration; build_instance's ran to the end of the
        // file, into this test module).
        let body_of = |code: &str, name: &str| -> String {
            let at = code
                .find(name)
                .unwrap_or_else(|| panic!("{name} not found"));
            let rest = &code[at + name.len()..];
            // Braces inside strings and comments are not the function's: a `}`
            // in either hid a clock from the scan (a reviewer wrote both and
            // every suite stayed green), so they are blanked out first — the
            // same length, so the offsets still line up.
            let mut blanked = String::with_capacity(rest.len());
            let mut chars = rest.chars().peekable();
            let mut in_line = false;
            let mut in_str = false;
            while let Some(ch) = chars.next() {
                if in_line {
                    if ch == '\n' {
                        in_line = false;
                        blanked.push(ch);
                    } else {
                        blanked.push(' ');
                    }
                    continue;
                }
                if in_str {
                    if ch == '\\' {
                        blanked.push(' ');
                        if chars.next().is_some() {
                            blanked.push(' ');
                        }
                        continue;
                    }
                    if ch == '"' {
                        in_str = false;
                    }
                    blanked.push(' ');
                    continue;
                }
                if ch == '/' && chars.peek() == Some(&'/') {
                    in_line = true;
                    blanked.push(' ');
                    continue;
                }
                if ch == '"' {
                    in_str = true;
                    blanked.push(' ');
                    continue;
                }
                blanked.push(ch);
            }
            let rest = blanked.as_str();
            let open = rest
                .find('{')
                .unwrap_or_else(|| panic!("{name} has no body"));
            let mut depth = 0usize;
            let mut end = rest.len();
            for (i, ch) in rest[open..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            strip(&rest[open..end])
        };
        // A clock reached through a helper is still a clock on the chain. The
        // five build functions may call only what this file defines with no
        // clock of its own: a module-level `fn wait_built(rx) { rx.recv_timeout(..) }`
        // passed every spelling check above because the build functions
        // themselves named no clock (a reviewer wrote it and the witness stayed
        // green). So the scan is transitive: every `name(` the body calls that
        // is a `fn name` in wry_backend is read too, and refused if IT carries
        // a clock. The closure is a bound: a helper that calls a helper is read
        // one level deep per call site, which covers the shapes seen.
        let transitive = |body: &str, code: &str| -> bool {
            for ident in idents(body) {
                let Some(def) = code.find(&format!("fn {ident}(")) else {
                    continue;
                };
                let helper = body_of(code, &format!("fn {ident}("));
                let _ = def;
                if has_clock_in(&helper, code) {
                    return true;
                }
            }
            false
        };
        // The build's own chain in wry_backend: start, new, new_locked,
        // loop_handle and build_instance. A 45 s clock around the spawn_blocking
        // inside start left every suite green — the witness read two spellings,
        // and the round-29 bug lived in this file. Each function's code, read
        // past its signature.
        let wry_backend = include_str!("wry_backend.rs");
        for name in [
            "pub async fn start(",
            "pub fn new(",
            "fn new_locked(",
            "fn loop_handle(",
            "fn build_instance(",
        ] {
            let body = body_of(wry_backend, name);
            let body_aliased = has_clock_in(&body, wry_backend);
            assert!(body.trim().len() > 40, "{name} read an empty body");
            assert!(
                !body_aliased,
                "wry_backend's {name} carries a clock: a cancelled build drops its lease"
            );
            assert!(
                !transitive(&body, wry_backend),
                "wry_backend's {name} reaches a clock through a helper: a cancelled build drops its lease"
            );
        }
        // Every function on the chain that holds the tab lease on the wry
        // path, code only, read past its own signature (a search from the
        // start finds the signature and reads nothing — a reviewer put the
        // bound back and the witness stayed green). A clock on any one of
        // them cancels the future and drops the lease while the build goes
        // on. spawn_browser is read only from the lease to the hand-over to
        // spawn_wry: its Chromium choreography keeps its own short clocks.
        let code = include_str!("engine.rs");
        // Only the engine's own code: this test's string literals name the
        // same spellings and would be read as the thing they describe.
        let code = &code[..code.find("mod tests {").expect("the tests")];
        for name in [
            "async fn spawn_attempt(",
            "async fn spawn_with_guard(",
            "async fn spawn_wry(",
        ] {
            let body = body_of(code, name);
            let body_aliased = has_clock_in(&body, code);
            assert!(body.trim().len() > 40, "{name} read an empty body");
            // spawn_wry keeps the watchdog's idle clock; the other two keep none.
            let bounded = if name.contains("spawn_wry") {
                has_clock_wry(&body, code)
            } else {
                body_aliased
            };
            assert!(
                !bounded,
                "{name} is bounded again: a cancelled attempt drops its lease"
            );
        }
        // The acquire lives in the spawn arm of the attach/spawn match; the
        // attach arm returns before it and deliberately holds no lease.
        let lease_at = code
            .find("false => Some(TabLease::acquire(opts.tab_override)?")
            .expect("the lease");
        let hand_at = code[lease_at..]
            .find("return spawn_wry(")
            .expect("the hand-over");
        let between = strip(&code[lease_at..lease_at + hand_at]);
        assert!(
            !has_clock(&between),
            "a clock between the lease and spawn_wry drops the lease"
        );
        // ...and the three tasks that call it: a clock around the call, in
        // the task the raise started, is the same lease drop one line out
        // (a reviewer wrapped the await at the call and every suite stayed
        // green). Each task body, from its tokio::spawn to its close.
        let mut rest = code;
        let mut tasks = 0;
        while let Some(at) = rest.find("spawn_with_guard(&") {
            let open = rest[..at]
                .rfind("tokio::spawn(async move {")
                .expect("the task");
            let close = rest[at..].find("});").expect("the task's close") + at;
            let task = strip(&rest[open..close]);
            tasks += 1;
            assert!(
                !has_clock(&task),
                "a clock in the task that calls spawn_with_guard drops the lease: {task}"
            );
            rest = &rest[close..];
        }
        assert_eq!(tasks, 3, "one task per raise: {tasks}");
    }

    /// MUT:built-flag-one-callback -- move the map clear or the flag drop out
    /// of close()'s single on_main callback and this fails: two callbacks are
    /// the round-37 window (an empty map still marked built).
    /// MUT:new-locked-reaches-build-lock -- take the build lock again inside
    /// new_locked (it is held by the caller) and this fails: that is a
    /// permanent deadlock on a non-reentrant mutex.
    /// The build flag is an atomic, not a mutex: there is no guard to hold, leak
    /// or carry across the caller's wait. Six rounds of text pins over a mutex
    /// each met the next spelling (a helper returning the guard, a destructure,
    /// mem::forget, Box::leak, Rc::into_raw, a sink, a trait method) because a
    /// text pin cannot prove a negative; this one is a type.
    #[test]
    fn the_built_flag_is_an_atomic_and_the_map_moves_with_it() {
        let code = include_str!("wry_backend.rs");
        let body = |name: &str| {
            let at = code.find(name).expect(name);
            let rest = &code[at + name.len()..];
            let open = rest.find('{').expect("the body");
            let mut depth = 0usize;
            let mut end = rest.len();
            for (i, ch) in rest[open..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            &rest[open..end]
        };
        // The flag's type: an atomic. A mutex would bring its guard back.
        assert!(
            code.contains("built: AtomicBool,"),
            "the build flag is not an atomic: a mutex guard is what six rounds could not pin"
        );
        assert!(
            !code.contains("built: Mutex<bool>"),
            "the build flag is a mutex again"
        );
        // Nothing locks it: no guard anywhere.
        assert!(
            !code.contains(".built.lock()"),
            "something locks the build flag: a guard is back"
        );
        // The read is one atomic load, in the function new_locked calls.
        let flag_fn = body("fn flag_needs_build(");
        assert!(
            flag_fn.contains(".built.load(Ordering::Acquire)"),
            "flag_needs_build does not load the atomic"
        );
        // Build sets it, close clears it, each inside its own GTK-thread callback.
        let build = body("fn build_instance(");
        let raise = build
            .find(".built.store(true, Ordering::Release)")
            .expect("the raise");
        let insert = build.find("instances.insert(").expect("the insert");
        assert!(
            raise < insert,
            "the flag is raised after the insert: a close between them is the round-37 window"
        );
        let between = &build[raise..insert];
        assert!(
            !between.contains('?') && !between.contains("return Err"),
            "a fallible step sits between the raise and the insert: {between:?}"
        );
        let close = body("async fn close(&self)");
        let clear = close.find("instances.clear()").expect("the clear");
        let drop = close
            .find(".built.store(false, Ordering::Release)")
            .expect("the drop");
        assert!(
            clear < drop,
            "the flag is dropped before the map is cleared"
        );
        // ...in ONE GTK-thread callback: split into two on_main calls, the map
        // is empty while the flag still says built, and a new_locked landing
        // between them skips the build (round 37). Slice the callback body
        // from its opening brace to its close and require both inside it, and
        // that close() schedules exactly one callback.
        let callback_at = close.find("on_main(move || {").expect("the callback");
        // Brace-matched INSIDE close()'s own body (the whole file's first
        // on_main belongs to another function).
        let rest = &close[callback_at + "on_main(move || {".len()..];
        let mut depth = 1usize;
        let mut end = rest.len();
        for (i, ch) in rest.char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let callback = &rest[..end];
        assert_eq!(
            close.matches("on_main(").count(),
            1,
            "close() schedules more than one GTK callback: {close}"
        );
        assert!(
            callback.contains("instances.clear()")
                && callback.contains(".built.store(false, Ordering::Release)"),
            "the map clear and the flag drop are not in close()'s one callback: {callback}"
        );
        // ...and new_locked reads it through the function, without a lock of
        // any kind: there is nothing left to hold across the wait.
        let new_locked = body("fn new_locked(");
        assert!(
            new_locked.contains("flag_needs_build(&handle)"),
            "new_locked does not read the flag through the function"
        );
        let new_locked_code: String = new_locked
            .lines()
            .map(|l| l.split_once("//").map_or(l, |(c, _)| c))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !new_locked_code.contains(".lock()"),
            "new_locked takes a lock: a guard held here would live across its wait: {new_locked_code:?}"
        );
        // ...and it does not reach a lock by another name: `.lock()` is a
        // spelling, `build_lock()` is the lock (a reviewer added
        // `let _again = build_lock();` here, the pin stayed green and the
        // display suite froze for good). Only the one function on the chain
        // may be called; any other lock-taking name is refused.
        assert!(
            !new_locked_code.contains("build_lock("),
            "new_locked takes the build lock again: the caller holds it: {new_locked_code:?}"
        );
        // The identifiers new_locked names, by the same word rule the clock
        // witness uses (alphanumeric or underscore), so a lock reached under a
        // `std::sync::Mutex::lock(` path is seen as `lock` too.
        let words = new_locked_code
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty());
        for ident in words {
            assert!(
                ident != "lock" && ident != "try_lock" && ident != "read" && ident != "write",
                "new_locked reaches a lock by name {ident:?}: {new_locked_code:?}"
            );
        }
    }
    /// The slot probe's pre-connect sample count is the witness for a lease
    /// taken only once the browser is up; reverting it to the old skip let the
    /// regression through with /info reporting tabs_used 0 until connected (a
    /// reviewer did both and every suite stayed green). Pinned in the source
    /// where the witness lives, because a test cannot catch its own revert.
    /// MUT:slot-samples -- put the old `break if taken { lowest } else {
    /// usize::MAX }` back and this fails.
    #[test]
    fn the_slot_probe_counts_its_pre_connect_samples() {
        let probe = include_str!("../tests/wry_lifecycle.rs");
        assert!(
            probe.contains("} else if samples >= 3 {"),
            "the slot probe no longer counts its pre-connect samples"
        );
        assert!(
            probe.contains("let mut samples = 0usize;"),
            "the slot probe lost its sample counter"
        );
        // ...and the branch's own body: the branch was pinned by two strings, so
        // a branch that answered with usize::MAX still passed (a reviewer wrote
        // it that way).
        assert!(
            probe.contains(
                "} else if samples >= 3 {\n                    0\n                } else {"
            ),
            "the slot probe branch no longer answers 0 (usize::MAX is the old skip)"
        );
        // ...and the counter advances where the slot reads free: the declaration
        // and the branch were pinned, and the one statement that counts went
        // missing with both still in place (a reviewer deleted it and every
        // suite stayed green — round 27's shape); then its presence was pinned
        // and it moved out of the branch with the pin still green.
        let free_at = probe.find("if used == 0 {").expect("the free branch");
        let count_at = probe.find("samples += 1;").expect("the count");
        let continue_at = probe[free_at..]
            .find("continue;")
            .expect("the free branch's continue")
            + free_at;
        assert!(
            free_at < count_at && count_at < continue_at,
            "the count is no longer taken where the slot reads free: {free_at} {count_at} {continue_at}"
        );
    }
    /// MUT:still-starting-only-in-flight -- the inverse of the condition, or
    /// an unconditional "still starting", and the last two assertions fail.
    #[test]
    fn the_wait_running_out_says_still_starting_only_while_a_spawn_is_in_flight() {
        // The decision itself: still starting only while a spawn is in flight;
        // an older failure stands otherwise, and with neither the plain fact.
        let last = super::exhausted_wait_reason(None, false);
        assert!(last.contains("No browser available"), "{last}");
        let stands = super::exhausted_wait_reason(Some("tab cap reached (1/1)"), false);
        assert_eq!(stands, "tab cap reached (1/1)");
        let starting = super::exhausted_wait_reason(Some("tab cap reached (1/1)"), true);
        assert!(starting.contains("still starting"), "{starting}");
        // ...and the call site passes the flag as it is read. A reviewer
        // forced it to true there, and deleted the write altogether, with
        // every suite green and the false reason on the wire.
        let source = include_str!("engine.rs");
        let code = source[..source
            .rfind("\n#[cfg(test)]\nmod tests")
            .map(|at| at + 1)
            .expect("the test module")]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            code.matches("let in_flight = state.spawns_in_progress.load(Ordering::Relaxed) > 0;")
                .count(),
            1
        );
        // The reason is bound once and then both stored and returned: the
        // store keeps /info honest, the return keeps the caller's answer
        // off the shared slot (a concurrent spawn clears it between the two).
        assert!(
            code.contains("exhausted_wait_reason(slot.as_deref(), in_flight)")
                && code.contains("*slot = Some(reason.clone());")
                && code.contains("let mut slot = state.spawn_error.write().await;"),
            "the write no longer passes the flag it read"
        );
        // ...and the flag is loaded under that guard, not before it. The three
        // strings above can all be present with the load moved back above the
        // guard (round 42, mutation lane: lib 63/63 green, every display suite
        // green). Position is what makes the read and the fold one step, so the
        // position is what this reads.
        {
            let ensure = &code[code
                .find("async fn ensure_browser(")
                .expect("ensure_browser")..];
            let guard_at = ensure
                .find("let mut slot = state.spawn_error.write().await;")
                .expect("the guard");
            let load_at = ensure
                .find("spawns_in_progress.load(Ordering::Relaxed)")
                .expect("the flag load");
            let fold_at = ensure
                .find("exhausted_wait_reason(slot.as_deref()")
                .expect("the fold");
            assert!(
                guard_at < load_at && load_at < fold_at,
                "the flag is not read under the guard: guard {guard_at}, load {load_at}, fold {fold_at}"
            );
        }
        // ...and the flag is bound exactly once in ensure_browser: a second
        // `let in_flight = true;` after the pinned line shadowed it while the
        // text still read right (a reviewer did that; the behavioural pin
        // caught it, this one did not). MUT:in-flight-shadow -- add the
        // shadow, and this fails.
        let ensure_start = code
            .find("async fn ensure_browser(")
            .expect("ensure_browser");
        // Past the signature: a search for the next `async fn ` from the start
        // would find the signature itself and leave an empty body.
        let ensure_body = &code[ensure_start + "async fn ".len()..];
        let ensure_body =
            &ensure_body[..ensure_body.find("async fn ").unwrap_or(ensure_body.len())];
        // Every form a binding of that name can take: `let in_flight = …`,
        // `let in_flight: bool = …`, `let mut in_flight = …`, and the
        // destructuring one `let (in_flight,) = (true,);`. Two narrower
        // spellings were green under a shadow (the behavioural pin caught
        // both). MUT:in-flight-shadow -- add any second binding, in any of
        // these forms, and this fails.
        // The pattern is what precedes the first `=`, with comments gone (a
        // reviewer put an `=` inside a comment before the name and the census
        // read the pattern as ending there), and the name must stand alone as
        // an identifier (another bound `in_flight_copy`, which is a use, and
        // the census counted it as a binding).
        // ensure_browser's body is already on one line, so a whole-body comment
        // strip would take everything after the first `//` with it; the strip
        // is done on the `let` statement alone, and only its pattern — the
        // text before the first `=` outside a comment — is read.
        let mut bindings = 0;
        let mut rest = ensure_body;
        while let Some(at) = rest.find("let ") {
            let tail = &rest[at + 4..];
            let end = tail.find(';').unwrap_or(tail.len());
            let statement = strip_comments(&tail[..end]);
            let pattern = statement.split('=').next().unwrap_or("");
            let names: Vec<&str> = pattern
                .split(['(', ')', ':', ',', ' '])
                .map(str::trim)
                .filter(|w| !w.is_empty() && *w != "mut")
                .collect();
            if names.contains(&"in_flight") {
                bindings += 1;
            }
            rest = &tail[end.min(tail.len())..];
        }
        assert_eq!(
            bindings, 1,
            "in_flight is bound more than once in ensure_browser"
        );
        // ...and a replacement spawn starts with no failure on record: the
        // stale handle is dropped, the record is cleared, and only then is
        // the spawn started. With the clear gone, the branch below it read a
        // previous refusal into a spawn still in flight and answered 503 with
        // it (a reviewer deleted the line and all fourteen lifecycle tests
        // stayed green). MUT:spawn-error-cleared -- drop or move the clear,
        // and the next assertion fails.
        let ensure = &code[code
            .find("async fn ensure_browser(")
            .expect("ensure_browser")..];
        let at = |needle: &str| ensure.find(needle).unwrap_or(usize::MAX);
        let drop = at("state.browser.write().await.take();");
        let raise = at("state.spawns_in_progress.fetch_add(1,");
        let clear = at("*state.spawn_error.write().await = None;");
        // The FIRST spawn after ensure_browser begins, not the first after the
        // clear: a moved clear lands behind the same spawn, and a search that
        // starts at the clear would still find it (a reviewer moved the clear
        // past the spawn and every suite stayed green).
        let spawn = at("tokio::spawn(async move {");
        // Not vacuous: the spawn must exist at all (a re-spelled spawn with a
        // moved clear would otherwise compare against usize::MAX and pass).
        assert!(
            spawn != usize::MAX,
            "ensure_browser no longer starts its replacement with tokio::spawn"
        );
        // Raise first of all: a call that lands after the drop, or after the
        // clear, must not read no-browser/no-failure/no-spawn and answer
        // "No browser available". Measured in the gap after the drop
        // (261 of 288 widened) and after the clear (492 of 500 widened).
        // MUT:raise-before-clear -- move the raise behind the drop or the
        // clear, and this fails.
        assert!(
            raise < drop && drop < clear && clear < spawn,
            "raise, then drop, then clear, then spawn: {raise} {drop} {clear} {spawn}"
        );
        // ...and the count is raised by the caller immediately before each
        // spawn, not inside the task: moving it into the spawned closure —
        // the faithful revert of the window a seams reviewer measured — left
        // every suite green, because that window is microseconds wide and only
        // sampling could see it. A count of raises alone was not enough either
        // (one raise moved into a closure still counted), nor was a search
        // from the clear forward (a raise parked in spawn_attempt was still
        // "before" its spawn), nor was raw text (a commented-out raise still
        // spells the call). MUT:count-raised-by-caller -- move any raise
        // inside its closure, park it elsewhere, comment it out, or drop one,
        // and this fails.
        // Comments come off the raw source, before any whitespace is folded:
        // folding first left one line, and a line comment then ate the rest.
        let flat = strip_comments(
            &source[..source
                .rfind("\n#[cfg(test)]\nmod tests")
                .map(|at| at + 1)
                .expect("the test module")],
        );
        // A raise is `spawns_in_progress` followed, past any whitespace, by the
        // call head `.fetch_add(1,` — whatever the ordering is called, short path
        // or `std::sync::atomic::Ordering::…` (two mutation lanes added a fourth
        // raise, once as SeqCst and once spelled the long way, and needles that
        // demanded `Ordering::` right after the argument let both through,
        // leaving the count above zero for good). The id counter's own raise is
        // on another receiver and is not one.
        let receiver = "spawns_in_progress";
        // The ordering's spelling is not the raise's identity: `Ordering::Relaxed`
        // and `std::sync::atomic::Ordering::Relaxed` (the tree has both) are the
        // same call, and a needle that demanded the short path let a fourth raise
        // spelled the long way through.
        let call = ".fetch_add(1,";
        let raises_at = |text: &str| -> Vec<usize> {
            let mut found = Vec::new();
            let mut from = 0;
            while let Some(at) = text[from..].find(receiver) {
                let at = from + at;
                let after = &text[at + receiver.len()..];
                if after.trim_start().starts_with(call) {
                    found.push(at);
                }
                from = at + receiver.len();
            }
            found
        };
        let spawn_text = "tokio::spawn(async move {";
        let mut raises = 0;
        let mut cursor = 0;
        while let Some(found) = flat[cursor..].find("spawn_with_guard(&") {
            let call_at = cursor + found;
            let spawn_at = flat[..call_at]
                .rfind(spawn_text)
                .expect("every spawn_with_guard runs in a task");
            assert!(
                !flat[spawn_at..call_at].contains("spawn_with_guard("),
                "the call at {call_at} is not directly inside its spawn"
            );
            // The raise is the last one before the spawn, and nothing that
            // opens a block sits between them: a raise moved into a closure is
            // behind the spawn's own brace, and one parked in another function
            // is behind that function's. Plain bindings in between are fine.
            let before = &flat[..spawn_at];
            let raise_at = raises_at(before).last().copied().unwrap_or(usize::MAX);
            // After the increment call, up to the spawn: a SeqCst raise is
            // still a raise (a mutation lane added one and the Relaxed-only
            // needle stayed green, leaving the count above zero for good).
            let tail = &before[raise_at.saturating_add(receiver.len())..];
            let after_call = match tail.find(");") {
                Some(end) => &tail[end + 1..],
                None => tail,
            };
            let between = after_call;
            assert!(
                raise_at < spawn_at && !between.contains('{'),
                "the spawn at {spawn_at} is not preceded by a raise in its own block; between: {between:?}"
            );
            raises += 1;
            cursor = call_at + 1;
        }
        assert_eq!(raises, 3, "one raise per spawn site");
        // ...and no raise anywhere else, whatever its ordering: a fourth one
        // leaves the count above zero for good and /engine says starting for
        // ever. MUT:count-raised-by-caller -- add one, in either ordering, and
        // this fails.
        assert_eq!(
            raises_at(&flat).len(),
            3,
            "a raise outside the three spawn sites"
        );

        let guard_at = flat.find("async fn spawn_with_guard(").expect("the spawn");
        let label_at = flat[guard_at..]
            .find("set_engine_label(")
            .expect("the label");
        assert!(
            !flat[guard_at..guard_at + label_at].contains("fetch_add"),
            "the task raises the count instead of the caller"
        );
    }

    /// Code with both comment forms removed and runs of whitespace collapsed —
    /// what the order pins read, so that a line commented out does not spell
    /// the call it used to.
    fn strip_comments(code: &str) -> String {
        let mut code = code.to_string();
        while let Some(open) = code.find("/*") {
            match code[open..].find("*/") {
                Some(close) => code.replace_range(open..open + close + 2, ""),
                None => code.truncate(open),
            }
        }
        code.lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// MUT:boot-wait-cap -- drop the cap and the last assertion fails (and a
    /// request made with that value panics on the deadline arithmetic).
    #[test]
    fn the_boot_wait_is_capped_and_defaults_when_unreadable() {
        use std::time::Duration;
        assert_eq!(super::boot_wait_from(None), Duration::from_secs(20));
        assert_eq!(
            super::boot_wait_from(Some("not a number")),
            Duration::from_secs(20)
        );
        assert_eq!(super::boot_wait_from(Some(" 0 ")), Duration::ZERO);
        assert_eq!(super::boot_wait_from(Some("45")), Duration::from_secs(45));
        assert_eq!(super::boot_wait_from(Some("999")), Duration::from_secs(300));
        assert_eq!(
            super::boot_wait_from(Some(&u64::MAX.to_string())),
            Duration::from_secs(300)
        );
    }

    /// MUT:idle-during-boot -- drop the "connected" condition and a browser that
    /// is still starting is recycled the moment it comes up whenever the boot
    /// outlasts the timeout.
    #[test]
    fn a_browser_that_is_still_starting_is_never_idle() {
        use std::time::Duration;
        let timeout = Duration::from_secs(1);
        assert!(!super::should_recycle(
            false,
            Duration::from_secs(300),
            timeout
        ));
        assert!(super::should_recycle(true, Duration::from_secs(2), timeout));
        // Exactly at the timeout counts as idle: the comparison is inclusive,
        // and a mutation review found the other cases did not sit on the
        // boundary, so `>= -> >` survived.
        assert!(super::should_recycle(true, timeout, timeout));
        assert!(!super::should_recycle(
            true,
            timeout - Duration::from_millis(1),
            timeout
        ));
        // Zero disables, for a browser that is up.
        assert!(!super::should_recycle(
            true,
            Duration::from_secs(300),
            Duration::ZERO
        ));
    }

    /// The tick's own test says nothing about the two loops that must call it:
    /// a mutation review reverted the Chromium loop to a plain sleep and every
    /// test stayed green. So the call sites are pinned where they live — a
    /// count over this file's source, of the one spelling a loop uses.
    /// MUT:watchdog-call-sites -- replace either loop's tick with a sleep and
    /// the count drops.
    #[test]
    fn both_watchdogs_wait_through_the_shared_tick() {
        let source = include_str!("engine.rs");
        // Up to the test module: this test's own spelling of the call would
        // otherwise count.
        let code = &source[..source
            .rfind("\n#[cfg(test)]\nmod tests")
            .map(|at| at + 1)
            .expect("the test module")];
        // Code only: a call that is commented out still spells the call, and a
        // count over raw text stayed green with both loops commented out. Both
        // comment forms: a reviewer closed the `//` hole and left the
        // `/* */` one green.
        let mut code = code.to_string();
        while let Some(open) = code.find("/*") {
            match code[open..].find("*/") {
                Some(close) => code.replace_range(open..open + close + 2, ""),
                None => code.truncate(open),
            }
        }
        let code: String = code
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(code.matches("if !watchdog_tick(&watch_tx").count(), 2);
    }

    /// MUT:watchdog-exit -- let the tick wait out its interval regardless of
    /// the receiver, and this only ends at the test's own bound (or never).
    #[tokio::test]
    async fn a_watchdog_tick_ends_when_its_browser_is_gone() {
        let (tx, rx) = tokio::sync::mpsc::channel::<BrowserCommand>(1);
        drop(rx);
        let tick = tokio::time::timeout(
            Duration::from_secs(5),
            watchdog_tick(&tx, Duration::from_secs(3600)),
        )
        .await;
        assert_eq!(
            tick,
            Ok(false),
            "the tick must end as soon as the receiver is gone"
        );
        // With a live receiver the interval runs its course.
        let (tx, _rx) = tokio::sync::mpsc::channel::<BrowserCommand>(1);
        let tick = tokio::time::timeout(
            Duration::from_secs(5),
            watchdog_tick(&tx, Duration::from_millis(20)),
        )
        .await;
        assert_eq!(tick, Ok(true));
    }

    #[test]
    fn resolve_url_passes_absolute_schemes_through() {
        // Every scheme the single /navigate handler accepts must also be
        // accepted by the batch op (regression for the batch-URL mangling bug).
        for url in [
            "http://example.com",
            "https://example.com",
            "about:blank",
            "data:text/html,<p>hi",
            "blob:abc",
            "file:///tmp/x.html",
        ] {
            assert_eq!(
                resolve_url("http://localhost:3000/", url),
                url,
                "url = {url}"
            );
        }
        // Relative paths join to the base.
        assert_eq!(
            resolve_url("http://localhost:3000/", "/foo"),
            "http://localhost:3000//foo"
        );
        assert_eq!(
            resolve_url("http://localhost:3000/", "foo"),
            "http://localhost:3000/foo"
        );
    }

    #[test]
    fn png_dimensions_decode_real_header() {
        // A 1×1 PNG (8-byte sig + IHDR with width=1,height=1), base64-encoded.
        const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+M8AAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
        assert_eq!(png_dimensions_from_base64(PNG_1X1_B64), Some((1, 1)));
    }

    #[test]
    fn png_dimensions_rejects_garbage() {
        assert_eq!(png_dimensions_from_base64("not-a-png"), None);
        assert_eq!(png_dimensions_from_base64(""), None);
    }

    // MUT:owner-id-whitelist -- widen valid_owner_id to accept '.' or '/' and
    // the traversal test below goes red.
    #[test]
    fn owner_ids_reject_path_traversal() {
        for bad in ["", "..", "a/b", "a\\b", "a b", ".hidden"] {
            assert!(!valid_owner_id(bad), "{bad:?} must be rejected");
        }
        let long = "x".repeat(65);
        assert!(!valid_owner_id(&long), "over-long ids must be rejected");
        for good in ["ws-1", "user_2", "A9"] {
            assert!(valid_owner_id(good), "{good:?} must be accepted");
        }
        let max = "y".repeat(64);
        assert!(
            valid_owner_id(&max),
            "a 64-char id is the boundary and must pass"
        );
    }

    /// A Windows drive letter is the one colon that begins a path rather than
    /// the derived form. The first version read `C:\profiles` as a root named
    /// `C` with an unknown kind and refused it, which left the profile policy
    /// unusable on the one platform it was first asked for.
    ///
    /// MUT:drive-letter -- drop the Windows exception and the first assertion
    /// fails; apply it on every platform and the third one does.
    #[test]
    fn profile_env_keeps_a_windows_drive_letter_as_a_path() {
        for raw in ["C:\\profiles", "d:/Users/me/AppData/Local/shirabe"] {
            assert_eq!(
                parse_profile_dir(raw, true),
                Ok(ProfileSpec::Plain(PathBuf::from(raw))),
                "{raw}"
            );
        }
        // Elsewhere the same text is not a drive path: a colon is still the
        // derived form, and this one names an unknown kind.
        assert!(parse_profile_dir("C:\\profiles", false).is_err());
        // The exception is exactly one letter, so a word before the colon is
        // still a root.
        assert_eq!(
            parse_profile_dir("/data:workspace:team-1", true),
            Ok(ProfileSpec::Derived {
                root: PathBuf::from("/data"),
                kind: OwnerKind::Workspace,
                owner: "team-1".to_string(),
            })
        );
        // The exception is a prefix, not a way out of the derived form.
        // MUT:drive-prefix -- exempt the whole value again and this reads the
        // derived form as one plain path.
        assert_eq!(
            parse_profile_dir("C:\\data:workspace:team-1", true),
            Ok(ProfileSpec::Derived {
                root: PathBuf::from("C:\\data"),
                kind: OwnerKind::Workspace,
                owner: "team-1".to_string(),
            })
        );
    }
    // MUT:profile-split -- make both kinds resolve to the same directory and
    // this test goes red.
    #[test]
    fn profile_dir_splits_workspace_from_user() {
        let root = Path::new("/data");
        let workspace = profile_dir_for(root, OwnerKind::Workspace, "team-1").unwrap();
        let user = profile_dir_for(root, OwnerKind::User, "team-1").unwrap();
        assert_eq!(workspace, Path::new("/data/profiles/workspace/team-1"));
        assert_eq!(user, Path::new("/data/profiles/user/team-1"));
        assert_ne!(
            workspace, user,
            "the two kinds must never share a directory"
        );
        assert_eq!(profile_dir_for(root, OwnerKind::User, "../etc"), None);
    }

    // MUT:profile-env-derivation -- accept an unknown kind or stop splitting
    // on ':' and one of these goes red.
    #[test]
    fn profile_env_derives_per_owner_and_refuses_malformed_values() {
        // Environment reads are process-wide, so the cases run serially
        // through one helper that sets, checks and clears the variable.
        fn with_value<T>(value: &str, check: impl FnOnce() -> T) -> T {
            // SAFETY: this test is the only writer of the variable while it
            // runs; cargo keeps tests in one binary on distinct threads, so
            // the set/check/clear window must not overlap another test's. The
            // lib test runner is single-threaded per binary here because the
            // other tests in this module never read the environment.
            unsafe {
                std::env::set_var("SHIRABE_PROFILE_DIR", value);
                let out = check();
                std::env::remove_var("SHIRABE_PROFILE_DIR");
                out
            }
        }
        let plain = with_value("/tmp/scratch", profile_dir_from_env).unwrap();
        assert_eq!(plain, Some(PathBuf::from("/tmp/scratch")));
        let user = with_value("/data:user:alice", profile_dir_from_env).unwrap();
        assert_eq!(user, Some(PathBuf::from("/data/profiles/user/alice")));
        let ws = with_value("/data:workspace:team-1", profile_dir_from_env).unwrap();
        assert_eq!(ws, Some(PathBuf::from("/data/profiles/workspace/team-1")));
        assert!(with_value("/data:guest:alice", profile_dir_from_env).is_err());
        assert!(
            with_value("/data/workspace:team-1", profile_dir_from_env).is_err(),
            "a colon makes it the derived form; a mistyped one is refused, not read as a path"
        );
        assert!(
            with_value("/data:user", profile_dir_from_env).is_err(),
            "a missing owner id is refused"
        );
        assert!(with_value("/data:user:../etc", profile_dir_from_env).is_err());
        assert_eq!(
            profile_dir_from_env().unwrap(),
            None,
            "unset means no pinned profile"
        );
    }
}
