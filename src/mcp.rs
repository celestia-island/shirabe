//! Standalone MCP (Model Context Protocol) server for shirabe.
//!
//! Hosts shirabe's own headless-browser debug HTTP API in-process on an
//! ephemeral loopback port, then exposes its operations as MCP tools over
//! stdio. So an AI coding assistant drives a real headless Chromium — navigate,
//! click, type, evaluate, screenshot — with no separate `shirabe debug` daemon
//! to launch: the one `shirabe mcp` process is both the CDP engine and the MCP
//! server.
//!
//! This is the shirabe half of what `tairitsu-mcp` shipped, but in-process
//! rather than proxying to an external daemon. The vision half (`browser_analyze_screenshot`)
//! joined here too in the 2026-10-17 browser-backbone consolidation.
//!
//! # Usage
//!
//! ```ignore
//! shirabe mcp
//! ```

#![cfg(feature = "mcp")]

use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters, model::*, service::RequestContext, tool, tool_handler,
    tool_router,
};
use schemars::JsonSchema;

use crate::{DebugServerConfig, detect_proxy, start_debug_server};

/// One tool server. Cheap to clone (handles only); the HTTP transport builds a
/// fresh instance per request, so every clone shares one browser.
#[derive(Clone)]
pub(crate) struct Server {
    base_url: Arc<RwLock<String>>,
    http: reqwest::Client,
}

impl Server {
    async fn api(&self, path: &str) -> String {
        let base = self.base_url.read().await.clone();
        format!("{base}/{path}")
    }

    /// The debug API's base URL, waited for.
    ///
    /// The MCP face binds before the debug server behind it answers, and a
    /// call landing in that window — a fraction of a second — used to fail
    /// with "not running" as though the engine were down for good. That is
    /// a transient state, so it is waited for here, bounded. (This is the
    /// short window only. The browser's own boot can take thirty seconds on
    /// a loaded machine; a call that lands in that one is handled by the
    /// debug API, which waits a bounded time and then says the browser is
    /// still starting.)
    async fn ensure_up(&self) -> Result<String, McpError> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let url = self.base_url.read().await.clone();
            if !url.is_empty() {
                return Ok(url);
            }
            if std::time::Instant::now() >= deadline {
                return Err(McpError::internal_error(
                    "Browser engine is not running. Try running the `init` tool first to bootstrap the browser — this may download a pinned Chromium build on first use.",
                    None,
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// What the debug API reports the engine is, or None while that server is
    /// still coming up (or is gone).
    ///
    /// Asks /engine, not /info: /info queries the browser for its viewport,
    /// which counts as activity, so a health check built on it would keep an
    /// idle browser from ever being recycled.
    async fn engine_state(&self) -> Option<(String, bool, bool)> {
        let report = self.http_get("engine", &[]).await.ok()?;
        let data = report.get("data")?;
        let engine = data.get("engine").and_then(Value::as_str)?;
        Some((
            engine.to_string(),
            data.get("connected").and_then(Value::as_bool)?,
            data.get("starting")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ))
    }

    fn tool_result(text: impl Into<String>) -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::text(text)])
    }

