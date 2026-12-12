# Foreign engines — Firefox & Servo

The Chromium family (Chrome / Chromium / Edge) is driven in-process through
shirabe's own CDP engine. **Firefox** and **Servo** take a different path: their
cores are huge, so we let the browser vendors (or anyone building those cores)
compile a tiny adapter against a fixed C ABI and ship it as a dynamic library —
the same model [ort](https://crates.io/crates/ort) uses for ONNX Runtime.
shirabe is the "thin C-binding wrapper": it dlopens the vendor lib and routes
calls through a generic [`Engine`](https://shirabe.docs.celestia.world) trait.

```mermaid
flowchart LR
    APP["your app"] --- CDP["shirabe (CDP engine)"]
    APP --- FFI["shirabe (FFI wrapper)"]
    CDP --- CHROME["Chrome / Chromium / Edge (in-process)"]
    FFI --- FFILIB["libshirabe_engine_firefox"]
    FFILIB --- FIREFOX["Firefox core"]
    FFI --- SERVOLIB["libshirabe_engine_servo"]
    SERVOLIB --- SERVO["Servo core"]
```

## Enabling

```toml
shirabe = { version = "0.1", features = ["foreign-engine"] }
```

Then select a foreign backend:

```bash
SHIRABE_BACKEND=firefox shirabe debug --port 3001
SHIRABE_BACKEND=servo   shirabe debug --port 3001
```

## The C ABI a vendor lib exports

```c
typedef struct shirabe_engine shirabe_engine;

shirabe_engine *shirabe_engine_new(const char *options_json);   /* JSON opts   */
void  shirabe_engine_destroy(shirabe_engine *eng);
int   shirabe_engine_navigate(shirabe_engine *eng, const char *url);
char *shirabe_engine_evaluate(shirabe_engine *eng, const char *js); /* JSON out */
void  shirabe_engine_free_string(shirabe_engine *eng, char *s);
int   shirabe_engine_screenshot(shirabe_engine *eng,
                                unsigned char **out, size_t *out_len);   /* PNG */
void  shirabe_engine_free_pixels(shirabe_engine *eng, unsigned char *buf, size_t len);
const char *shirabe_engine_id(void);                              /* "firefox" … */
```

A few hundred lines of adapter code against this ABI is enough to drive a whole
browser core.

**Status of this path.** The ABI and `CdylibEngine` are in place, but the debug
server does not route through them yet: `engine.rs` drives Chromium over CDP and
(with the `wry-backend` feature) a WebKitGTK webview through the `PageDriver`
seam, and nothing constructs a `CdylibEngine`. A vendor lib built against this
contract can be opened and driven as a library today, but selecting
`SHIRABE_BACKEND=firefox` or `servo` does not yet put that engine behind the
HTTP API. Wiring the FFI engine into the same seam is the remaining step.

## The seam a second backend actually plugs into

Every command the HTTP API serves talks to the page through two operations,
`command(method, params)` and `evaluate(js)`, behind the `PageDriver` enum. A
new backend implements those two and nothing above it changes. The wry
backend (`SHIRABE_BACKEND=wry`, feature `wry-backend`) is the working example: it
answers as a CDP facade, so the page-level JavaScript in `engine.rs` stays one
implementation. It is in-process rather than a `dlopen`ed lib because wry is an
ordinary crate dependency; the FFI contract above remains the model for cores
that cannot be one.

## Where the lib comes from

`CdylibEngine::open` looks for `libshirabe_engine_<id>.{so,dylib,dll}` in:

1. `SHIRABE_ENGINE_PATH` — explicit override.
2. next to the current executable.
3. `<cache>/shirabe/engines/<id>/` — where the release-fetch step places
   downloaded copies (a release workflow publishes prebuilt libs to GitHub
   Releases under their own tags).

Until a vendor publishes a lib, selecting Firefox/Servo returns a clear error
pointing at the FFI contract — shirabe never tries to spawn `firefox` as if it
spoke CDP.
