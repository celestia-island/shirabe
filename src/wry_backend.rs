//! WebKitGTK (wry) page backend.
//!
//! # Why a second backend
//!
//! The CDP backends spawn a Chromium and talk to it over a websocket. This
//! one drives a webview compiled into the process through tauri's wry, which
//! is what makes a browser available where a Chromium binary is not (and
//! where the engine must be packable as a single container image).
//!
//! # What it presents
//!
//! The rest of this crate talks to a page through two operations only
//! (command and evaluate; see the PageDriver seam in engine.rs). This
//! driver answers those by implementing a CDP facade: the same method
//! names, the same parameter shapes. Nothing above it can tell which
//! backend it is talking to.
//!
//! | CDP method | here |
//! |---|---|
//! | Runtime.evaluate | real, the reply travels back on a named script-message channel |
//! | Page.navigate | real, load_url plus a load-event wait |
//! | Page.captureScreenshot | real, webkit_web_view_get_snapshot to PNG |
//! | Emulation.setDeviceMetricsOverride | real, resizes the window |
//! | Page.enable, Runtime.enable | accepted no-ops (nothing subscribes here) |
//! | Browser.close | real, the webview is dropped |
//! | Input.*, Accessibility.*, Page.getNavigationHistory, Page.navigateToHistoryEntry, Page.addScriptToEvaluateOnNewDocument | NOT implemented, answered with an explicit error |
//!
//! Input and history are absent rather than approximated: a synthetic DOM
//! event is not a trusted input, and a caller that needs one must be told so
//! instead of getting a quiet difference.
//!
//! # Threading
//!
//! wry's WebView is not Send, so every webview, its window and its web
//! context live on the GTK main thread in a thread-local map. Work is posted
//! there with glib::idle_add; creating the window itself needs the event-loop
//! target, which only the loop's handler can lend out, so that one step
//! travels as a tao user event.
//!
//! # Script evaluation
//!
//! evaluate_script_with_callback is unusable here: on WebKitGTK it hands back
//! an empty string for a promise and for a thrown exception alike. Instead
//! each evaluation is wrapped in an async function whose reply object is
//! posted back through a named script-message channel, so awaited values and
//! errors both survive the trip. This works on data:, http: and even
//! CSP-locked pages, because the injected function is not subject to the
//! document's script policy.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};

use serde_json::{Value, json};
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event::Event,
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget},
    window::{Window, WindowBuilder},
};
use tokio::sync::oneshot;
use wry::{WebContext, WebView, WebViewBuilder, WebViewExtUnix};

/// Name of the script-message channel the reply travels on.
const REPLY_CHANNEL: &str = "shirabe";

/// Default ceilings. They are generous because WebKitGTK spawns a web
/// process and a network process before the first page exists, which has been
/// measured at 2-31 s on a loaded host.
const DEFAULT_EVAL_TIMEOUT: Duration = Duration::from_secs(25);
const DEFAULT_NAVIGATE_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(15);
// No build timeout. A timeout returned Err while the GTK thread kept
// building, and the tab lease in spawn_wry went with the Err — a webview
// then came up with no slot (measured at a 12 s bound: tabs_used 1 -> 0,
// ~18 s of abandoned work). The blocking waits below end when the thread
// answers or dies; a dead thread answers at once.

/// How the driver is asked to come up.
#[derive(Debug, Clone, Default)]
pub struct WryOptions {
    /// Initial viewport in CSS pixels.
    pub viewport: Option<(u32, u32)>,
    /// Persistent profile directory; None keeps the webview's data in a
    /// process-lifetime scratch directory.
    pub profile_dir: Option<PathBuf>,
    /// Per-instance User-Agent override.
    pub user_agent: Option<String>,
    /// Initial URL. Empty keeps about:blank.
    pub url: Option<String>,
}

/// One live webview. Main thread only: none of these are Send.
struct Instance {
    _context: WebContext,
    webview: WebView,
    window: Window,
}