    async fn http_post(&self, path: &str, body: Value) -> Result<Value, McpError> {
        let url = self.api(path).await;
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| McpError::internal_error(format!("HTTP request failed: {e}"), None))?;
        Self::answer(path, resp).await
    }

    async fn http_get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, McpError> {
        let base = self.api(path).await;
        // Build the query string manually: shirabe's reqwest is built without the
        // `url`/query feature to stay dependency-light.
        let url = if query.is_empty() {
            base
        } else {
            let qs = query
                .iter()
                .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
                .collect::<Vec<_>>()
                .join("&");
            format!("{base}?{qs}")
        };
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| McpError::internal_error(format!("HTTP request failed: {e}"), None))?;
        Self::answer(path, resp).await
    }

    async fn http_post_expect_ok(&self, path: &str, body: Value) -> Result<(), McpError> {
        self.http_post(path, body).await.map(|_| ())
    }

    /// Read one debug-API answer whole: the JSON on success; the engine's own
    /// message when it answered ok:false; the status when it is not 2xx.
    ///
    /// Every call into the API ends here, in one place, so that no helper can
    /// forget a refusal. Three copies of this tail existed, and a mutation
    /// review found that dropping the check from one of them changed nothing
    /// any test could see. Tested on a response built in memory: the handlers
    /// that do answer ok:false with 200 (history, console) need a page and a
    /// display to reach, and the shape is what matters here. The debug API
    /// is not uniform about it — most refusals are 400, 503 or 504 — which is
    /// why a non-2xx is refused by the status it carries and a 2xx by the
    /// body's ok flag: neither path reaches the other.
    async fn answer(path: &str, resp: reqwest::Response) -> Result<Value, McpError> {
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| McpError::internal_error(format!("Bad response body: {e}"), None))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| McpError::internal_error(format!("Bad response body: {e}"), None))?;
        if !status.is_success() {
            let msg = value
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown error");
            return Err(McpError::internal_error(
                format!("debug server returned {status}: {msg}"),
                None,
            ));
        }
        Self::refused(path, &value)?;
        Ok(value)
    }

    /// The debug API reports a logical failure as HTTP 200 with ok:false and
    /// an error: a method the backend refuses, a closed browser channel, a
    /// script that never replied. Reading only the status code turned those
    /// into successes (with the wry backend, browser_navigate_back answered
    /// "Navigated back" every time while the page never moved), so every call
    /// into the API goes through this check.
    fn refused(path: &str, answered: &Value) -> Result<(), McpError> {
        if answered.get("ok").and_then(Value::as_bool) != Some(false) {
            return Ok(());
        }
        let reason = answered
            .get("error")
            .map(|e| {
                e.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| e.to_string())
            })
            .unwrap_or_else(|| "ok: false without an error".to_string());
        Err(McpError::internal_error(format!("{path}: {reason}"), None))
    }

    /// Start a fresh in-process debug server on an ephemeral loopback port and
    /// wait until it answers `/health`. Publishes the URL on success so
    /// [`Server::ensure_up`] accepts subsequent calls. One server per process:
    /// callers must only invoke this when no healthy server is published.
    async fn bootstrap_server(&self) -> Result<String, McpError> {
        // Explicitly reset the base URL so ensure_up rejects calls until the
        // new server is healthy.
        *self.base_url.write().await = String::new();

        let port = free_loopback_port().map_err(|e| {
            McpError::internal_error(format!("Failed to bind free port: {e}"), None)
        })?;
        let debug_cfg = crate::DebugServerConfig {
            base_url: initial_base_url(),
            dev_port: 0,
            dist_dir: String::new(),
            package_name: String::new(),
            proxy: std::env::var("SHIRABE_DOWNLOAD_PROXY")
                .ok()
                .filter(|s| !s.is_empty()),
        };
        let target = format!("http://127.0.0.1:{port}");
        tokio::spawn(async move {
            if let Err(e) = crate::start_debug_server(debug_cfg, port).await {
                tracing::error!(error = %e, "init: debug server exited");
            }
        });

        let mut probe_builder = reqwest::Client::builder().timeout(Duration::from_secs(2));
        if let Some(ref p) = crate::detect_proxy() {
            if let Ok(proxy) = reqwest::Proxy::all(p) {
                // loopback probe — never route through the env proxy.
                probe_builder = probe_builder.proxy(proxy).no_proxy();
            }
        }
        let probe = probe_builder
            .build()
            .map_err(|e| McpError::internal_error(format!("http client: {e}"), None))?;
        let deadline = std::time::Instant::now() + Duration::from_secs(45);
        while std::time::Instant::now() < deadline {
            if probe
                .get(format!("{target}/health"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                *self.base_url.write().await = target.clone();
                return Ok(target);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(McpError::internal_error(
            format!("debug server on {target} never became healthy within 45s"),
            None,
        ))
    }
}

// ── Tool argument structs ────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
struct NavigateArgs {
    url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SnapshotArgs {
    /// Optional CSS selector to scope the snapshot to a subtree.
    target: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DomQueryArgs {
    selector: String,
    attribute: Option<String>,
    #[serde(rename = "computed")]
    computed: Option<bool>,
    #[serde(rename = "all")]
    all: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ScreenshotArgs {
    element: Option<String>,
    #[serde(rename = "fullPage")]
    full_page: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AnalyzeScreenshotArgs {
    /// Analysis prompt; defaults to a layout/rendering/CSS review prompt.
    prompt: Option<String>,
    /// Vision model id from the provider registry (defaults to the cheapest
    /// model with an available API key; SHIRABE_VISION_MODEL overrides too).
    model: Option<String>,
    /// Capture the full page instead of the viewport.
    #[serde(default, rename = "fullPage")]
    full_page: bool,
}

/// Default screenshot-review prompt (the tairitsu-mcp wording, kept so the
/// consolidated tool answers the same questions the old one did).
const DEFAULT_VISION_PROMPT: &str = "Analyze this screenshot of a web page. Describe:\n\
1. Overall layout and visual structure\n\
2. Any rendering issues (missing content, broken layout, color mismatches, \
overlapping elements, unreadable text)\n\
3. Specific problems with CSS styling\n\
4. Suggestions for improvement\n\
Be concise and specific. Reference CSS classes or element types where relevant.";

#[derive(Debug, Deserialize, JsonSchema)]
struct ClickArgs {
    target: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TypeArgs {
    target: String,
    text: String,
    submit: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PressKeyArgs {
    key: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EvaluateArgs {
    function: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ConsoleMessagesArgs {
    /// Minimum log level: error, warning, info, debug.
    level: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ResizeArgs {
    width: u32,
    height: u32,
}

#[derive(Deserialize, JsonSchema)]
struct InitArgs {
    /// Resume this session (continue using the existing browser if it is healthy).
    #[serde(default)]
    resume: bool,
    /// Bypass the machine-wide tab cap (SHIRABE_MAX_TABS, default 3) and start
    /// the browser anyway. Only set this when you know the extra concurrent
    /// browser is safe — otherwise close other browsers first via
    /// `browser_close`.
    #[serde(default, rename = "override")]
    r#override: bool,
}

// ── Browser tools (HTTP proxy to the in-process debug server) ─────────

#[tool_router]
impl Server {
    #[tool(description = "Navigate to a URL")]
    async fn browser_navigate(
        &self,
        Parameters(args): Parameters<NavigateArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        self.http_post_expect_ok("navigate", json!({"url": args.url}))
            .await?;
        Ok(Self::tool_result(format!("Navigated to {}", args.url)))
    }

    #[tool(description = "Go back to the previous page")]
    async fn browser_navigate_back(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        self.http_post_expect_ok("back", json!({})).await?;
        Ok(Self::tool_result("Navigated back"))
    }

    #[tool(description = "Go forward to the next page")]
    async fn browser_navigate_forward(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        self.http_post_expect_ok("forward", json!({})).await?;
        Ok(Self::tool_result("Navigated forward"))
    }

    #[tool(
        description = "Capture accessibility snapshot of the current page (DOM tree with roles, names, text). Better than screenshot for understanding page structure."
    )]
    async fn browser_snapshot(
        &self,
        Parameters(args): Parameters<SnapshotArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        let query: Vec<(&str, &str)> = args
            .target
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| vec![("selector", s)])
            .unwrap_or_default();
        let v = self.http_get("a11y", &query).await?;
        Ok(Self::tool_result(
            v.get("data")
                .map(|d| serde_json::to_string(d).unwrap_or_else(|_| "{}".into()))
                .unwrap_or_else(|| "{}".into()),
        ))
    }

    #[tool(
        description = "Query a DOM element by CSS selector — returns its tag, text, html, attributes, visibility, bounding rect, and match count. Pass `attribute` to fetch just one attribute's value. Complements `browser_snapshot` (semantic a11y tree) with exact element details."
    )]
    async fn browser_dom(
        &self,
        Parameters(args): Parameters<DomQueryArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        let mut query: Vec<(&str, &str)> = vec![("selector", args.selector.as_str())];
        if let Some(attr) = args.attribute.as_deref() {
            if !attr.is_empty() {
                query.push(("attribute", attr));
            }
        }
        if matches!(args.computed, Some(true)) {
            query.push(("computed", "true"));
        }
        if matches!(args.all, Some(true)) {
            query.push(("all", "true"));
        }
        let v = self.http_get("dom", &query).await?;
        Ok(Self::tool_result(
            v.get("data")
                .map(|d| serde_json::to_string(d).unwrap_or_else(|_| "{}".into()))
                .unwrap_or_else(|| "{}".into()),
        ))
    }

    #[tool(
        description = "Take a screenshot of the current viewport as PNG (returns base64 data URL)"
    )]
    async fn browser_screenshot(
        &self,
        Parameters(args): Parameters<ScreenshotArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        let mut body = json!({});
        if let Some(el) = &args.element {
            body["selector"] = json!(el);
        }
        if let Some(fp) = args.full_page {
            body["full_page"] = json!(fp);
        }
        let v = self.http_post("screenshot", body).await?;
        let ok = v.get("ok").and_then(|s| s.as_bool()).unwrap_or(false);
        if ok {
            let data = v
                .get("data")
                .and_then(|d| {
                    d.as_str()
                        .map(|s| s.to_string())
                        .or_else(|| {
                            d.get("data")
                                .and_then(|dd| dd.as_str())
                                .map(|s| s.to_string())
                        })
                        .or_else(|| {
                            d.as_object()
                                .map(|_| serde_json::to_string(d).unwrap_or_default())
                        })
                })
                .unwrap_or_default();
            let mime = v
                .get("data")
                .and_then(|d| d.get("mime_type"))
                .and_then(|m| m.as_str())
                .unwrap_or("image/png");
            let data_url = if data.starts_with("data:") {
                data
            } else {
                format!("data:{mime};base64,{data}")
            };
            Ok(CallToolResult::success(vec![ContentBlock::text(data_url)]))
        } else {
            let err = v
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown")
                .to_string();
            Err(McpError::internal_error(err, None))
        }
    }

    #[tool(
        description = "Capture a screenshot and run a vision-model review of it (layout, rendering issues, CSS suggestions) — one call, no separate analyze step. Requires SHIRABE_VISION_REGISTRY (or ./provider-registry) and a provider API key."
    )]
    async fn browser_analyze_screenshot(
        &self,
        Parameters(args): Parameters<AnalyzeScreenshotArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;

        // 1. Capture (same shape as browser_screenshot: envelope
        //    {ok, data:{data: base64, mime_type}}).
        let v = self
            .http_post("screenshot", json!({"full_page": args.full_page}))
            .await?;
        let raw = v
            .pointer("/data/data")
            .and_then(|d| d.as_str())
            .or_else(|| v.pointer("/data").and_then(|d| d.as_str()))
            .ok_or_else(|| {
                McpError::internal_error("screenshot response carried no base64 data", None)
            })?;
        // Accept a legacy data-URL string without wrapping it twice.
        let image_b64 = raw
            .strip_prefix("data:")
            .and_then(|s| s.split_once(','))
            .map(|(_, b64)| b64.to_string())
            .unwrap_or_else(|| raw.to_string());
        let mime = v
            .pointer("/data/mime_type")
            .and_then(|m| m.as_str())
            .unwrap_or("image/png")
            .to_string();

        // 2. Resolve the vision model from the provider registry.
        let registry = crate::vision::find_registry().ok_or_else(|| {
            McpError::internal_error(
                "provider-registry not found — set SHIRABE_VISION_REGISTRY or run from a \
                 directory containing provider-registry/",
                None,
            )
        })?;
        let models = crate::vision::load_vision_models(&registry);
        if models.is_empty() {
            return Err(McpError::internal_error(
                format!(
                    "no vision models found in {} — expected provider-registry models/ + entrypoint/",
                    registry.display()
                ),
                None,
            ));
        }
        let model = crate::vision::pick_model(&models, args.model.as_deref())
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        // 3. Analyze.
        let prompt = args
            .prompt
            .unwrap_or_else(|| DEFAULT_VISION_PROMPT.to_string());
        let text = crate::vision::analyze_image(model, &prompt, &image_b64, &mime)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(Self::tool_result(text))
    }

    #[tool(description = "Click an element by CSS selector or reference from snapshot")]
    async fn browser_click(
        &self,
        Parameters(args): Parameters<ClickArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        self.http_post_expect_ok("click", json!({"selector": args.target}))
            .await?;
        Ok(Self::tool_result(format!("Clicked: {}", args.target)))
    }

    #[tool(description = "Type text into an editable element (input, textarea, contenteditable)")]
    async fn browser_type(
        &self,
        Parameters(args): Parameters<TypeArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        self.http_post_expect_ok(
            "type",
            json!({
                "selector": args.target,
                "text": args.text,
                "clear_first": false,
                "submit": args.submit.unwrap_or(false)
            }),
        )
        .await?;
        Ok(Self::tool_result(format!("Typed: {}", args.text)))
    }

    #[tool(description = "Press a keyboard key (Enter, Tab, Escape, ArrowUp, etc.)")]
    async fn browser_press_key(
        &self,
        Parameters(args): Parameters<PressKeyArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        self.http_post_expect_ok("press", json!({"key": args.key}))
            .await?;
        Ok(Self::tool_result(format!("Pressed: {}", args.key)))
    }

    #[tool(description = "Evaluate JavaScript expression in the page context and return result")]
    async fn browser_evaluate(
        &self,
        Parameters(args): Parameters<EvaluateArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        let v = self
            .http_post("evaluate", json!({"expression": args.function}))
            .await?;
        Ok(Self::tool_result(
            serde_json::to_string_pretty(&v.get("data").unwrap_or(&v)).unwrap_or_default(),
        ))
    }

    #[tool(description = "Get console log entries (error/warning/info/debug) from the page")]
    async fn browser_console_messages(
        &self,
        Parameters(args): Parameters<ConsoleMessagesArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        let query: Vec<(&str, &str)> = args
            .level
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|l| vec![("level", l)])
            .unwrap_or_default();
        let v = self.http_get("console", &query).await?;
        Ok(Self::tool_result(
            serde_json::to_string_pretty(&v.get("data").unwrap_or(&v)).unwrap_or_default(),
        ))
    }

    #[tool(description = "Resize the browser viewport")]
    async fn browser_resize(
        &self,
        Parameters(args): Parameters<ResizeArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        self.http_post_expect_ok(
            "resize",
            json!({"width": args.width, "height": args.height}),
        )
        .await?;
        Ok(Self::tool_result(format!(
            "Resized to {}x{}",
            args.width, args.height
        )))
    }

    #[tool(
        description = "Initialize or repair the browser engine. Starts the debug server if needed, then restarts the headless browser under the machine-wide tab cap (SHIRABE_MAX_TABS, default 3) — pass `override: true` to exceed the cap, or close other browsers via `browser_close` first. Call this when browser tools report errors — the error message will say 'Try running the `init` tool'."
    )]
    async fn init(
        &self,
        Parameters(args): Parameters<InitArgs>,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        if args.resume {
            if let Ok(url) = self.ensure_up().await {
                // Probe the backend info endpoint.
                let info = self.http_get("info", &[]).await;
                return Ok(Self::tool_result(format!(
                    "Browser engine already running at {url}. Health check passed. Info: {}",
                    info.map(|v| v.to_string())
                        .unwrap_or_else(|_| "unavailable".into())
                )));
            }
        }

        // Ensure a debug server is up; bootstrap one on an ephemeral port when
        // the published URL is dead. One server, one browser — never two.
        match self.ensure_up().await {
            Ok(_) => {}
            Err(_) => {
                self.bootstrap_server().await?;
            }
        }

        // Ask the running server to (re)start the browser under the tab
        // lease. Skip the bounce when it is already healthy and no override
        // was requested.
        let info = self.http_get("info", &[]).await.ok();
        let connected = info
            .as_ref()
            .and_then(|v| v.get("data"))
            .and_then(|d| d.get("browser_connected"))
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let v = if args.r#override || !connected {
            self.http_post("browser/restart", json!({ "override": args.r#override }))
                .await?
        } else {
            info.unwrap_or_else(|| json!({ "ok": true }))
        };
        Ok(Self::tool_result(
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()),
        ))
    }

    #[tool(
        description = "Close the headless browser and release its tab slot (SHIRABE_MAX_TABS, default 3) for other sessions. The next browser tool call lazily restarts a fresh browser; use `init` for explicit boot control."
    )]
    async fn browser_close(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_up().await?;
        let v = self.http_post("browser/close", json!({})).await?;
        Ok(Self::tool_result(
            serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()),
        ))
    }
}

