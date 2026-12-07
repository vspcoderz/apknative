<h1 align="center">apknative</h1>
<p align="center"><strong>Run Android apps natively on Linux — no emulator, no QEMU, no Android VM.</strong><br>
apknative parses an APK and executes its Dalvik bytecode directly in Rust, then renders WebView-backed apps to real pixels with a Linux browser.</p>

<p align="center">
  <a href="https://github.com/vspcoderz/apknative/actions/workflows/build.yml"><img alt="build" src="https://github.com/vspcoderz/apknative/actions/workflows/build.yml/badge.svg"></a>
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/rust-stable-orange"></a>
  <a href="#license"><img alt="MIT" src="https://img.shields.io/badge/license-MIT-blue"></a>
</p>

<p align="center">
  <img src="wynk-screenshot.png" alt="WYNK Music running via apknative screenshot" width="360">
</p>
<p align="center"><em>WYNK Music (wynk-music-0.2.1-android.apk) running under apknative and rendered to <code>wynk-screenshot.png</code> — live page, app-built user-agent, app-injected bridge script.</em></p>

## Table of contents

- [Why](#why)
- [Quick start](#quick-start)
- [GUI](#gui)
- [Screenshot proof](#screenshot-proof)
- [How it works](#how-it-works)
- [Commands & flags](#commands--flags)
- [Status](#status)
- [Performance](#performance)
- [Tests](#tests)
- [CI](#ci)
- [Troubleshooting](#troubleshooting)
- [Project layout](#project-layout)
- [Development](#development)
- [License](#license)

## Why

Emulators virtualise a whole Android device — kernel, framework, GPU, the lot — just to run one app's bytecode. apknative skips the device: it reads the APK's DEX files, manifest and assets, and interprets the app's own Dalvik bytecode on a small heap in Rust, answering framework calls with built-in shims. For WebView-backed apps (whose entire UI is a web page) it also records exactly what the app asked its WebView to do and replays that into a real Linux Chromium, producing an actual screenshot — still with the app's own logic driving everything.

## Quick start

### Prerequisites

- **Rust** (stable) — `cargo build --release`
- A Java 17+ JDK and a `d8`/`r8` jar — only for the test suites in `testdata/`
- For `screenshot`: a Chromium/Chrome/Firefox already on your system, a Playwright Chromium (`pip install playwright && python3 -m playwright install --only-shell chromium`), or set `APKNATIVE_BROWSER=/path/to/chrome`

### Build & run

```sh
cargo build --release

./target/release/apknative run app.apk                       # run an APK (launcher Activity, exits)
./target/release/apknative run app.apk --simulate-page       # + drive its WebViewClient callbacks
./target/release/apknative live app.apk                      # LIVE: interactive browser window, app keeps running
./target/release/apknative play app.apk                      # play a Canvas game: frames + touch -> PNG
./target/release/apknative screenshot app.apk out.png        # run it and render its WebView to a PNG
./target/release/apknative                                   # bare invocation opens the GUI
./target/release/apknative app.apk                           # GUI with this APK pre-selected
./target/release/apknative gui app.apk                       # same, explicit
```

No command? `apknative --help` prints the full usage.

## GUI

Bare `./apknative` (or `./apknative app.apk`) opens the window directly — the GUI is the primary interface now; the CLI subcommands remain for scripting. The window lets you manage and launch APKs:

- **Add APK…** file picker, a path field, or drag-and-drop onto the window
- APK list with remove buttons; a **Selected APK** panel showing path, size, DEX count, package and launcher activity (read from the manifest)
- **Launch app** — opens the app live (a real browser window for WebView apps; page↔app bridge traffic flows both ways)
- **Run** — streams the app's output live; **Stop** — kills the child
- **Screenshot** — runs the app, renders its WebView, and shows the resulting PNG in the preview pane (also saved next to the APK as `<name>-screenshot.png`)
- Status line with elapsed time while a run is in flight

<p align="center">
  <img src="gui-screenshot.png" alt="apknative GUI with Wynk selected and its screenshot previewed" width="860">
</p>

The GUI spawns the same CLI (`run`/`screenshot`) as a child process, so what you see is exactly what a terminal would print.

## Screenshot proof

Taking the Wynk screenshot end-to-end (the image at the top of this README):

```
$ ./target/release/apknative screenshot wynk-music-0.2.1-android.apk wynk-screenshot.png
no main(); launching Activity: xyz.yesitsblake.wynk.MainActivity
apknative: lifecycle + page simulation in 5.8ms (2938 steps, +0 injected script(s))
apknative: WebView #20: url=https://music.yesitsblake.xyz ua=Some("Mozilla/5.0 … Chrome/120.0 Mobile Safari/537.36 WYNKAndroid/0.2.1") js=true dom_storage=true interfaces=[] document_start_scripts=0 evaluated_scripts=0 client=333
apknative: document-start scripts (boundary): 1
apknative: web-message listeners: ["WynkAndroid"]
apknative: screenshot wynk-screenshot.png (412x915, 82799 bytes) via …/chrome-headless-shell in 2.46s [2457ms]
apknative: page title: WYNK Music
```

Note what's app-controlled here: the URL, the user-agent (the APK appends `WYNKAndroid/0.2.1` itself), the document-start script (the APK's `assets/wynk.js`, with its `__DEVICE__` placeholder already substituted by app bytecode), and the `WynkAndroid` JS bridge name. apknative runs the setup; Chromium renders it.

## Live mode: the whole app, interactively

`apknative live <apk>` is the opposite of a one-shot screenshot: it keeps the app running. For a WebView-backed app it opens a real Chromium window on the app's page (the app's own URL, user-agent and injected scripts), with a persistent browser profile — log in, click around, browse, play. Every call the page makes into the app's JS bridge (e.g. Wynk's `window.WynkAndroid.postMessage({media: …})`) is dispatched into the app's own bytecode in the interpreter, and scripts the app evaluates in response (inset adjustments, media commands) are sent straight back into the page. Bridge traffic is logged as `[bridge]` / `[evaluate]` lines.

Any APK works with `live`: WebView apps get the interactive window; every other app gets its full Activity lifecycle executed by the interpreter (logs, toasts, preferences, `startActivity` calls reported). Plain dex programs with a `main` run to completion. `run` remains the one-shot version — it executes the lifecycle once and exits by design, and now says so (with the `live`/`gui` follow-up command) whenever the app had a WebView.

Scripted/headless live sessions (same machinery, no window): `--headless --duration-ms N --eval "document.title"`. `.apks` bundles (APK sets from APKMirror et al.) are accepted by every command — base plus splits load as one app.

## Games (`play`)

`apknative play <apk>` runs a game frame by frame: game-loop threads and
`Handler.post*` queues get bounded interpreter slices, the app's `onDraw`
is called into a recording Canvas (draw ops, not pixels), touch input can
be scripted (`--touch X,Y@FRAME`), and the final frame is rasterized to a
PNG. Pure-Java Canvas games play for real — the bundled test game
(`testdata/game/`, see `testdata/play_test.sh`) bounces a ball on a
background thread and moves it to your touch. The GUI **Play** button runs
the same loop in-window at 60fps with live mouse input.

<p align="center">
  <img src="gui-play.png" alt="Canvas test game playing in the apknative GUI" width="860">
</p>

GLSurfaceView games get their renderer pumped (`onSurfaceCreated` /
`onSurfaceChanged` / `onDrawFrame`) with clear/draw calls recorded — but
games whose simulation and rendering live in native JNI code (Unity,
Unreal, Godot, and sand:box's `renderframe()`/`emulationloop()`) cannot
draw: there is no native-code execution in this runtime. sand:box does
run its full lifecycle cleanly (8,226 steps); it just can't put particles
on screen without its `.so`.

## How it works

```
APK (ZIP)
  └── classes*.dex ──► dex.rs ──► Dalvik bytecode ──┬─► verify.rs   (static checks)
                                                    └─► runtime.rs  (interpreter + heap + shims)
                                                            │
                              ┌─────────────────────────────┼──────────────────────────┐
                              ▼                             ▼                          ▼
                       Compose node tree          WebView capture                framework shims
                       (composition runs,         (URL, UA, settings,            (java.* modelled;
                        no raster yet)             scripts, bridges)              Android answered)
                                                            │
                                                            ▼
                                                  browser.rs ──► headless Chromium (CDP)
                                                  screenshot ──► PNG pixels
```

- **`zip.rs`** — ZIP central directory; inflates entries on demand.
- **`dex.rs`** — DEX header, string/type/proto/field/method tables, class data, code items (including try/catch tables).
- **`axml.rs`** — Android binary XML, for reading `AndroidManifest.xml` (package, launcher activity incl. aliases and `enabled=false`).
- **`runtime.rs`** — the Dalvik interpreter (int/long/float/double), object heap, multidex resolution by defining class, `<clinit>` on first active use, a coroutine scheduler drain, Compose slot-table support, and built-in shims for `java.*` and the Android surface apps actually touch (`Activity` lifecycle, `AssetManager`, files, `Uri`, `Handler`, WebView setup, the Chromium support-library boundary behind androidx.webkit, `Proxy`).
- **`browser.rs`** — finds a Linux browser (explicit path → `APKNATIVE_BROWSER` → PATH → Playwright cache), then either drives Chromium over the DevTools Protocol (`addScriptToEvaluateOnNewDocument` for the app's scripts, device-metrics + UA emulation, wait-for-real-DOM, `captureScreenshot`) or falls back to Firefox's `--headless --screenshot` CLI.
- **`verify.rs`** — walks every method checking instruction widths, branch targets and register use, so decoder bugs surface up front instead of as runtime desyncs.
- **`gui.rs`** — the egui window described above.

Two details worth knowing:

- **35c calls don't name a destination register** — the result is stashed and placed by the following `move-result`. Instruction widths live in one table (`insn_width`); getting one wrong desynchronises the whole stream.
- **Type/method/field indices are DEX-local.** Objects carry their defining DEX, statics and instance fields are keyed by `class:name`, and calls are matched on full signature — that's what lets a hierarchy span `classes.dex` … `classes3.dex`.

## Commands & flags

| Command | What it does |
|---|---|
| `apknative run <app.apk\|classes.dex> [--entry Class.method] [--simulate-page]` | Run a `main(String[])` if present, else the launcher Activity's `onCreate/onStart/onResume`. `--simulate-page` additionally drives the app's `WebViewClient` (`onPageStarted`/`onPageFinished`) and drains `Handler.post` runnables, capturing injected scripts. |
| `apknative live <app.apk> [--headless] [--duration-ms N] [--eval JS]... [--width 412] [--height 915] [--browser PATH] [--url URL] [--profile DIR]` | Run the app and keep it alive: WebView apps open in a real browser window with the app's bridge dispatched into its bytecode (close the window to stop). `--headless` runs the same session scripted. |
| `apknative screenshot <app.apk> [out.png] [--width 412] [--height 915] [--wait-ms 800] [--timeout-ms 20000] [--browser PATH] [--url URL]` | Run the app, capture its WebView, render it in a headless Linux browser, write a PNG (default name: `<apk-stem>-screenshot.png`). Output size is verified against the requested dimensions. |
| `apknative gui [app.apk]` | Open the window (APK picker/list, Run, Screenshot with in-window preview). |
| `apknative manifest <app.apk>` | Decode and print `AndroidManifest.xml`, plus the resolved launcher activity. |
| `apknative info <app.apk>` | DEX statistics (strings/types/protos/fields/methods/classes). |
| `apknative classes <app.apk>` | List classes and methods in the primary DEX. |
| `apknative verify <app.apk>` | Static-check all bytecode in every DEX. |

Environment: `APKNATIVE_BROWSER` (browser path for screenshots), `APKNATIVE_MAX_STEPS` (instruction budget, default 50M), `APKNATIVE_TRACE=1` / `APKNATIVE_TRACE_METHOD=<substr>` / `APKNATIVE_TRACE_MISSING=1` / `APKNATIVE_TRACE_COMPOSABLE=1` / `APKNATIVE_TRACE_COROUTINE=1` (diagnostics).

## Status

| Area | State |
|---|---|
| ZIP/APK reader (DEFLATE, stored) | working |
| DEX parser (header, tables, class data, code items) | working |
| Binary XML / `AndroidManifest.xml` | working |
| Launcher-activity resolution (incl. aliases, `enabled=false`) | working |
| Multidex class location | working |
| Dalvik interpreter (int, long, float, double) | working |
| Activity lifecycle (`onCreate`/`onStart`/`onResume`) | working |
| Static bytecode verifier | working |
| `java.util` collections, iterators, boxing | working |
| Compose composition (slot table, CompositionLocals, snapshots) | running |
| Compose rendering (node capture → measure → layout → raster) | not started |
| WebView apps (capture → native Chromium render) | working |
| Canvas games (frame loop + recorded draw ops + touch) | working (GUI Play + CLI `play`) |
| GLSurfaceView games (renderer pumped, GL calls recorded) | lifecycle + clear/draw subset; native-rendered games can't draw yet |
| Android framework shims | partial |

A Compose app's screen composable runs to completion and emits a real node tree, but there is no measure/layout/raster yet — so Compose apps produce no pixels. WebView apps produce screenshots today (above). The long pole is the framework itself (~50,000 classes: `Activity`, `Context`, Binder IPC, `resources.arsc`, themes…); reimplementing it is a different project from reimplementing the bytecode, and apknative does the bytecode side.

## Performance

Measured on the Wynk APK (single DEX, 830 classes):

- Full Activity lifecycle: **~3–14 ms** (Wynk: 2,938 steps; sand:box/AppCompat game: 8,226 steps, clean exit)
- `run` invocation (process start included): **~10 ms**
- `screenshot` end-to-end: **~2.5 s**, dominated by the page's own network + render, not the interpreter

Hot paths (class/type/field resolution, field keys) are memoised; the interpreter is allocation-lean in steady state.

## Tests

```sh
./testdata/run_tests.sh       # compiles Java, dexes with Google's d8, diffs JVM vs apknative output (5 cases)
./testdata/run_apk_test.sh    # builds a real APK and launches its Activity end-to-end
```

Both need `javac` and a d8 jar (defaults to `~/android-tools/r8.jar`; override with `APKNATIVE_D8`). CI fetches `r8-9.4.14.jar` from Google's Maven.

## CI

`.github/workflows/build.yml` runs on every push to `main`, every pull request, and every `v*` tag:

- **build + test (Linux)** — installs the X11/Wayland libraries eframe needs, builds `--locked`, smoke-tests the CLI, runs both test suites, and uploads the release binary as an artifact.
- **screenshot proof** — downloads that binary, installs a headless Chromium, downloads the Wynk APK, runs `apknative screenshot`, verifies the PNG (signature + 412×915), and uploads it as an artifact. Advisory (`continue-on-error`) since it depends on the live site.
- **release (tags)** — packages `apknative-linux-x86_64.tar.gz` (+ SHA-256) onto the GitHub release.

## Troubleshooting

- **`screenshot` says "no browser found"** — install Chromium/Chrome/Firefox, or `python3 -m playwright install --only-shell chromium`, or set `APKNATIVE_BROWSER=/path/to/chrome`.
- **Chromium exits with shared-library errors** — install its system deps: `python3 -m playwright install-deps chromium` (or your distro's chromium package).
- **GUI won't start ("Failed to load one of xlib's shared libraries")** — you need an X11 or Wayland session; headless, use `xvfb-run` plus the X11 runtime libs (`libx11-6 libxkbcommon-x11-0 …`). The CLI works without any display.
- **An app "hangs"** — that's usually a frame/coroutine loop waiting on a clock that doesn't exist here. `APKNATIVE_MAX_STEPS` bounds execution deterministically; `APKNATIVE_TRACE=1` shows the last instructions before the spin.
- **Missing framework behaviour** — run with `APKNATIVE_TRACE_MISSING=1` to list shimmed calls that fell through to defaults.

## Project layout

```
src/
  main.rs      CLI: run / screenshot / manifest / info / classes / verify / gui
  runtime.rs   interpreter, heap, coroutine drain, Compose support, shims
  dex.rs       DEX parsing
  axml.rs      binary AndroidManifest.xml
  zip.rs       ZIP reader
  verify.rs    static bytecode checker
  browser.rs   headless-browser screenshot backend (CDP)
  gui.rs       egui window (add APKs, run, screenshot preview)
testdata/      JVM-parity fixtures + APK end-to-end test
.github/       CI: build, test, screenshot proof, tagged releases
wynk-screenshot.png   proof image (regenerate with the screenshot command)
gui-screenshot.png    GUI proof image
```

## Development

```sh
cargo build --release
./testdata/run_tests.sh        # parity suite (needs javac + d8 jar)
./testdata/run_apk_test.sh     # end-to-end Activity launch
APKNATIVE_TRACE_METHOD=f       # trace methods matching a substring, e.g. frontier hunting in one big method
```

`src/browser.rs` and `src/gui.rs` are rustfmt-clean; the older interpreter files predate strict formatting and are left as-is.

## License

[MIT](LICENSE)