thread_local! {
    // A const initializer is what lets a thread-local own non-Send types;
    // BTreeMap::new (unlike HashMap::new) is const.
    static INSTANCES: RefCell<BTreeMap<String, Instance>> =
        const { RefCell::new(BTreeMap::new()) };
    /// The GTK thread's handle on the shared state, set before the loop runs
    /// (the webview callbacks need it and cannot be handed one per call).
    static SHARED: RefCell<Arc<Shared>> = RefCell::new(Arc::new(Shared::default()));
}

/// State shared between the GTK thread and the callers.
#[derive(Default)]
struct Shared {
    /// In-flight evaluations: sequence number -> reply channel.
    evals: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    /// A pending navigation's load waiter: the URL that was asked for and
    /// the channel to answer on.
    load: Mutex<Option<(String, oneshot::Sender<String>)>>,
}

/// Messages the GTK loop receives.
enum Msg {
    /// Build the window and the webview; the handler owns the target.
    Build(WryOptions, std_mpsc::Sender<Result<(), String>>),
}

/// A page driven by an in-process tauri/wry webview.
pub struct WryDriver {
    shared: Arc<Shared>,
    instance: String,
    /// Keeps the singleton loop alive for as long as this driver exists.
    _loop: Arc<LoopHandle>,
}

/// The process-wide GTK loop: created once, reused by every driver.
struct LoopHandle {
    shared: Arc<Shared>,
    proxy: EventLoopProxy<Msg>,
    built: AtomicBool,
    _thread: std::thread::JoinHandle<()>,
}

/// The process-wide loop, set once. A failure is cached with the success: GTK
/// initialises once per process, so a second thread is not an option, and a
/// caller that retried would only get the same thread state again. What the
/// cache costs is that the first failure is the process's answer for good —
/// the error says so, rather than reading as a condition that might clear.
static LOOP: std::sync::OnceLock<Result<Arc<LoopHandle>, String>> = std::sync::OnceLock::new();

/// The singleton, created on first use.
fn loop_handle() -> Result<Arc<LoopHandle>, String> {
    LOOP.get_or_init(|| {
        let (ready_tx, ready_rx) = std_mpsc::channel::<Result<EventLoopProxy<Msg>, String>>();
        let shared = Arc::new(Shared::default());
        let shared_for_thread = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("shirabe-wry".to_string())
            .spawn(move || {
                SHARED.with_borrow_mut(|slot| *slot = shared_for_thread);
                use tao::platform::unix::EventLoopBuilderExtUnix as _;
                let event_loop = EventLoopBuilder::<Msg>::with_user_event()
                    .with_any_thread(true)
                    .build();
                let proxy = event_loop.create_proxy();
                if ready_tx.send(Ok(proxy)).is_err() {
                    return;
                }
                event_loop.run(move |event, target, control_flow| {
                    *control_flow = ControlFlow::Wait;
                    if let Event::UserEvent(Msg::Build(options, ack)) = event {
                        let _ = ack.send(build_instance(target, &options));
                    }
                });
            })
            .map_err(|e| format!("gtk thread: {e}"))?;
        let proxy = match ready_rx.recv() {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(
                    "the GTK thread never reported ready; this process cannot bring up a webview, restart it"
                        .to_string(),
                )
            }
        };
        Ok(Arc::new(LoopHandle {
            shared,
            proxy,
            built: AtomicBool::new(false),
            _thread: thread,
        }))
    })
    .clone()
}

/// One build at a time, per process. The GTK loop is a process-wide
/// singleton, and every DebugState has its own browser lock — so two servers
/// in one process (which the live tests create, and a host could too) can
/// otherwise build two webviews on the one loop at the same time. A mutation
/// review saw the live suite segfault in three of five full runs while every
/// single test passed, which is what a race on the loop looks like.
static BUILD: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