// ── ServerHandler ────────────────────────────────────

#[tool_handler(router = Server::tool_router())]
impl ServerHandler for Server {}

// ── helpers ──────────────────────────────────────────

/// Minimal percent-encoding for a query string value (the selectors/keys we
/// pass are ASCII CSS selectors + short strings; this covers the necessary set
/// without pulling in a `url`/percent-encoding crate).
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Grab a free loopback TCP port by binding to :0 then dropping the listener.
/// There is a tiny TOCTOU window before `start_debug_server` rebinds it, but
/// for a single-shot local process launch it is negligible.
fn free_loopback_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// Resolve the initial page URL for the browser: an explicit `SHIRABE_URL`
/// override, otherwise about:blank.
fn initial_base_url() -> String {
    std::env::var("SHIRABE_URL").unwrap_or_else(|_| "about:blank".to_string())
}

// ── public entry point ───────────────────────────────

/// Where the tool server is exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransport {
    /// Line-delimited JSON-RPC on stdin/stdout (the original behaviour).
    Stdio,
    /// Streamable HTTP on an address: what a node can dial when the engine
    /// runs in a container, where there is no stdio to speak.
    Http(std::net::SocketAddr),
}

/// Bring the in-process browser and debug server up and build the tool
/// server, without serving it yet. Shared by both transports.
pub(crate) async fn prepare() -> Result<Server> {
    // Install the rustls crypto provider once, before any reqwest::Client is
    // built (the debug server + browser download both use rustls-no-provider).
    let _ = rustls::crypto::ring::default_provider().install_default();

    let base_url = Arc::new(RwLock::new(String::new()));

    // Spawn the in-process headless-browser debug server on an ephemeral port.
    // Its lifetime is tied to this process; when the MCP server exits, so does
    // the browser (Chrome is killed on drop via kill_on_drop in spawn_browser).
    let port = free_loopback_port()?;
    let debug_cfg = DebugServerConfig {
        base_url: initial_base_url(),
        dev_port: 0,
        dist_dir: String::new(),
        package_name: String::new(),
        proxy: std::env::var("SHIRABE_DOWNLOAD_PROXY")
            .ok()
            .filter(|s| !s.is_empty()),
    };
    let base_url_clone = Arc::clone(&base_url);
    tokio::spawn(async move {
        let target = format!("http://127.0.0.1:{port}");
        // Wait for the debug server's /health to come up, then publish its URL
        // so the MCP tools can start proxying.
        let mut probe_builder = reqwest::Client::builder().timeout(Duration::from_secs(2));
        if let Some(ref p) = detect_proxy() {
            if let Ok(proxy) = reqwest::Proxy::all(p) {
                // loopback probe — never route through the env proxy.
                probe_builder = probe_builder.proxy(proxy).no_proxy();
            }
        }
        let probe = probe_builder.build().unwrap_or_default();
        // start_debug_server blocks until cancelled; run it in the foreground of
        // this task. First, hand off the health-check to a short poller that
        // flips base_url once the server answers.
        let published = Arc::clone(&base_url_clone);
        tokio::spawn(async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(45);
            while std::time::Instant::now() < deadline {
                if probe
                    .get(format!("{target}/health"))
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
                {
                    *published.write().await = target;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            tracing::warn!(
                "debug server never became healthy within 45s; browser tools will error"
            );
        });
        if let Err(e) = start_debug_server(debug_cfg, port).await {
            tracing::error!(error = %e, "in-process debug server exited");
        }
    });

    let mut client_builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(5));
    if let Some(ref p) = detect_proxy() {
        if let Ok(proxy) = reqwest::Proxy::all(p) {
            // loopback resources — never route through the env proxy.
            client_builder = client_builder.proxy(proxy).no_proxy();
        }
    }
    let server = Server {
        base_url,
        http: client_builder.build().unwrap_or_default(),
    };
    Ok(server)
}

