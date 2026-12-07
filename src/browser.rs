//! Render a captured WebView into real pixels with a Linux browser.
//!
//! The interpreter runs the APK's own bytecode, which for a WebView-backed
//! app ends at `loadUrl(...)` plus a handful of `evaluateJavascript` calls.
//! Pixels need an engine, and Linux already has excellent ones: this module
//! launches the system Chromium (or Firefox) headless, speaks just enough
//! CDP to it -- device metrics, the app's own user-agent, the app's own
//! injected scripts at document start, captured JS-interface stubs -- then
//! navigates, waits for the DOM to be real, and takes a PNG screenshot.
//!
//! No Android, no emulator, no QEMU: the APK's logic runs in the Dalvik
//! interpreter, and the engine it always wanted runs natively. Finding a
//! browser, in order: `--browser`/`APKNATIVE_BROWSER`, `chromium`/`chrome`/
//! `firefox` on PATH, then a Playwright-managed Chromium under
//! `~/.cache/ms-playwright` (what CI containers have).

use crate::runtime::Runtime;
use base64::Engine;
use serde_json::{json, Value as Json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

pub struct CaptureRequest {
    pub url: Option<String>,
    pub html: Option<String>,
    pub html_base_url: Option<String>,
    pub user_agent: Option<String>,
    pub width: u32,
    pub height: u32,
    /// Extra settle time after the DOM first looks ready.
    pub settle_ms: u64,
    /// Upper bound on waiting for a rendered DOM.
    pub timeout_ms: u64,
    /// Scripts the app injected, replayed at document start.
    pub scripts: Vec<String>,
    /// `window.<name>` JS interfaces the app registered.
    pub js_interfaces: Vec<String>,
    pub browser: Option<String>,
}

pub struct CaptureResult {
    pub width: u32,
    pub height: u32,
    pub title: String,
    pub browser_path: PathBuf,
    pub elapsed_ms: u128,
    pub warnings: Vec<String>,
}

fn path_has_file(dir: &Path, name: &str) -> Option<PathBuf> {
    let p = dir.join(name);
    if p.is_file() {
        Some(p)
    } else {
        None
    }
}

/// Locate a browser binary. See the module docs for the search order.
pub fn find_browser(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
        // A bare name ("chromium") resolves through PATH below.
    }
    if let Ok(env) = std::env::var("APKNATIVE_BROWSER") {
        if !env.is_empty() {
            let pb = PathBuf::from(&env);
            if pb.is_file() {
                return Some(pb);
            }
            if let Some(p) = on_path(&env) {
                return Some(p);
            }
        }
    }
    for name in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "microsoft-edge",
        "brave",
        "firefox",
    ] {
        if let Some(p) = on_path(name) {
            return Some(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let cache = PathBuf::from(home).join(".cache/ms-playwright");
        if let Ok(entries) = std::fs::read_dir(&cache) {
            let dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|d| d.path())).collect();
            // Prefer a full Chromium build over the headless shell, and
            // either over Firefox: CDP script injection needs Chromium.
            let relative = [
                "chrome-linux64/chrome",
                "chrome-linux/chrome",
                "chrome-headless-shell-linux64/chrome-headless-shell",
                "firefox/firefox",
            ];
            for rel in relative {
                let mut found: Vec<PathBuf> = dirs
                    .iter()
                    .filter_map(|e| {
                        let p = e.join(rel);
                        if p.is_file() {
                            Some(p)
                        } else {
                            None
                        }
                    })
                    .collect();
                found.sort();
                if let Some(p) = found.into_iter().next() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if let Some(p) = path_has_file(&dir, name) {
            return Some(p);
        }
    }
    None
}

fn is_firefox(browser: &Path) -> bool {
    browser
        .file_name()
        .map(|n| n.to_string_lossy().contains("firefox"))
        .unwrap_or(false)
}

/// Capture `req` to a PNG at `out`. Returns the rendered size/title.
pub fn capture(req: &CaptureRequest, out: &Path) -> Result<CaptureResult, String> {
    let start = Instant::now();
    let browser = find_browser(req.browser.as_deref()).ok_or_else(|| {
        "no browser found: install Chromium (`apt install chromium`, or \
         `python3 -m playwright install --only-shell chromium`) or set \
         APKNATIVE_BROWSER=/path/to/chrome"
            .to_string()
    })?;
    let mut warnings = Vec::new();
    let title = if is_firefox(&browser) {
        if !req.scripts.is_empty() || !req.js_interfaces.is_empty() {
            warnings.push(
                "Firefox screenshot path cannot inject the app's scripts or \
                 JS interfaces; Chromium is recommended"
                    .into(),
            );
        }
        capture_firefox(&browser, req, out)?;
        String::new()
    } else {
        capture_chromium(&browser, req, out, &mut warnings)?
    };
    if title.is_empty() && !is_firefox(&browser) {
        warnings.push("page reported an empty <title> (may still be loading)".into());
    }
    let (w, h) = png_dimensions(out)?;
    Ok(CaptureResult {
        width: w,
        height: h,
        title,
        browser_path: browser,
        elapsed_ms: start.elapsed().as_millis(),
        warnings,
    })
}

/// Read the IHDR dimensions of a PNG, verifying the signature on the way.
pub fn png_dimensions(path: &Path) -> Result<(u32, u32), String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    png_dimensions_bytes(&data)
}

