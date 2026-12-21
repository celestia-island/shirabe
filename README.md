<p align="center"><img src="https://raw.githubusercontent.com/celestia-island/celestia-island.github.io/main/res/logos/shirabe.webp" alt="Shirabe" width="240" /></p>

<h1 align="center">Shirabe</h1>

<p align="center"><strong>Headless browser automation</strong></p>

<div align="center">

[![License: SySL-1.0](https://img.shields.io/badge/License-SySL--1.0-blue.svg)](https://sysl.celestia.world)
[![GitHub](https://img.shields.io/badge/github-celestia--island%2Fshirabe-blue.svg)](https://github.com/celestia-island/shirabe)
[![Checks](https://img.shields.io/github/actions/workflow/status/celestia-island/shirabe/checks.yml)](https://github.com/celestia-island/shirabe/actions/workflows/checks.yml)
[![Docs](https://img.shields.io/badge/docs-shirabe.docs.celestia.world-blue)](https://shirabe.docs.celestia.world)
[![docs.rs](https://docs.rs/shirabe/badge.svg)](https://docs.rs/shirabe)

</div>

<div align="center">

**English** ·
[简体中文](./docs/zhs/README.md) ·
[繁體中文](./docs/zht/README.md) ·
[日本語](./docs/ja/README.md) ·
[한국어](./docs/ko/README.md) ·
[Français](./docs/fr/README.md) ·
[Español](./docs/es/README.md) ·
[Русский](./docs/ru/README.md) ·
[العربية](./docs/ar/README.md)

</div>

## Introduction

shirabe is a lightweight, Rust-native browser automation library and debug
server. It drives any browser that speaks the Chrome DevTools Protocol — Google
Chrome, Chromium, Microsoft Edge — through one hand-rolled CDP engine, and
exposes the whole thing over a small HTTP API. It is the browser backbone
extracted from the tairitsu packager, hardened to stand on its own.

The guiding idea is the same as [ort](https://crates.io/crates/ort) for ONNX
Runtime: **you should never have to install a browser by hand.** A pinned
Chrome for Testing build is fetched into a shared cache at build time (or on
first use), located transparently, and driven through CDP. Pin a different
backend, ship native libs with your product, route the download through a
mirror or proxy — all from environment variables.

## Quick start

### CLI

```bash
# Zero-config: auto-discovers Chrome/Chromium/Edge, or fetches Chrome for Testing.
shirabe debug --port 3001

# Pin a backend, route the browser through a proxy.
SHIRABE_BACKEND=chromium shirabe debug --port 3001 --proxy http://localhost:7890

# Then drive it over HTTP.
curl -X POST http://localhost:3001/navigate \
  -H "Content-Type: application/json" -d '{"url":"https://example.com"}'
curl -X POST http://localhost:3001/screenshot -d '{}'
```

### npx (no Rust toolchain required)

Prebuilt binaries are published to npm, so you can run `shirabe` with a single
command — no `cargo build`, no Chrome install:

```bash
npx @celestia-island/shirabe debug --port 3001
```

The `@celestia-island/shirabe` root package pulls the right platform
subpackage (`-linux-x64` / `-darwin-arm64` / `-win32-x64`) automatically via
`optionalDependencies` + a postinstall selector. To pin a version:

```bash
npx @celestia-island/shirabe@0.1.0 debug --port 3001
```

### Library

```rust
use shirabe::{start_debug_server, DebugServerConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = DebugServerConfig {
        base_url: "about:blank".to_string(),
        dev_port: 0,
        dist_dir: String::new(),
        package_name: String::new(),
        proxy: Some("http://localhost:7890".to_string()),
    };
    start_debug_server(cfg, 3001).await
}
```

## Backends & zero-config resolution

Pick a backend with `SHIRABE_BACKEND=chrome|chromium|edge|firefox|servo|wry|auto`
(default `auto`). The **Chromium family** (Chrome / Chromium / Edge) is driven
in-process through our own CDP engine; **Firefox** and **Servo** take a
different path — their cores are built by the browser vendors and shipped as
dynamic libraries, which shirabe drives through a thin C-binding FFI contract
(the `foreign-engine` feature, see
[Foreign Engines](./docs/en/guides/foreign-engines.md)). Whichever is chosen,
shirabe resolves it in this order:

1. **Backend-specific override** — `CHROME_PATH` / `CHROMIUM_PATH` / `EDGE_PATH`.
2. **Build-time baked path** — `SHIRABE_BROWSER_PATH`, emitted by `build.rs`
   when the `auto-fetch` feature downloads Chrome for Testing during the build.
3. **System binary** on `$PATH` and well-known install locations.
4. **Runtime fetch** (the `runtime-fetch` feature) — download the pinned build
   into the shared cache.

**`wry`** (feature `wry-backend`, Linux) needs none of that: the page is a
WebKitGTK webview inside the shirabe process, so there is no executable to
resolve, fetch or kill. It exists for hosts that have no Chromium binary — a
container with a virtual display, a node that runs the browser as a service.
Under it the page-level operations are real (navigate, evaluate, DOM, snapshot,
screenshot, resize, close) and the rest is refused by name (`Input.*` for
click / type / press-key, history navigation, element and full-page captures),
because WebKitGTK does not expose them through the CDP facade the engine
speaks. A build without the feature refuses `SHIRABE_BACKEND=wry` outright
rather than falling back to a Chromium.

Download knobs (build time and runtime alike):

| Env | Purpose |
|-----|---------|
| `SHIRABE_CHROME_VERSION` | Override the pinned Chrome for Testing version. |
| `SHIRABE_CHROME_MIRROR` | Download from a mirror instead of `storage.googleapis.com`. |
| `SHIRABE_CHROME_SHA256` | At build time the checksum is mandatory by default: build.rs pins every Chrome archive sha256 (CHROME_SHA256) and aborts on mismatch or missing pin. At runtime the same pinned table drives the cache-trust marker; an unpinned version or combination stays un-checked, and a failed re-install of an unvouched tree falls back to it with a warning instead of erroring (point `CHROME_PATH` at a trusted build to avoid that). This env var only overrides the pinned digest. |
| `SHIRABE_DOWNLOAD_PROXY` | Route the download through `http://` / `https://` / `socks5://` proxy. |
| `SHIRABE_DOWNLOAD_TIMEOUT_SECS` | Per-request timeout (default 600). |
| `SHIRABE_SKIP_BROWSER_FETCH` | Skip both build-time and runtime downloads. |
| `SHIRABE_BACKEND` | Which page backend to drive (see above). |

## Shipping native libraries with your product

A fetched Chrome build (and your own crate) depend on native libraries that a
clean container may lack. shirabe gives packagers two tools:

- **Declarative bundle** — list the `.so` / `.dylib` / `.dll` files to ship via
  `SHIRABE_BUNDLE_LIBS` (path-sep list) or `SHIRABE_BUNDLE_MANIFEST` (a
  `bundle.toml` of `[[lib]]` tables). Example manifest:

  ```toml
  [[lib]]
  path = "third_party/libfoo.so"
  optional = true
  target_os = "linux"

  [[lib]]
  path = "third_party/foo.dll"
  ```

- **Dependency scan** — `shirabe::collect_runtime_deps(exe)` enumerates the
  shared libraries a binary links against (`ldd` / `otool -L` / a PE import
  scan), and `shirabe::render_bundle_report(&BundleReport::build(&exe))` prints
  everything a release script should copy alongside the binary.

```rust
use shirabe::{BundleReport, render_bundle_report};
let report = BundleReport::build(&backend_exe);
print!("{}", render_bundle_report(&report));
```

## HTTP API

| Method | Path | Description |
|--------|------|-------------|
| `GET`  | `/health` | Server health |
| `GET`  | `/info` | Browser status + selected backend + tab slots |
| `POST` | `/navigate` | Navigate to a URL |
| `POST` | `/click` | Click an element |
| `POST` | `/type` | Type text |
| `POST` | `/evaluate` | Execute JavaScript |
| `POST` | `/screenshot` | Capture a screenshot |
| `POST` | `/wait-for-selector` | Wait for an element |
| `GET`  | `/dom` | Query the DOM |
| `GET`  | `/a11y` | Accessibility tree |
| `POST` | `/batch` | Batch operations |
| `POST` | `/browser/close` | Tear the browser down (kills Chrome, or closes the webview) and release its tab slot; the next call rebuilds it lazily |
| `POST` | `/browser/restart` | Restart the browser (`{"override": true}` exceeds the tab cap) |

…plus console, network and websocket capture endpoints for full control.

## Resource guards

Headless browsers are memory-hungry, so shirabe enforces a set of rigid
defaults that keep a swarm of sessions (or one runaway agent) from eating the
machine. Every lock is tunable through the `SHIRABE_*` env namespace — i.e.
the MCP server's env configuration — but the defaults are deliberately strict:

| Env | Default | Effect |
|-----|---------|--------|
| `SHIRABE_MAX_TABS` | `3` | Machine-wide cap on concurrent browsers (a cross-process lease file with heartbeat-based expiry). Exceeding it denies the spawn with a warning that names both remedies: pass `override=true` (tool/API) or close other browsers first. |
| `SHIRABE_IDLE_TIMEOUT_SECS` | `300` | A browser with no commands for this long is recycled (killed, slot released). `0` disables. The next tool call lazily restarts it. |
| `SHIRABE_BOOT_WAIT_SECS` | `20` | How long a request that needs a browser waits for one that is still starting, then answers 503 `the browser is still starting` instead of stalling for the boot (which can outlast a caller's own timeout on a loaded host). `0` answers at once; values above `300` are read as `300`. |
| `SHIRABE_TAB_MEM_LIMIT_MB` | `150` | Per-tab JS-heap ceiling; the tab is force-crashed (`Page.crash`) when exceeded. `0` disables. |
| `SHIRABE_FPS_CAP` | `15` | `requestAnimationFrame` throttled to this many callbacks/sec on every page. `0` disables. |
| `SHIRABE_DISABLE_PERF_LOCKS` | unset | `1` / `true` turns the memory ceiling and fps cap off in one go. |
| `SHIRABE_LEASE_FILE` | temp dir | Location of the tab-lease heartbeat file (mainly for tests). |
| `SHIRABE_PROFILE_DIR` | unset | A directory the browser keeps its profile in. A value with a colon is read as `<root>:<workspace|user>:<owner_id>` (a leading Windows drive letter is part of the root) and resolved to `<root>/profiles/<kind>/<owner_id>`, so two owners never share logins; a mistyped value is refused rather than taken for a path. |

## Attach to a running browser

shirabe debug --connect <endpoint> reuses a browser that is already running
instead of starting one. The endpoint is a devtools HTTP port
("127.0.0.1:9222"), a full URL ("http://127.0.0.1:9222"), or a browser
WebSocket URL ("ws://..."). shirabe probes the target list and reuses its
first page; the browser is never closed by shirabe and takes no slot in the
tab lease, because it belongs to whoever started it. Pair it with
SHIRABE_PROFILE_DIR when you own the browser: the two together are the
persistent-profile-plus-fixed-port shape workspace browser lanes ask for.

Recycling always prefers a graceful `Browser.close` on the browser-level
devtools socket, so the whole Chromium process tree exits — killing only the
main process would orphan its renderer/gpu/network children on Windows. Under
`wry` the webview is closed in the process-wide GTK loop, which dropping the
driver alone would leave alive; the memory ceiling and the fps cap have no
counterpart there and are not applied, and neither is `--proxy` — the wry
backend opens its pages directly and says so in its log when one was asked
for.

## MCP server

Build shirabe with the `mcp` feature and run the stdio server — it hosts the
headless-browser debug API **in-process** (no separate `shirabe debug` daemon
to launch) and exposes its operations to AI coding assistants over the Model
Context Protocol:

```bash
shirabe mcp                       # stdio, for an MCP client on the same machine
shirabe mcp --http 0.0.0.0:3908   # stateless streamable HTTP, for a node that dials it
```

`--http` is how a browser inside a container is reached from outside it. The
face is stateless by design — one JSON answer per POST, no session, no event
stream — because its caller sends independent requests and keeps no session.
Set `SHIRABE_MCP_TOKEN` to require `Authorization: Bearer <token>` on `/mcp`.
`GET /health` stays public, and says what became of the browser: 503 once an
attempt to start it has failed, and 503 `stuck` while an attempt has been under
way for ten minutes (no clock ends a build, so this is where a hung one is told
from a slow one); 200 otherwise, with `status` `starting` while a boot is under
way and `connected` telling an engine that is up from one that is idle
(recycled, and rebuilt by the next call). So a health check neither calls a
dead or stuck engine healthy nor wakes an idle one. The Host check stays on:
loopback and the bound address are admitted, and `SHIRABE_MCP_ALLOWED_HOSTS`
(comma-separated) admits further names. A tool reports a refused action as an
error naming what the backend cannot do; it never reports an action that did
not happen.

The server advertises fourteen browser tools — `browser_navigate`,
`browser_navigate_back`, `browser_navigate_forward`, `browser_snapshot`,
`browser_dom`, `browser_screenshot`, `browser_click`, `browser_type`,
`browser_press_key`, `browser_evaluate`, `browser_console_messages`,
`browser_resize`, `browser_close`, and `browser_analyze_screenshot` — plus
`init`, each proxying over loopback to the in-process CDP engine.
`browser_analyze_screenshot` additionally sends the capture to a vision model
(see [Vision analysis](#vision-analysis)) and returns the review text in one
call. One process is both the browser
and the MCP server; when it exits, Chrome is killed. The `init` tool takes
`resume` (keep a healthy browser) and `override` (exceed the tab cap) flags;
`browser_close` releases the tab slot for other sessions. Wire it into an MCP
client:

```json
{
  "mcpServers": {
    "shirabe": { "command": "shirabe", "args": ["mcp"] }
  }
}
```

Set `SHIRABE_URL` to change the page the browser opens on startup (default
`about:blank`) and `SHIRABE_DOWNLOAD_PROXY` to route Chrome's traffic through a
proxy. The browser backend, mirror, and fetch knobs from the library all still
apply.

## Development

```bash
SHIRABE_SKIP_BROWSER_FETCH=1 cargo clippy --all-targets --all-features -- -D warnings
SHIRABE_SKIP_BROWSER_FETCH=1 cargo test --all-features
```


## Vision analysis

`browser_analyze_screenshot` asks a vision-capable model to review a
screenshot (layout structure, rendering issues, CSS suggestions). Models are
resolved from a `provider-registry` checkout — model TOMLs under
`models/<provider>/<model>.toml`, endpoint configs under
`entrypoint/<provider>/default.toml`:

| Env | Default | Effect |
|-----|---------|--------|
| `SHIRABE_VISION_REGISTRY` | `./provider-registry` or `../provider-registry` | Explicit registry directory (must contain `models/` + `entrypoint/`). |
| `SHIRABE_VISION_MODEL` | cheapest chat model with a key | Pin a model id; a typo is an error, never a fallback. |
| `SHIRABE_VISION_API_KEY` | unset | Explicit deployment-wide key override. Without it only the provider's own env var (e.g. `XAI_API_KEY`) is used — a generic key is never sent to a different provider. |

Only OpenAI-compatible chat endpoints (`protocol = "openai_chat_v1"`) are
supported, and image/video-generation models (`max_output_tokens = 0`) are
excluded from selection.

## MCP Server Deployment

For production MCP deployments, use an **auto-restart wrapper** to keep the server alive across updates without interrupting the client session.

### Recommended launcher

#!/bin/bash
while true; do
  /path/to/shirabe mcp
  sleep 0.2
done

### How it works

1. The wrapper runs `shirabe mcp` in a `while true` loop.
2. If the process exits, it restarts within 0.2 seconds.
3. To update: `kill $(pgrep -f "shirabe mcp" | head -1)`

## License

SySL-1.0 (Synthetic Source License). See [LICENSE](./LICENSE) or the [SySL website](https://sysl.celestia.world).