/// Serve the tool server over the chosen transport.
async fn serve_over(server: Server, transport: McpTransport) -> Result<()> {
    match transport {
        McpTransport::Stdio => {
            let server_handle = server.serve(rmcp::transport::stdio()).await?;
            server_handle.waiting().await?;
            Ok(())
        }
        McpTransport::Http(bind) => serve_http(server, bind).await,
    }
}

/// The original entry point: stdio.
pub async fn run() -> Result<()> {
    serve_over(prepare().await?, McpTransport::Stdio).await
}

/// Serve the same tools over stateless streamable HTTP.
///
/// Stateless on purpose: the evernight node dials an MCP entry with two
/// independent POSTs per call (initialize, then tools/call) and never
/// sends a session header, so a server that tracked sessions would reject
/// every second request. json_response skips SSE framing for the same
/// reason: nothing on the other end reads an event stream.
///
/// SHIRABE_MCP_TOKEN, when set, gates /mcp behind a bearer token. The debug
/// API has no authentication layer at all, so a token is the only thing
/// standing between a non-loopback bind and an open browser control
/// surface; /health stays public: it answers liveness, and says whether a
/// browser can be had (see health).
pub async fn run_http(bind: std::net::SocketAddr) -> Result<()> {
    serve_over(prepare().await?, McpTransport::Http(bind)).await
}