pub fn png_dimensions_bytes(data: &[u8]) -> Result<(u32, u32), String> {
    const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < 24 || &data[0..8] != SIG {
        return Err("output is not a PNG".into());
    }
    let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    Ok((w, h))
}

fn capture_firefox(browser: &Path, req: &CaptureRequest, out: &Path) -> Result<(), String> {
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let target = target_url(req, out)?;
    let status = Command::new(browser)
        .arg("--headless")
        .arg(format!("--screenshot={}", out.display()))
        .arg(format!("--window-size={},{}", req.width, req.height))
        .arg(&target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("failed to launch {}: {e}", browser.display()))?;
    if !status.success() {
        return Err(format!("{} exited with {status}", browser.display()));
    }
    if !out.is_file() {
        return Err(format!("{} produced no screenshot", browser.display()));
    }
    Ok(())
}

/// The navigation target: a data URL for `loadData` apps, else the URL the
/// app itself loaded.
fn target_url(req: &CaptureRequest, out: &Path) -> Result<String, String> {
    if let Some(html) = &req.html {
        let mut page = html.clone();
        if let Some(base) = &req.html_base_url {
            if !base.is_empty() && page.contains("<head") {
                page = page.replacen(
                    "<head",
                    &format!("<head><base href=\"{}\">", base.replace('"', "%22")),
                    1,
                );
            }
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(page.as_bytes());
        return Ok(format!("data:text/html;base64,{encoded}"));
    }
    let _ = out;
    req.url.clone().ok_or_else(|| {
        "no URL captured from the app (no loadUrl call reached the shim)".to_string()
    })
}

// ---- Chromium over CDP ----------------------------------------------------

type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;

struct Cdp {
    ws: Ws,
    next_id: u64,
}

impl Cdp {
    fn call(&mut self, method: &str, params: Json) -> Result<Json, String> {
        self.next_id += 1;
        let id = self.next_id;
        let msg = json!({ "id": id, "method": method, "params": params });
        self.ws
            .send(tungstenite::Message::Text(msg.to_string().into()))
            .map_err(|e| format!("CDP send {method}: {e}"))?;
        loop {
            let frame = self
                .ws
                .read()
                .map_err(|e| format!("CDP read during {method}: {e}"))?;
            let text = match frame {
                tungstenite::Message::Text(t) => t.to_string(),
                tungstenite::Message::Close(_) => {
                    return Err(format!("browser closed the CDP socket during {method}"))
                }
                _ => continue,
            };
            let value: Json = serde_json::from_str(&text)
                .map_err(|e| format!("CDP response during {method} is not JSON: {e}"))?;
            if value.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue; // an event, not our answer
            }
            if let Some(err) = value.get("error") {
                return Err(format!("CDP {method} failed: {err}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Json::Null));
        }
    }

    fn evaluate(&mut self, expression: &str) -> Result<Json, String> {
        let r = self.call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true }),
        )?;
        if let Some(exc) = r.get("exceptionDetails") {
            return Err(format!("page evaluate failed: {exc}"));
        }
        Ok(r.get("result")
            .and_then(|v| v.get("value"))
            .cloned()
            .unwrap_or(Json::Null))
    }
}