fn build_lock() -> std::sync::MutexGuard<'static, ()> {
    BUILD
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl WryDriver {
    /// [`Self::new`], off the async runtime.
    ///
    /// `new` blocks for as long as the webview takes to come up — it waits
    /// on a channel with a plain receive — and a blocking wait on a runtime
    /// thread freezes every task that was spawned from that thread and not
    /// yet polled. Measured: the tab-lease watchdog spawned just before the
    /// build was first polled only when the build ended, thirty seconds
    /// later, by which time the lease entry it exists to refresh had gone
    /// stale and a second process had taken the slot. The build runs on the
    /// blocking pool instead; the runtime keeps running everything else.
    pub async fn start(options: WryOptions) -> Result<Self, String> {
        tokio::task::spawn_blocking(move || {
            let _one_at_a_time = build_lock();
            Self::new_locked(options)
        })
        .await
        .unwrap_or_else(|joined| {
            Err(format!(
                "the task building the webview {}",
                if joined.is_panic() {
                    "panicked"
                } else {
                    "was cancelled"
                }
            ))
        })
    }

    /// Bring the GTK loop up (once per process) and make sure one webview
    /// exists on it.
    ///
    /// GTK can only be initialised once, so the loop is a process-wide
    /// singleton: later drivers share it and reuse the live webview. That
    /// matches the engine's own model (one process, one browser).
    pub fn new(options: WryOptions) -> Result<Self, String> {
        let _one_at_a_time = build_lock();
        Self::new_locked(options)
    }

    fn new_locked(options: WryOptions) -> Result<Self, String> {
        // The caller holds the process-wide build lock. Taking it again here is
        // a deadlock on a non-reentrant mutex, which is exactly what an earlier
        // version of start() did by calling new() from inside the closure: every
        // webview boot hung forever, and no suite said so until one was run.
        // start() comes here directly; new() is the door for everyone else.
        let handle = loop_handle()?;
        // The flag is an atomic, read through flag_needs_build: build_instance
        // stores true in the GTK callback that inserts the webview while this
        // thread waits, close() stores false in the callback that clears the
        // map, and the read is one Acquire load. There is no guard to hold
        // across that wait or to carry out of the function that takes it —
        // the mutex this replaced could be held six ways (rounds 45-47), and
        // an atomic cannot be held at all.
        let needs_build = flag_needs_build(&handle);

        if needs_build {
            let (built_tx, built_rx) = std_mpsc::channel::<Result<(), String>>();
            handle
                .proxy
                .send_event(Msg::Build(options, built_tx))
                .map_err(|_| "the GTK thread is gone".to_string())?;
            // The flag is set where the webview is inserted (build_instance),
            // not here: set after the channel reply, a close() that landed
            // between the insert and this line cleared the map and left the
            // flag false until this line raised it — an empty map marked built,
            // and the next driver skipped the build and waited 25 s for a reply
            // (a reviewer bound it; two in-process servers, a µs window).
            match built_rx.recv() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err("the webview never came up".to_string()),
            }
        }
        // A later caller may still ask for a different profile dir; the
        // webview is already up, so this only records the request.
        Ok(Self {
            shared: Arc::clone(&handle.shared),
            instance: "primary".to_string(),
            _loop: Arc::clone(&handle),
        })
    }
    /// Raw protocol call, presented as a CDP facade.
    pub async fn command(&self, method: &str, params: Value) -> Result<Value, String> {
        match method {
            // Same envelope as CDP: { "result": { "type": ..., "value": ... } }
            // on success, { "exceptionDetails": { ... } } on a throw. Every
            // caller in engine.rs unpacks one of those two shapes, so a bare
            // value here would surface as "non-string" / "unexpected type"
            // errors on the page above.
            "Runtime.evaluate" => {
                let expression = params
                    .get("expression")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Runtime.evaluate: expression is required".to_string())?;
                match self.evaluate(expression).await {
                    Ok(value) => {
                        Ok(json!({ "result": { "type": cdp_type_of(&value), "value": value } }))
                    }
                    Err(message) => Ok(json!({ "exceptionDetails": { "text": message } })),
                }
            }
            "Page.navigate" => {
                let url = params
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Page.navigate: url is required".to_string())?;
                self.navigate(url).await.map(|_| json!({}))
            }
            "Page.captureScreenshot" => {
                // Only the plain viewport capture is implemented. Honouring a
                // clip or full-page request with a viewport image would hand
                // back a different picture than was asked for, so those are
                // refused by name instead.
                for unsupported in ["clip", "captureBeyondViewport", "optimizeForSpeed"] {
                    if params.get(unsupported).is_some_and(|v| !v.is_null()) {
                        return Err(format!(
                            "wry backend does not implement Page.captureScreenshot.{unsupported}"
                        ));
                    }
                }
                let png = self.screenshot().await?;
                Ok(json!({ "data": png }))
            }
            "Emulation.setDeviceMetricsOverride" => {
                let width = params
                    .get("width")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "setDeviceMetricsOverride: width is required".to_string())?;
                let height = params
                    .get("height")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "setDeviceMetricsOverride: height is required".to_string())?;
                self.resize(width as u32, height as u32)
                    .await
                    .map(|_| json!({}))
            }
            // Nothing subscribes at this layer, so accepting them keeps the
            // caller's setup sequence unchanged without pretending an event
            // stream exists.
            "Page.enable" | "Runtime.enable" => Ok(json!({})),
            // Browser.close really tears the webview down. It used to be a
            // no-op, so a recycled browser handed the next driver the very
            // same page (the build flag below made the rebuild a no-op).
            "Browser.close" => {
                self.close().await;
                Ok(json!({}))
            }
            other => Err(format!("wry backend does not implement {other}")),
        }
    }

    /// Run a script and return its JSON value.
    pub async fn evaluate(&self, expression: &str) -> Result<Value, String> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        if let Ok(mut evals) = self.shared.evals.lock() {
            evals.insert(seq, tx);
        }
        let wrapped = wrap_script(seq, expression);
        let instance = self.instance.clone();
        on_main(move || {
            INSTANCES.with_borrow(|instances| {
                if let Some(live) = instances.get(&instance)
                    && let Err(e) = live.webview.evaluate_script(&wrapped)
                {
                    tracing::warn!(error = %e, "wry: evaluate_script refused the script");
                }
            });
        });

        match tokio::time::timeout(DEFAULT_EVAL_TIMEOUT, rx).await {
            Ok(Ok(reply)) => match reply.get("ok").and_then(Value::as_bool) {
                Some(true) => Ok(reply.get("value").cloned().unwrap_or(Value::Null)),
                _ => Err(format!(
                    "script error: {}",
                    reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown failure")
                )),
            },
            Ok(Err(_)) => Err("the reply channel was dropped".to_string()),
            Err(_) => {
                if let Ok(mut evals) = self.shared.evals.lock() {
                    evals.remove(&seq);
                }
                Err(format!(
                    "no script reply within {} ms",
                    DEFAULT_EVAL_TIMEOUT.as_millis()
                ))
            }
        }
    }

    /// Navigate and wait for the load event.
    async fn navigate(&self, url: &str) -> Result<String, String> {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut slot) = self.shared.load.lock() {
            *slot = Some((url.to_string(), tx));
        }
        let instance = self.instance.clone();
        let target = url.to_string();
        on_main(move || {
            INSTANCES.with_borrow(|instances| {
                if let Some(live) = instances.get(&instance)
                    && let Err(e) = live.webview.load_url(&target)
                {
                    tracing::warn!(error = %e, "wry: load_url refused the navigation");
                }
            });
        });
        match tokio::time::timeout(DEFAULT_NAVIGATE_TIMEOUT, rx).await {
            Ok(Ok(final_url)) => Ok(final_url),
            Ok(Err(_)) => Err("the load waiter was dropped".to_string()),
            Err(_) => Err(format!(
                "navigation to {url} did not load within {} ms",
                DEFAULT_NAVIGATE_TIMEOUT.as_millis()
            )),
        }
    }

    /// Capture the visible viewport as base64 PNG (the CDP shape).
    async fn screenshot(&self) -> Result<String, String> {
        use webkit2gtk::{SnapshotOptions, SnapshotRegion, WebViewExt};

        let (tx, rx) = oneshot::channel::<Result<Vec<u8>, String>>();
        let instance = self.instance.clone();
        on_main(move || {
            let webview = INSTANCES.with_borrow(|instances| {
                instances.get(&instance).map(|live| live.webview.webview())
            });
            let Some(webview) = webview else {
                let _ = tx.send(Err("no live webview".to_string()));
                return;
            };
            webview.snapshot(
                SnapshotRegion::Visible,
                SnapshotOptions::empty(),
                None::<&webkit2gtk::gio::Cancellable>,
                move |result| {
                    let shot = result
                        .map_err(|e| format!("snapshot: {e}"))
                        .and_then(|surface| {
                            let image = cairo::ImageSurface::try_from(surface)
                                .map_err(|_| "snapshot is not an image surface".to_string())?;
                            let mut png = Vec::new();
                            image
                                .write_to_png(&mut png)
                                .map_err(|e| format!("png encode: {e}"))?;
                            Ok(png)
                        });
                    let _ = tx.send(shot);
                },
            );
        });

        match tokio::time::timeout(DEFAULT_SCREENSHOT_TIMEOUT, rx).await {
            Ok(Ok(Ok(png))) => Ok(base64_encode(&png)),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err("the snapshot channel was dropped".to_string()),
            Err(_) => Err(format!(
                "no snapshot within {} ms",
                DEFAULT_SCREENSHOT_TIMEOUT.as_millis()
            )),
        }
    }

    /// Drop the webview on the GTK thread and mark the loop as not built, so
    /// the next `WryDriver::new` creates a fresh one instead of reusing this.
    ///
    /// Both halves happen in ONE main-thread callback, and the function
    /// returns only once that callback has run. They used to be split by a
    /// 100 ms sleep, and a driver constructed inside that window read the
    /// flag as still built, skipped the build, and evaluated against the
    /// webview that had just been destroyed (measured: "no script reply
    /// within 25000 ms"). Builds run on this same thread, so the main loop
    /// serialises this against them and none can interleave between the two
    /// halves.
    async fn close(&self) {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        on_main(move || {
            INSTANCES.with_borrow_mut(|instances| instances.clear());
            if let Some(Ok(handle)) = LOOP.get() {
                // The map and the flag move in this one callback; nothing
                // else in the file takes a lock on the flag, so there is no
                // collision to lose (the round-37 state, then the round-38
                // nanosecond, were both a lock that could be contended).
                handle.built.store(false, Ordering::Release);
            }
            let _ = done_tx.send(());
        });
        // Bounded: without a running main loop the callback never runs, and
        // the caller (the dispatch loop, during shutdown) must still exit.
        if tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .is_err()
        {
            tracing::warn!("the GTK thread did not acknowledge the webview teardown");
        }
    }

    /// Resize the window (WebKitGTK takes the viewport from its widget).
    ///
    /// The GTK window is resized directly rather than through
    /// `Window::set_inner_size`: that one queues a request for the event
    /// loop to apply later, and with the loop idling in `Wait` the resize
    /// was still pending when the next screenshot was taken (measured: a
    /// 800x600 request captured as 1280x720). `gtk_window().resize()` applies
    /// on the main thread in the same idle callback.
    async fn resize(&self, width: u32, height: u32) -> Result<(), String> {
        use gtk::prelude::GtkWindowExt as _;
        use tao::platform::unix::WindowExtUnix as _;
        use wry::Rect;

        let instance = self.instance.clone();
        on_main(move || {
            INSTANCES.with_borrow(|instances| {
                if let Some(live) = instances.get(&instance) {
                    // Resize the window AND the webview: wry parents the
                    // webview in its own X11 child window, which does not
                    // follow a toplevel resize on its own (measured: the
                    // window went to 800x600 while innerWidth stayed 1280).
                    live.window.gtk_window().resize(width as i32, height as i32);
                    let bounds = Rect {
                        position: LogicalPosition::new(0.0, 0.0).into(),
                        size: LogicalSize::new(f64::from(width), f64::from(height)).into(),
                    };
                    if let Err(e) = live.webview.set_bounds(bounds) {
                        tracing::warn!(error = %e, "wry: set_bounds refused the resize");
                    }
                }
            });
        });
        // Give the toolkit one turn to lay the webview out at the new size.
        tokio::time::sleep(Duration::from_millis(150)).await;
        Ok(())
    }
}