async fn serve_http(server: Server, bind: std::net::SocketAddr) -> Result<()> {
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
    };

    // NeverSessionManager is rmcp's own "no sessions at all" mode; the
    // stateful_mode/json_response switches alone would still allocate a
    // session store that nothing ever uses.
    //
    // The host allow-list stays ON, seeded with the address this face is
    // actually bound to. Clearing it would switch off rmcp's only defence
    // against DNS rebinding, and this engine is itself a browser: a page that
    // could make its hostname resolve to the engine's port would otherwise be
    // able to drive it. Loopback stays on the list so a node dialing
    // 127.0.0.1 is never refused.
    // Cloned before the service takes ownership: the health probe asks the
    // debug API what became of the browser.
    let probe = server.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_stateful_mode(false)
            .with_json_response(true)
            .with_allowed_hosts(allowed_hosts_for(bind)),
    );

    let app = axum::Router::new()
        .route("/health", axum::routing::get(health))
        .route("/mcp", axum::routing::any(serve_mcp))
        .with_state(McpState {
            mcp,
            probe,
            since: std::time::Instant::now(),
            starting_since: std::sync::Arc::new(std::sync::Mutex::new(None)),
            token: std::env::var("SHIRABE_MCP_TOKEN")
                .ok()
                .filter(|t| !t.is_empty()),
        });
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, "mcp face listening (stateless streamable http)");
    axum::serve(listener, app).await?;
    Ok(())
}

type McpService = rmcp::transport::streamable_http_server::StreamableHttpService<
    Server,
    rmcp::transport::streamable_http_server::session::never::NeverSessionManager,
>;

/// The Host headers the MCP face answers to: rmcp's defaults (loopback) plus
/// the IP the face is bound to, plus the names in `SHIRABE_MCP_ALLOWED_HOSTS`
/// (comma-separated). A wildcard bind (0.0.0.0 / ::) has no single address to
/// admit, so through anything but loopback the face is reached under a
/// configured name: a container's bridge IP, a node's own hostname. That is
/// the knob for such a deployment — the check itself stays on, because this
/// engine is a browser and DNS rebinding against it is a real attack.
fn allowed_hosts_for(bind: std::net::SocketAddr) -> Vec<String> {
    use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;

    let mut hosts = StreamableHttpServerConfig::default().allowed_hosts;
    let ip = bind.ip();
    if !ip.is_unspecified() {
        add_host(&mut hosts, &ip.to_string());
    }
    for host in std::env::var("SHIRABE_MCP_ALLOWED_HOSTS")
        .unwrap_or_default()
        .split(',')
    {
        add_host(&mut hosts, host);
    }
    hosts
}

/// Admit one more Host value unless it is blank or already listed.
fn add_host(hosts: &mut Vec<String>, host: &str) {
    let host = host.trim();
    if !host.is_empty() && !hosts.iter().any(|h| h == host) {
        hosts.push(host.to_string());
    }
}

#[derive(Clone)]
struct McpState {
    mcp: McpService,
    /// Asks the debug API what became of the browser; never wakes it.
    probe: Server,
    /// When the face came up, for the bound on "starting".
    since: std::time::Instant,
    /// When the current boot was first seen under way, cleared when it ends.
    /// No clock ends a build any more (a cancelled build dropped its tab
    /// lease), so this is the one bound a hung build has: past it, /health
    /// says so instead of "starting" for ever.
    starting_since: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    token: Option<String>,
}