fn http_json_list(port: u16) -> Result<Json, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|e| format!("connect 127.0.0.1:{port}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    // Host must carry the port: Chrome builds webSocketDebuggerUrl from it.
    let request =
        format!("GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    // The devtools HTTP server ignores Connection: close and keeps the
    // socket open, so read by Content-Length instead of waiting for EOF
    // (which made every probe time out).
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    let body_start;
    let content_len;
    loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&raw[..pos]).to_string();
            content_len = headers
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .ok_or_else(|| "devtools response has no Content-Length".to_string())?;
            body_start = pos + 4;
            break;
        }
        let n = stream.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("devtools endpoint closed the connection".into());
        }
        raw.extend_from_slice(&buf[..n]);
    }
    while raw.len() < body_start + content_len {
        let n = stream.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body = String::from_utf8_lossy(&raw[body_start..]);
    serde_json::from_str(&body).map_err(|e| format!("devtools /json/list is not JSON: {e}"))
}

fn capture_chromium(
    browser: &Path,
    req: &CaptureRequest,
    out: &Path,
    warnings: &mut Vec<String>,
) -> Result<String, String> {
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let unique = format!(
        "apknative-browser-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let profile = std::env::temp_dir().join(unique);
    let _ = std::fs::create_dir_all(&profile);

    let headless_shell = browser
        .file_name()
        .map(|n| n.to_string_lossy().contains("headless"))
        .unwrap_or(false);
    let mut cmd = Command::new(browser);
    cmd.arg(if headless_shell {
        "--headless"
    } else {
        "--headless=new"
    })
    .arg("--remote-debugging-port=0")
    .arg("--no-sandbox")
    .arg("--disable-gpu")
    .arg("--disable-dev-shm-usage")
    .arg("--hide-scrollbars")
    .arg("--mute-audio")
    .arg("--no-first-run")
    .arg("--no-default-browser-check")
    .arg(format!("--window-size={},{}", req.width, req.height))
    .arg("--force-device-scale-factor=1")
    .arg(format!("--user-data-dir={}", profile.display()))
    .arg("about:blank")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    let mut child: Child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch {}: {e}", browser.display()))?;

    let result = capture_chromium_inner(&mut child, req, out, warnings);
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&profile);
    result
}

/// Read the browser's stderr until it announces its DevTools websocket,
/// and return the port it is listening on.
fn wait_devtools_port(child: &mut Child) -> Result<u16, String> {
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "browser stderr was not piped".to_string())?;
    let (tx, rx) = channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut ws_url: Option<String> = None;
    let mut stderr_tail: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_secs(2))) {
            Ok(line) => {
                if let Some(pos) = line.find("DevTools listening on ") {
                    ws_url = Some(
                        line[pos + "DevTools listening on ".len()..]
                            .trim()
                            .to_string(),
                    );
                    break;
                }
                stderr_tail.push(line);
                if stderr_tail.len() > 20 {
                    stderr_tail.remove(0);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let ws_url = ws_url.ok_or_else(|| {
        format!(
            "browser never announced a DevTools endpoint; stderr tail: {}",
            stderr_tail.join(" | ")
        )
    })?;
    let after_host = ws_url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("unexpected DevTools URL: {ws_url}"))?;
    after_host
        .split('/')
        .next()
        .and_then(|h| h.rsplit(':').next())
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| format!("DevTools URL has no port: {ws_url}"))
}