/// Run job on the GTK main thread.
fn on_main<F: FnOnce() + Send + 'static>(job: F) {
    let mut job = Some(job);
    glib::idle_add(move || {
        if let Some(job) = job.take() {
            job();
        }
        glib::ControlFlow::Break
    });
}

/// Wrap a script so its value (or its error) is posted back under `seq`
/// through the named script-message channel.
///
/// CDP's `Runtime.evaluate` takes an *expression*; shirabe's page scripts are
/// mostly IIFEs such as `(() => JSON.stringify(...))()`. A wrapper that put the
/// script inside a function body would silently turn those into expression
/// statements and answer `null` (measured: `(() => 42)()` came back null while
/// `return 42` came back 42). So the script is first evaluated as an
/// expression, and only when that is a syntax error is it run as a function
/// body — which is what keeps `return ...` and `await ...` working too.
fn wrap_script(seq: u64, script: &str) -> String {
    let mut out = String::new();
    out.push_str("(async () => {\n");
    out.push_str("  const __post = (message) => window.webkit.messageHandlers['");
    out.push_str(REPLY_CHANNEL);
    out.push_str("'].postMessage(message);\n");
    out.push_str("  const __reply = (payload) => {\n");
    out.push_str("    try { __post(Object.assign({ id: ");
    out.push_str(&seq.to_string());
    out.push_str(" }, payload)); }\n");
    out.push_str("    catch (e) { __post({ id: ");
    out.push_str(&seq.to_string());
    out.push_str(", ok: false, error: 'not JSON-serializable: ' + String(e) }); }\n");
    out.push_str("  };\n");
    out.push_str("  try {\n");
    out.push_str("    const __src = ");
    out.push_str(&serde_json::to_string(script).unwrap_or_default());
    out.push_str(";\n");
    out.push_str(
        "    const __AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;\n",
    );
    out.push_str("    let __value;\n");
    out.push_str(
        "    try { __value = await (new __AsyncFunction('return (' + __src + ')'))(); }\n",
    );
    out.push_str("    catch (__e) {\n");
    out.push_str("      if (__e instanceof SyntaxError) { __value = await (new __AsyncFunction(__src))(); }\n");
    out.push_str("      else { throw __e; }\n");
    out.push_str("    }\n");
    // A value that is not JSON-serializable — a function, a symbol, a BigInt,
    // a cycle — is dropped by the webkit message channel without an error, so
    // the caller waits out the whole timeout. What CDP answers for a
    // function-valued expression is a remote object (`{type: "function",
    // value: {}}`), no use to a caller that asked for a value; the answer here
    // is null for it, and for any other value it cannot serialize, rather than
    // a silent hang.
    out.push_str("    let __out = __value;\n");
    out.push_str("    if (__out === undefined || typeof __out === 'function' || typeof __out === 'symbol') { __out = null; }\n");
    out.push_str("    else { try { __out = JSON.parse(JSON.stringify(__out)); } catch (e) { __out = null; } }\n");
    out.push_str("    __reply({ ok: true, value: __out });\n");
    out.push_str("  } catch (e) {\n");
    out.push_str("    __reply({ id: ");
    out.push_str(&seq.to_string());
    out.push_str(", ok: false, error: String(e) + ' ' + String((e && e.stack) || '') });\n");
    out.push_str("  }\n");
    out.push_str("})();");
    out
}