/// How long the face tolerates the debug server not answering before it
/// reports itself unavailable. That server binds within milliseconds of the
/// face; if it has not answered after this, something is wrong, and
/// "starting" would otherwise be the answer forever.
const DEBUG_SERVER_START_BUDGET: Duration = Duration::from_secs(30);

/// How long a boot may be under way before /health stops calling it
/// starting. Builds measured on a loaded host run to half a minute, and a
/// container cut to a fiftieth of a CPU took two and a half minutes; ten
/// minutes is past any honest one, and past it the engine is stuck.
const BOOT_STUCK_AFTER: Duration = Duration::from_secs(600);

/// What /health answers, given what the probe sees and how long the face has
/// been up. The handler is this and nothing else, so the age is the face's
/// and not a constant: with it forced to zero a face whose debug server never
/// answers said "starting" for ever (a reviewer cut it so and every suite
/// stayed green).
///
/// MUT:health-face-age -- pass a fixed age from the handler, and
/// health_uses_the_faces_own_age fails.
async fn health_response(
    engine: Option<(String, bool, bool)>,
    face_age: Duration,
    boot_age: Option<Duration>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let (status, body) = health_answer(engine, face_age, boot_age);
    (status, axum::Json(body)).into_response()
}

/// What health_answer decides from, decided so it can be tested with no server
/// at all: what the debug API reports (None while it does not answer) and how
/// long the face has been up.
///
/// tools/list answers with no browser at all, so a probe that stops there
/// calls a dead engine healthy: measured, a container whose webview had
/// panicked at boot still passed an initialize + tools/list smoke. So the
/// answer carries the engine. "none" means an attempt to start the browser
/// has failed, and that is a 503 — a health check then reads unhealthy
/// instead of "up because the listener is fine". An engine that is being
/// brought up right now is "starting": 200, so a health check stays calm
/// and a smoke knows to wait before its first page call. An engine that was
/// recycled for idling is down but has not failed: 200, with connected
/// false, and nothing here wakes it.
fn health_answer(
    engine: Option<(String, bool, bool)>,
    face_age: Duration,
    boot_age: Option<Duration>,
) -> (axum::http::StatusCode, Value) {
    use axum::http::StatusCode;

    match engine {
        None if face_age < DEBUG_SERVER_START_BUDGET => (
            StatusCode::OK,
            json!({ "status": "starting", "engine": null, "connected": false }),
        ),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "status": "unavailable", "engine": null, "connected": false }),
        ),
        // An engine whose last start failed stays unavailable while another
        // attempt is under way: a health check that reads healthy for the
        // few milliseconds of each retry would flap, and the engine cannot be
        // used in that window either. The first boot is not this case: its
        // label is the backend, not "none".
        // MUT:health-none-mid-retry -- look at "starting" before "none" and a
        // failed engine reads healthy for the milliseconds of each retry.
        Some((label, _, _)) if label == "none" => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "status": "unavailable", "engine": "none", "connected": false }),
        ),
        // A boot under way for longer than any honest one is not starting; it
        // is stuck. No clock ends the build any more, so this is where a hung
        // build is told apart from a slow one (a health check reads 503).
        // MUT:boot-stuck -- drop this arm and a hung build reads starting
        // for ever.
        Some((label, _, true)) if boot_age.is_some_and(|age| age >= BOOT_STUCK_AFTER) => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "status": "stuck", "engine": label, "connected": false }),
        ),
        Some((label, _, true)) => (
            StatusCode::OK,
            json!({ "status": "starting", "engine": label, "connected": false }),
        ),
        Some((label, connected, _)) => (
            StatusCode::OK,
            json!({ "status": "ok", "engine": label, "connected": connected }),
        ),
    }
}

async fn health(
    axum::extract::State(state): axum::extract::State<McpState>,
) -> axum::response::Response {
    let engine = state.probe.engine_state().await;
    // The boot's own clock: noted when a boot is first seen under way and
    // cleared when it is over, so a later boot starts its count again. The
    // lock is let go before anything is awaited.
    // The boot's own condition, read off the engine's own state at the call:
    // a name bound to a constant would pass a pin on the name (a reviewer
    // set under_way = false and kept every suite green).
    let boot_age = {
        let mut first_seen = state
            .starting_since
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        boot_age_of(
            &mut first_seen,
            matches!(engine, Some((_, _, true))),
            std::time::Instant::now(),
        )
    };
    health_response(engine, state.since.elapsed(), boot_age).await
}

/// How long the current boot has been under way, by the face's own note:
/// noted when a boot is first seen under way, forgotten when it is over, so a
/// later boot starts its count again. No clock ends a build any more, so
/// this is the one bound a hung build has. MUT:boot-stuck-note -- invert the
/// condition or return None, and a stuck boot is never told apart (pinned by
/// behaviour below, not by spelling).
fn boot_age_of(
    first_seen: &mut Option<std::time::Instant>,
    under_way: bool,
    now: std::time::Instant,
) -> Option<Duration> {
    if under_way {
        let since = *first_seen.get_or_insert(now);
        Some(now.duration_since(since))
    } else {
        *first_seen = None;
        None
    }
}