/// Poll `/json/list` for the initial page target's websocket URL.
fn page_ws_url(port: u16) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if Instant::now() >= deadline {
            return Err("browser page target never appeared on /json/list".into());
        }
        if let Ok(list) = http_json_list(port) {
            if let Some(arr) = list.as_array() {
                if let Some(page) = arr
                    .iter()
                    .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
                {
                    if let Some(u) = page.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) {
                        return Ok(u.to_string());
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn capture_chromium_inner(
    child: &mut Child,
    req: &CaptureRequest,
    out: &Path,
    _warnings: &mut Vec<String>,
) -> Result<String, String> {
    let port = wait_devtools_port(child)?;
    let page_ws = page_ws_url(port)?;

    let (ws, _resp) =
        tungstenite::connect(&page_ws).map_err(|e| format!("CDP connect to {page_ws}: {e}"))?;
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = ws.get_ref() {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    }
    let mut cdp = Cdp { ws, next_id: 0 };

    cdp.call("Page.enable", json!({}))?;
    cdp.call("Runtime.enable", json!({}))?;
    let mobile = req.width < 600;
    cdp.call(
        "Emulation.setDeviceMetricsOverride",
        json!({
            "width": req.width,
            "height": req.height,
            "deviceScaleFactor": 1,
            "mobile": mobile,
            "screenWidth": req.width,
            "screenHeight": req.height,
        }),
    )?;
    if let Some(ua) = &req.user_agent {
        if !ua.is_empty() {
            cdp.call("Emulation.setUserAgentOverride", json!({ "userAgent": ua }))?;
        }
    }

    // JS-interface stubs first, then the app's own injected scripts, both at
    // document start -- exactly where addDocumentStartJavaScript puts them,
    // and where onPageStarted's evaluateJavascript was aiming.
    let stub = bridge_stub(&req.js_interfaces);
    cdp.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": stub }),
    )?;
    for script in &req.scripts {
        if script.trim().is_empty() {
            continue;
        }
        cdp.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": script }),
        )?;
    }

    let target = target_url(req, out)?;
    let nav = cdp.call("Page.navigate", json!({ "url": target }))?;
    if let Some(err) = nav.get("errorText").and_then(|v| v.as_str()) {
        if !err.is_empty() {
            return Err(format!("navigation failed: {err}"));
        }
    }

    // Poll until the DOM is real: load complete and something rendered into
    // the app root (or body). A blank screenshot is a failed run, not a
    // successful nin -- keep waiting while there is budget.
    let deadline = Instant::now() + Duration::from_millis(req.timeout_ms.max(1000));
    let mut title = String::new();
    loop {
        let state = cdp.evaluate(
            "({ready:document.readyState, \
              root:(document.getElementById('root')?document.getElementById('root').childElementCount:-1), \
              children:(document.body?document.body.childElementCount:-1), \
              title:document.title||''})",
        )?;
        if let Some(t) = state.get("title").and_then(|v| v.as_str()) {
            title = t.to_string();
        }
        let ready = state.get("ready").and_then(|v| v.as_str()) == Some("complete");
        let rendered = state.get("root").and_then(|v| v.as_i64()).unwrap_or(-1) > 0
            || state.get("children").and_then(|v| v.as_i64()).unwrap_or(-1) > 0;
        if ready && rendered {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if req.settle_ms > 0 {
        std::thread::sleep(Duration::from_millis(req.settle_ms));
    }
    if let Ok(t) = cdp.evaluate("document.title||''") {
        if let Some(s) = t.as_str() {
            title = s.to_string();
        }
    }

    let shot = cdp.call(
        "Page.captureScreenshot",
        json!({ "format": "png", "captureBeyondViewport": false }),
    )?;
    let data = shot
        .get("data")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "captureScreenshot returned no data".to_string())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("screenshot base64 decode: {e}"))?;
    let (w, h) = png_dimensions_bytes(&bytes)?;
    if w != req.width || h != req.height {
        return Err(format!(
            "screenshot is {w}x{h}, expected {}x{}",
            req.width, req.height
        ));
    }
    std::fs::write(out, &bytes).map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(title)
}

/// `window.<name>` stubs for every JS interface the app registered.
///
/// The real bridge object lives in the interpreter (its `postMessage` runs
/// app bytecode); in the browser a recording Proxy is the faithful stand-in
/// for a screenshot: the page's own calls into it become no-ops instead of
/// `undefined is not a function`, which is all rendering needs.
fn bridge_stub(interfaces: &[String]) -> String {
    let mut out = String::from("window.__apknativeBridge=[];\n");
    for name in interfaces {
        let q = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".into());
        out.push_str(&format!(
            "try{{window[{q}]=window[{q}]||new Proxy({{}},{{get:(t,p)=>{{ \
             if(p==='then'||typeof p==='symbol')return undefined; \
             return (...a)=>{{try{{window.__apknativeBridge.push([{q},a.map(x=>String(x))])}}catch(e){{}}}};}} }});}}catch(e){{}}\n",
            q = q
        ));
    }
    out
}

// ---- Live (interactive) session -------------------------------------------
//
// A live session differs from a screenshot in two ways: the browser window
// stays open for the user to drive, and the CDP binding carries page calls
// back into the interpreter, whose bridge object runs the app's own
// postMessage handling. Scripts the app then evaluates land back in the
// page. Both directions are pumped from one event loop.

pub struct LiveRequest {
    pub url: Option<String>,
    pub html: Option<String>,
    pub html_base_url: Option<String>,
    pub user_agent: Option<String>,
    pub width: u32,
    pub height: u32,
    pub scripts: Vec<String>,
    pub js_interfaces: Vec<String>,
    pub browser: Option<String>,
    /// Persistent profile (cookies/localStorage survive across launches,
    /// like the real app's WebView data dir).
    pub profile_dir: PathBuf,
    /// Headless (for testing/scripted runs). Default headed: a real window.
    pub headless: bool,
    /// How long to keep the session open when scripted; `None` = until the
    /// user closes the browser window.
    pub duration_ms: Option<u64>,
    /// JS snippets to evaluate once the page is up (demo/test scripting).
    pub evals: Vec<String>,
    pub timeout_ms: u64,
}

/// Document-start stub for live mode: every `window.<iface>.<method>(...)`
/// becomes a binding call carrying `{iface, method, args}` as JSON. Calls
/// made before the binding exists queue and flush after load.
fn live_bridge_stub(interfaces: &[String]) -> String {
    let mut out = String::from(
        "window.__apknativeBridgeQueue=[];\n\
         window.__apknativeSend=(s)=>{try{if(window.__apknativeBridge){window.__apknativeBridge(s);}else{window.__apknativeBridgeQueue.push(s);}}catch(e){}};\n\
         window.__apknativeFlush=()=>{try{while(window.__apknativeBridgeQueue.length&&window.__apknativeBridge){window.__apknativeBridge(window.__apknativeBridgeQueue.shift());}}catch(e){}};\n",
    );
    for name in interfaces {
        let q = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".into());
        out.push_str(&format!(
            "try{{window[{q}]=window[{q}]||new Proxy({{}},{{get:(t,p)=>{{ \
             if(p==='then'||typeof p==='symbol')return undefined; \
             return (...a)=>{{try{{window.__apknativeSend(JSON.stringify({{iface:{q},method:String(p),args:a.map(x=>typeof x==='string'?x:JSON.stringify(x))}}));}}catch(e){{}}}};}} }});}}catch(e){{}}\n",
            q = q
        ));
    }
    out
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

/// CDP client that also collects `Runtime.bindingCalled` events instead of
/// discarding them (the plain `Cdp` above drops everything but responses).
struct LiveCdp {
    ws: Ws,
    next_id: u64,
    bindings: VecDeque<String>,
}

impl LiveCdp {
    fn send(&mut self, method: &str, params: Json) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let msg = json!({ "id": id, "method": method, "params": params });
        let _ = self
            .ws
            .send(tungstenite::Message::Text(msg.to_string().into()));
        id
    }

    /// Read one frame. `Ok(None)` means "nothing arrived within the socket
    /// timeout" (or a non-text frame); binding calls are queued.
    fn pump_read(&mut self) -> Result<Option<Json>, String> {
        match self.ws.read() {
            Ok(tungstenite::Message::Text(t)) => {
                let value: Json =
                    serde_json::from_str(&t).map_err(|e| format!("CDP frame is not JSON: {e}"))?;
                if value.get("method").and_then(|v| v.as_str()) == Some("Runtime.bindingCalled") {
                    if let Some(payload) = value.pointer("/params/payload").and_then(|v| v.as_str())
                    {
                        self.bindings.push_back(payload.to_string());
                    }
                    return Ok(None);
                }
                Ok(Some(value))
            }
            Ok(tungstenite::Message::Close(_)) => Err("browser closed the CDP socket".into()),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(ref e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(format!("CDP read: {e}")),
        }
    }

    fn call(&mut self, method: &str, params: Json) -> Result<Json, String> {
        let id = self.send(method, params);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match self.pump_read()? {
                Some(value) => {
                    if value.get("id").and_then(|v| v.as_u64()) != Some(id) {
                        continue;
                    }
                    if let Some(err) = value.get("error") {
                        return Err(format!("CDP {method} failed: {err}"));
                    }
                    return Ok(value.get("result").cloned().unwrap_or(Json::Null));
                }
                None => {
                    if Instant::now() >= deadline {
                        return Err(format!("CDP {method} timed out"));
                    }
                }
            }
        }
    }

    fn evaluate(&mut self, expression: &str) -> Result<Json, String> {
        let r = self.call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true }),
        )?;
        Ok(r.get("result")
            .and_then(|v| v.get("value"))
            .cloned()
            .unwrap_or(Json::Null))
    }

    /// Read frames for a while, queueing binding calls, until `dur` passes
    /// or the socket closes (reported as `Err`).
    fn pump_for(&mut self, dur: Duration) -> Result<(), String> {
        let deadline = Instant::now() + dur;
        while Instant::now() < deadline {
            self.pump_read()?;
        }
        Ok(())
    }
}