/// Whether a page-load event answers the pending navigation waiter.
///
/// A waiter is answered for the URL it asked for, or for a different,
/// non-blank page (a redirect). The blank page every webview starts on
/// answers nobody: its finished event once satisfied the next navigation's
/// waiter, and /navigate reported ok with the previous, empty title while
/// the page was still loading (one run in four). MUT:load-waiter -- answer
/// the waiter for any event, or for the blank page, and the test below fails.
fn load_waiter_answered(target: &str, url: &str) -> bool {
    target == url || url != "about:blank"
}

/// The `type` tag CDP attaches to a `Runtime.evaluate` result.
fn cdp_type_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "object",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "number",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) | Value::Object(_) => "object",
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Whether the loop still needs a webview built. The flag is an atomic, so
/// there is no guard to hold, leak, or carry across the caller's wait at all —
/// what six rounds of text pins over a mutex could never prove.
fn flag_needs_build(handle: &Arc<LoopHandle>) -> bool {
    !handle.built.load(Ordering::Acquire)
}
/// Build the window and webview. Runs inside the event-loop handler, which is
/// the only place that can hand out the target a window needs.
fn build_instance(target: &EventLoopWindowTarget<Msg>, options: &WryOptions) -> Result<(), String> {
    let already = INSTANCES.with_borrow(|instances| !instances.is_empty());
    if already {
        return Ok(());
    }
    let (width, height) = options.viewport.unwrap_or((1280, 800));
    let window = WindowBuilder::new()
        .with_title("shirabe (wry)")
        .with_inner_size(LogicalSize::new(f64::from(width), f64::from(height)))
        .with_decorations(false)
        .with_resizable(true)
        .build(target)
        .map_err(|e| format!("window: {e}"))?;

    let mut context = WebContext::new(options.profile_dir.clone());
    let mut builder = WebViewBuilder::new_with_web_context(&mut context)
        .with_url(options.url.as_deref().unwrap_or("about:blank"))
        .with_on_page_load_handler(|event, url| {
            if matches!(event, wry::PageLoadEvent::Finished) {
                let waiter = SHARED.with_borrow(|shared| {
                    let mut guard = shared.load.lock().ok()?;
                    // A page-load event finishes *something*, not necessarily
                    // what was asked for: the webview starts at about:blank,
                    // and its finished event satisfied the next navigation's
                    // waiter — /navigate then answered ok with the previous
                    // (empty) title while the page was still loading. A
                    // waiter is taken only for the URL it asked for, or for a
                    // different, non-blank page (a redirect).
                    match guard.as_ref() {
                        Some((target, _)) if load_waiter_answered(target, &url) => guard.take(),
                        _ => None,
                    }
                });
                if let Some((_, tx)) = waiter {
                    let _ = tx.send(url);
                }
            }
        });
    if let Some(agent) = options.user_agent.as_deref().filter(|a| !a.is_empty()) {
        builder = builder.with_user_agent(agent);
    }
    let webview = builder
        .build(&window)
        .map_err(|e| format!("webview: {e}"))?;

    {
        use javascriptcore::ValueExt as _;
        use webkit2gtk::{UserContentManagerExt as _, WebViewExt as _};

        let manager = webview
            .webview()
            .user_content_manager()
            .ok_or_else(|| "the webview has no user content manager".to_string())?;
        // Connect before registering, as the WebKitGTK documentation says.
        manager.connect_script_message_received(Some(REPLY_CHANNEL), move |_, message| {
            let raw = message
                .js_value()
                .and_then(|value| value.to_json(0))
                .map(|json| json.to_string())
                .unwrap_or_default();
            let Ok(reply) = serde_json::from_str::<Value>(&raw) else {
                tracing::warn!("wry: the reply channel got a non-JSON message");
                return;
            };
            let Some(seq) = reply.get("id").and_then(Value::as_u64) else {
                return;
            };
            let sender = SHARED.with_borrow(|shared| {
                shared
                    .evals
                    .lock()
                    .ok()
                    .and_then(|mut evals| evals.remove(&seq))
            });
            if let Some(tx) = sender {
                let _ = tx.send(reply);
            }
        });
        if !manager.register_script_message_handler(REPLY_CHANNEL) {
            return Err("could not register the reply channel".to_string());
        }
    }

    // ...and the flag that says the loop has a webview is set in the same
    // callback that inserts it, so a close() cannot see one without the other.
    if let Some(Ok(handle)) = LOOP.get() {
        handle.built.store(true, Ordering::Release);
    }
    INSTANCES.with_borrow_mut(|instances| {
        instances.insert(
            "primary".to_string(),
            Instance {
                _context: context,
                webview,
                window,
            },
        );
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{REPLY_CHANNEL, load_waiter_answered, wrap_script};

    #[test]
    fn a_load_waiter_is_answered_only_for_its_own_page() {
        let target = "https://example.test/form";
        assert!(
            load_waiter_answered(target, target),
            "the page it asked for"
        );
        assert!(
            load_waiter_answered(target, "https://example.test/moved"),
            "a redirect to another page"
        );
        assert!(
            !load_waiter_answered(target, "about:blank"),
            "the blank page the webview started on answers nobody"
        );
        // A navigation to the blank page is answered by the blank page: an
        // explicit target is the target, whatever it is.
        assert!(load_waiter_answered("about:blank", "about:blank"));
    }

    /// The accept rule is used at its one call site. The rule itself is
    /// pinned as a function above; a call site replaced with an
    /// unconditional arm left the whole wry HTTP suite green.
    /// MUT:load-waiter-call -- replace the guard with any-match and this
    /// fails.
    #[test]
    fn the_load_waiter_call_site_asks_the_rule() {
        // Halves, so this test's own text cannot satisfy the check.
        let call = concat!("if load_waiter_answered(target, &url) => guard", ".take()");
        let source = include_str!("wry_backend.rs");
        assert!(source.contains(call), "the handler no longer asks the rule");
        let take = concat!("=> guard", ".take()");
        assert_eq!(
            source.matches(take).count(),
            1,
            "a second guard.take() arm appeared"
        );
    }

    // MUT:reply-channel-name -- rename the channel in the wrapper without
    // renaming the registration and this test goes red.
    #[test]
    fn wrapper_posts_through_the_registered_channel() {
        let wrapped = wrap_script(7, "return 1;");
        // Spelled out, not a substring: a wrapper naming a channel
        // "shirabe_renamed" still contains "shirabe" and would pass a
        // substring check while posting to a channel nobody registered.
        assert!(
            wrapped.contains(&format!("messageHandlers['{REPLY_CHANNEL}']",)),
            "the wrapper must name the registered channel exactly: {wrapped}"
        );
        assert!(
            wrapped.contains("messageHandlers"),
            "the reply must travel on a script-message channel: {wrapped}"
        );
        assert!(
            wrapped.contains("id: 7"),
            "the reply carries its sequence: {wrapped}"
        );
        assert!(
            wrapped.contains("async () =>"),
            "the body is awaited: {wrapped}"
        );
    }

    // MUT:script-error-reply -- drop the catch arm and a throwing script
    // would hang instead of answering.
    // MUT:catch-arm -- keep the arm but empty it, and the assertion on what
    // the arm answers fails. MUT:script-catch-keyword -- turn the outer
    // `catch` into `finally` and the reply is never posted; the pin reads the
    // LAST catch, so the inner JSON round-trip's catch cannot stand in for it.
    #[test]
    fn wrapper_reports_errors_instead_of_hanging() {
        let wrapped = wrap_script(1, "throw new Error('boom')");
        assert!(wrapped.contains("ok: false"), "{wrapped}");
        // The reply must be posted from INSIDE the catch arm: an empty catch
        // (a valid, silent form) leaves the caller waiting for a reply that
        // never comes. Pin what the arm does, not just that it exists.
        let catch_at = wrapped.rfind("} catch (e) {").expect("an outer catch arm");
        let after = &wrapped[catch_at..];
        assert!(
            after.contains("ok: false"),
            "the outer catch must answer the caller: {after}"
        );
        // ...and it is the arm that answers, not a later text: the reply line
        // follows the catch header, with nothing between them but the call.
        // `rfind` alone found the inner JSON round-trip's `catch (e)` when
        // the outer one became `finally` (a reviewer wrote it; the lib pin
        // stayed green and only the display suite redded).
        let arm = wrapped
            .strip_prefix(&wrapped[..catch_at + "} catch (e) {".len()])
            .expect("the arm");
        let first_line = arm
            .lines()
            .find(|l| !l.trim().is_empty())
            .expect("the reply");
        assert!(
            first_line.trim_start().starts_with("__reply({"),
            "the outer catch does not answer first: {first_line:?}"
        );
    }

    #[test]
    fn wrapper_carries_the_body_verbatim() {
        let body = "return document.title";
        assert!(wrap_script(2, body).contains(body));
    }
}