async fn serve_mcp(
    axum::extract::State(state): axum::extract::State<McpState>,
    headers: axum::http::HeaderMap,
    mut req: axum::extract::Request,
) -> axum::response::Response {
    use tower::ServiceExt as _;

    if let Some(expected) = &state.token {
        let presented = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim);
        if presented != Some(expected.as_str()) {
            return axum::response::Response::builder()
                .status(axum::http::StatusCode::UNAUTHORIZED)
                .body(axum::body::Body::from("unauthorized"))
                .unwrap_or_default();
        }
    }
    // rmcp refuses a POST whose Accept lacks either application/json or
    // text/event-stream (406 Not Acceptable). A real MCP client sends both,
    // but the evernight node sends none at all — its reqwest client defaults
    // to Accept: */* — so without this the node could never complete even an
    // initialize. The face is stateless JSON by construction (see
    // serve_http), so answering with application/json regardless of what the
    // caller asked for is the honest response, not a negotiation.
    req.headers_mut().insert(
        axum::http::header::ACCEPT,
        axum::http::HeaderValue::from_static("application/json, text/event-stream"),
    );
    match state.mcp.clone().oneshot(req).await {
        // The service answers with tower's boxed body; axum's Response wants
        // its own Body, and the conversion is lossless.
        Ok(resp) => resp.map(axum::body::Body::new),
        Err(e) => {
            tracing::error!(error = %e, "mcp request failed");
            axum::response::Response::builder()
                .status(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
                .body(axum::body::Body::from("mcp request failed"))
                .unwrap_or_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::add_host;
    use serde_json::json;
    use std::time::Duration;

    /// MUT:extra-hosts -- stop trimming or stop de-duplicating and the list
    /// no longer equals the admitted set (a padded or repeated entry would be
    /// sent to rmcp, which compares Host values exactly).
    #[test]
    fn extra_hosts_are_trimmed_admitted_once_and_blanks_ignored() {
        let mut hosts = vec!["localhost".to_string(), "127.0.0.1".to_string()];
        add_host(&mut hosts, "browser-engine.internal");
        add_host(&mut hosts, " 127.0.0.1 ");
        add_host(&mut hosts, "");
        add_host(&mut hosts, "   ");
        assert_eq!(hosts, ["localhost", "127.0.0.1", "browser-engine.internal"]);
    }
    /// The handler passes the face's own age, and an old face with no
    /// debug server is unavailable, not starting for ever. A reviewer forced
    /// the age to zero at the call site: lib 53 green, mcp_http 5 green.
    ///
    /// MUT:health-face-age -- the handler passes a fixed age (or the module's
    /// source stops spelling `state.since.elapsed()` at that call), and the
    /// second half fails; the first half fails if health_answer forgets the
    /// age altogether.
    #[tokio::test]
    async fn health_uses_the_faces_own_age() {
        use axum::http::StatusCode;
        use std::time::Duration;

        let young = super::health_response(None, Duration::from_secs(1), None).await;
        assert_eq!(young.status(), StatusCode::OK, "{young:?}");
        let old = super::health_response(
            None,
            super::DEBUG_SERVER_START_BUDGET + Duration::from_secs(1),
            None,
        )
        .await;
        assert_eq!(
            old.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a face with no debug server, older than the budget: {old:?}"
        );
        // ...and the handler hands over the face's age as it is, not a value.
        let source = include_str!("mcp.rs");
        let code = &source[..source
            .rfind("\n#[cfg(test)]\nmod tests")
            .map(|at| at + 1)
            .expect("the test module")];
        // The call passes the face's own age: the one health_response in the
        // handler takes state.since.elapsed() as its age, whatever else it takes.
        let handler = &code[code.find("async fn health(").expect("health")..];
        // Past the signature: a search from the start finds it and reads nothing.
        // Past the signature, up to the next function of either kind: a plain
        // `fn` after the handler (boot_age_of's definition) was read as part
        // of it, and satisfied the call-site check by its definition alone.
        let handler = match handler["async fn ".len()..].find("fn ") {
            Some(at) => &handler[..at],
            None => handler,
        };
        assert!(
            handler.contains("state.since.elapsed()"),
            "the handler slice is not the handler: {handler:?}"
        );
        // ...and the boot's own clock: the handler asks boot_age_of, which is
        // pinned by behaviour in its own test (not by its spelling).
        assert!(
            handler.contains("boot_age_of("),
            "the handler no longer asks how long the boot has been under way"
        );
        // ...and asks about the engine's own state, read off the probe at the call:
        // a name bound to a constant passed a pin on the name (a reviewer set
        // under_way = false and kept every suite green), so the pin is the
        // expression the call hands over.
        let call_at = handler.find("boot_age_of(").expect("the call");
        // The call's own text, cut at its matching paren, and the second
        // argument read out: a constant in the slot with the expression left
        // as dead text after it passed the presence check (a reviewer wrote it
        // that way).
        let mut depth = 0usize;
        let mut end = handler.len();
        for (i, ch) in handler[call_at..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = call_at + i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let call = &handler[call_at..=end];
        let args = &call["boot_age_of(".len()..call.len() - 1];
        let mut depth = 0usize;
        let mut commas = 0usize;
        let mut second = String::new();
        for ch in args.chars() {
            match ch {
                '(' | '[' | '{' => {
                    depth += 1;
                    if commas == 1 {
                        second.push(ch);
                    }
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    if commas == 1 {
                        second.push(ch);
                    }
                }
                ',' if depth == 0 => commas += 1,
                _ if commas == 1 => second.push(ch),
                _ => {}
            }
        }
        assert_eq!(
            second.trim(),
            "matches!(engine, Some((_, _, true)))",
            "the call no longer passes the engine's own state: {call}"
        );

        assert_eq!(
            handler.matches("health_response(").count(),
            1,
            "the handler calls health_response more than once"
        );
        assert_eq!(
            handler.matches("state.since.elapsed()").count(),
            1,
            "the handler no longer passes the face's own age"
        );
    }

    /// The boot's own clock, by behaviour: a boot first seen under way is
    /// noted and its age read from that note; a boot that is over is
    /// forgotten, so the next one starts its count again. No clock ends a
    /// build, so without this a hung one reads starting for ever.
    /// MUT:boot-stuck-note -- invert the condition, return None, or never
    /// forget a finished boot, and one of these fails.
    #[test]
    fn the_boots_age_is_noted_and_forgotten_by_behaviour() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let mut note = None;
        // Nothing under way: nothing noted, nothing forgotten that was not there.
        assert_eq!(super::boot_age_of(&mut note, false, t0), None);
        // A boot under way: noted at its first sighting, age zero then.
        assert_eq!(
            super::boot_age_of(&mut note, true, t0),
            Some(Duration::ZERO)
        );
        // Still under way later: the age is read from the first sighting.
        let later = t0 + Duration::from_secs(600);
        assert_eq!(
            super::boot_age_of(&mut note, true, later),
            Some(Duration::from_secs(600))
        );
        // Over: forgotten.
        assert_eq!(super::boot_age_of(&mut note, false, later), None);
        assert!(note.is_none(), "a finished boot was not forgotten");
        // A second boot starts its count again, not at the first boot's age.
        let t2 = later + Duration::from_secs(700);
        assert_eq!(
            super::boot_age_of(&mut note, true, t2),
            Some(Duration::ZERO),
            "the second boot was aged from the first"
        );
    }

    /// The four answers /health can give, with no server involved.
    ///
    /// MUT:health-answer -- return 200 for a failed engine, or keep saying
    /// starting forever, and the second or the first assertion fails.
    #[test]
    fn health_answer_names_every_state_it_can_report() {
        use axum::http::StatusCode;
        use std::time::Duration;

        let (status, body) = super::health_answer(None, Duration::from_secs(1), None);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], json!("starting"));

        let (status, body) = super::health_answer(None, super::DEBUG_SERVER_START_BUDGET, None);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], json!("unavailable"));

        let (status, body) =
            super::health_answer(Some(("none".into(), false, false)), Duration::ZERO, None);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["engine"], json!("none"));

        // Idle: down, not failed — healthy, and it says the browser is down.
        let (status, body) =
            super::health_answer(Some(("wry".into(), false, false)), Duration::ZERO, None);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["connected"], json!(false));

        // Being brought up right now: healthy, and it says so — a smoke waits
        // for "ok" before its first page call.
        let (status, body) =
            super::health_answer(Some(("wry".into(), false, true)), Duration::ZERO, None);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], json!("starting"));

        // ...unless it has been under way for longer than any honest boot: no
        // clock ends the build any more, so this is where a hung one is told
        // apart. MUT:boot-stuck -- drop the arm and this reads starting for ever.
        let (status, body) = super::health_answer(
            Some(("wry".into(), false, true)),
            Duration::ZERO,
            Some(super::BOOT_STUCK_AFTER),
        );
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], json!("stuck"));
        // And a young boot, however old the face: still starting.
        let (status, body) = super::health_answer(
            Some(("wry".into(), false, true)),
            Duration::from_secs(3600),
            Some(super::BOOT_STUCK_AFTER - Duration::from_secs(1)),
        );
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], json!("starting"));

        // ...but not an engine whose last start failed: mid-retry it stays
        // unavailable, or a health check would read healthy for the few
        // milliseconds of each attempt.
        let (status, body) =
            super::health_answer(Some(("none".into(), false, true)), Duration::ZERO, None);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], json!("unavailable"));

        let (status, body) =
            super::health_answer(Some(("wry".into(), true, false)), Duration::ZERO, None);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["connected"], json!(true));
    }
    /// MUT:answer-honours-refusals -- drop the refused() call from answer and
    /// the first assertion fails: a 200 with ok:false reads as a result.
    #[tokio::test]
    async fn answer_turns_ok_false_into_the_engines_message() {
        let raw = axum::http::Response::builder()
            .status(200)
            .body(br#"{"ok":false,"error":"no script reply within 25000 ms"}"#.to_vec())
            .unwrap();
        let refused = super::Server::answer("evaluate", reqwest::Response::from(raw))
            .await
            .expect_err("ok:false must be refused");
        assert!(
            format!("{refused:?}").contains("evaluate: no script reply"),
            "{refused:?}"
        );

        // The other arm: an error status. The debug API is not uniform — five
        // refusals come with 400/503/504, three with 200 — and this arm takes
        // the engine's reason from the body and names the status. No test
        // reached it (a full-diff review grepped: one hit, the format!).
        // MUT:answer-honours-status -- answer a non-2xx as though ok, or drop
        // the engine's reason from the message, and this fails.
        let raw = axum::http::Response::builder()
            .status(503)
            .body(br#"{"ok":false,"error":"the browser is still starting (waited 20 s)"}"#.to_vec())
            .unwrap();
        let refused = super::Server::answer("evaluate", reqwest::Response::from(raw))
            .await
            .expect_err("an error status must be refused");
        let shown = format!("{refused:?}");
        assert!(shown.contains("503"), "{shown}");
        assert!(shown.contains("still starting"), "{shown}");

        let raw = axum::http::Response::builder()
            .status(200)
            .body(br#"{"ok":true,"data":{"result":42}}"#.to_vec())
            .unwrap();
        let value = super::Server::answer("evaluate", reqwest::Response::from(raw))
            .await
            .expect("ok:true is a result");
        assert_eq!(value["data"]["result"], json!(42));
    }
    /// MUT:ensure-up-waits -- answer "not running" as soon as the URL is
    /// unpublished and the first half fails: the URL is published 300 ms in.
    #[tokio::test]
    async fn ensure_up_waits_for_a_debug_server_that_is_still_starting() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        use std::sync::Arc;
        use tokio::sync::RwLock;

        let base_url = Arc::new(RwLock::new(String::new()));
        let server = super::Server {
            base_url: Arc::clone(&base_url),
            http: reqwest::Client::new(),
        };
        let publisher = Arc::clone(&base_url);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            *publisher.write().await = "http://127.0.0.1:1".to_string();
        });
        let url = tokio::time::timeout(Duration::from_secs(5), server.ensure_up())
            .await
            .expect("bounded")
            .expect("published in time");
        assert_eq!(url, "http://127.0.0.1:1");

        // And when nothing ever publishes: the answer is an error, not a hang.
        let dead = super::Server {
            base_url: Arc::new(RwLock::new(String::new())),
            http: reqwest::Client::new(),
        };
        let waited = tokio::time::timeout(Duration::from_secs(20), dead.ensure_up()).await;
        assert!(
            waited.is_ok() && waited.unwrap().is_err(),
            "an error after the wait"
        );
    }
}