/// Forward queued binding calls into the interpreter, then forward any
/// scripts the app evaluated in response back into the page. Bounded so a
/// chatty page cannot spin the loop forever in one pass.
fn drain_live_bindings(
    cdp: &mut LiveCdp,
    rt: &mut Runtime,
    forwarded_evals: &mut usize,
) -> Result<(), String> {
    let mut steps = 0usize;
    while let Some(payload) = cdp.bindings.pop_front() {
        steps += 1;
        if steps > 200 {
            break;
        }
        let parsed: Json = serde_json::from_str(&payload).unwrap_or(Json::Null);
        let iface = parsed
            .get("iface")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let method = parsed
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("postMessage")
            .to_string();
        let args: Vec<String> = parsed
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .map(|v| match v.as_str() {
                        Some(s) => s.to_string(),
                        None => v.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        println!(
            "apknative-live: [bridge] {iface}.{method} <- {}",
            truncate(&args.join(" "), 240)
        );
        let handled = rt.dispatch_js_bridge(&iface, &method, &args);
        println!(
            "apknative-live: [bridge] -> app {}",
            if handled {
                "handled"
            } else {
                "NOT handled (logged above)"
            }
        );
        // Scripts the app evaluated while handling (inset adjustments,
        // media commands) go straight back into the page.
        if let Some((_, state)) = rt.primary_webview() {
            if state.evaluated_scripts.len() > *forwarded_evals {
                let fresh: Vec<String> = state.evaluated_scripts[*forwarded_evals..].to_vec();
                *forwarded_evals = state.evaluated_scripts.len();
                for script in fresh {
                    println!("apknative-live: [evaluate] {}", truncate(&script, 160));
                    let _ = cdp.evaluate(&script);
                }
            }
        }
    }
    Ok(())
}

/// Launch `req`'s app in a real browser window and pump bridge traffic
/// between the page and the interpreter until the window closes (or the
/// scripted duration/evals finish). Returns the page title at exit.
pub fn live(req: &LiveRequest, rt: &mut Runtime) -> Result<String, String> {
    let browser = find_browser(req.browser.as_deref()).ok_or_else(|| {
        "no browser found: install Chromium (`apt install chromium`, or \
         `python3 -m playwright install --only-shell chromium`) or set \
         APKNATIVE_BROWSER=/path/to/chrome"
            .to_string()
    })?;
    if is_firefox(&browser) {
        return Err(
            "live mode needs Chromium (CDP bridge); Firefox only supports one-shot screenshots"
                .into(),
        );
    }
    let headless_shell = browser
        .file_name()
        .map(|n| n.to_string_lossy().contains("headless"))
        .unwrap_or(false);
    if !req.headless && headless_shell {
        eprintln!(
            "apknative-live: warning: {} is a headless-only shell; the session will run without a visible window",
            browser.display()
        );
    }
    let _ = std::fs::create_dir_all(&req.profile_dir);
    let mut cmd = Command::new(&browser);
    if req.headless {
        cmd.arg(if headless_shell {
            "--headless"
        } else {
            "--headless=new"
        });
    }
    cmd.arg("--remote-debugging-port=0")
        .arg("--no-sandbox")
        .arg("--disable-gpu")
        .arg("--disable-dev-shm-usage")
        .arg("--hide-scrollbars")
        .arg("--mute-audio")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-infobars")
        .arg(format!("--window-size={},{}", req.width, req.height))
        .arg(format!("--user-data-dir={}", req.profile_dir.display()))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child: Child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch {}: {e}", browser.display()))?;
    let result = live_inner(&mut child, req, rt);
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn live_inner(child: &mut Child, req: &LiveRequest, rt: &mut Runtime) -> Result<String, String> {
    let port = wait_devtools_port(child)?;
    let page_ws = page_ws_url(port)?;
    let (ws, _resp) =
        tungstenite::connect(&page_ws).map_err(|e| format!("CDP connect to {page_ws}: {e}"))?;
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = ws.get_ref() {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    }
    let mut cdp = LiveCdp {
        ws,
        next_id: 0,
        bindings: VecDeque::new(),
    };
    cdp.call("Page.enable", json!({}))?;
    cdp.call("Runtime.enable", json!({}))?;
    // The binding must exist before any document-start script runs.
    cdp.call("Runtime.addBinding", json!({ "name": "__apknativeBridge" }))?;
    if req.headless {
        // Scripted/demo runs keep the phone viewport; a headed window uses
        // its real size (the launch --window-size already sized it).
        cdp.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": req.width,
                "height": req.height,
                "deviceScaleFactor": 1,
                "mobile": req.width < 600,
                "screenWidth": req.width,
                "screenHeight": req.height,
            }),
        )?;
    }
    if let Some(ua) = &req.user_agent {
        if !ua.is_empty() {
            cdp.call("Emulation.setUserAgentOverride", json!({ "userAgent": ua }))?;
        }
    }
    cdp.call(
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": live_bridge_stub(&req.js_interfaces) }),
    )?;
    for script in &req.scripts {
        if !script.trim().is_empty() {
            cdp.call(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": script }),
            )?;
        }
    }
    // Reuse the screenshot target logic (url or loadData HTML).
    let fake_out = Path::new("live");
    let target = target_url(
        &CaptureRequest {
            url: req.url.clone(),
            html: req.html.clone(),
            html_base_url: req.html_base_url.clone(),
            user_agent: None,
            width: req.width,
            height: req.height,
            settle_ms: 0,
            timeout_ms: 0,
            scripts: vec![],
            js_interfaces: vec![],
            browser: None,
        },
        fake_out,
    )?;
    let nav = cdp.call("Page.navigate", json!({ "url": target }))?;
    if let Some(err) = nav.get("errorText").and_then(|v| v.as_str()) {
        if !err.is_empty() {
            return Err(format!("navigation failed: {err}"));
        }
    }
    println!("apknative-live: page loading…");

    // Wait for a real DOM (same readiness test as the screenshot path).
    let mut forwarded_evals = rt
        .primary_webview()
        .map(|(_, s)| s.evaluated_scripts.len())
        .unwrap_or(0);
    let deadline = Instant::now() + Duration::from_millis(req.timeout_ms.max(1000));
    let mut title = String::new();
    loop {
        let state = cdp.evaluate(
            "({ready:document.readyState, \
              root:(document.getElementById('root')?document.getElementById('root').childElementCount:-1), \
              children:(document.body?document.body.childElementCount:-1), \
              title:document.title||''})",
        )?;
        if let Some(t) = state.get("title").and_then(|v| v.as_str()) {
            title = t.to_string();
        }
        let ready = state.get("ready").and_then(|v| v.as_str()) == Some("complete");
        let rendered = state.get("root").and_then(|v| v.as_i64()).unwrap_or(-1) > 0
            || state.get("children").and_then(|v| v.as_i64()).unwrap_or(-1) > 0;
        drain_live_bindings(&mut cdp, rt, &mut forwarded_evals)?;
        if ready && rendered {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        let _ = cdp.pump_for(Duration::from_millis(200));
    }
    // Flush anything the page queued before the binding existed.
    let _ = cdp.evaluate("window.__apknativeFlush&&window.__apknativeFlush()");
    drain_live_bindings(&mut cdp, rt, &mut forwarded_evals)?;
    println!("apknative-live: ready — title: {title}");

    // Scripted evals (demos/tests), then idle pumping until close/duration.
    for js in &req.evals {
        let value = cdp.evaluate(js);
        match &value {
            Ok(v) => println!("apknative-live: eval => {}", truncate(&v.to_string(), 300)),
            Err(e) => println!("apknative-live: eval failed: {e}"),
        }
        drain_live_bindings(&mut cdp, rt, &mut forwarded_evals)?;
        let _ = cdp.pump_for(Duration::from_millis(350));
        drain_live_bindings(&mut cdp, rt, &mut forwarded_evals)?;
    }

    let end = req
        .duration_ms
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            println!("apknative-live: browser window closed");
            break;
        }
        if let Some(end) = end {
            if Instant::now() >= end {
                println!("apknative-live: session duration reached");
                break;
            }
        }
        match cdp.pump_for(Duration::from_millis(200)) {
            Ok(()) => {}
            Err(e) => {
                println!("apknative-live: browser connection ended ({e})");
                break;
            }
        }
        if let Err(e) = drain_live_bindings(&mut cdp, rt, &mut forwarded_evals) {
            println!("apknative-live: bridge pump ended ({e})");
            break;
        }
    }
    if let Ok(t) = cdp.evaluate("document.title||''") {
        if let Some(s) = t.as_str() {
            if !s.is_empty() {
                title = s.to_string();
            }
        }
    }
    Ok(title)
}
