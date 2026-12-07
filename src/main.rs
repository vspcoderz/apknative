mod axml;
mod browser;
mod dex;
mod gui;
mod render;
mod runtime;
mod verify;
mod zip;

use dex::Dex;
use runtime::Runtime;
use std::env;
use std::fs;
use std::process::ExitCode;

const USAGE: &str = "\
apknative — run Android apps without an emulator

USAGE:
  apknative                                open the window (GUI)
  apknative <app.apk>                      open the window with this APK selected
  apknative gui [app.apk]                  open a window to add and run APKs
  apknative run <file.apk|classes.dex> [--entry <Class.method>] [--simulate-page]
  apknative play <file.apk> [--frames 30] [--width 412] [--height 915]
                      [--touch X,Y@FRAME]... [--out out.png] [--budget N]
  apknative live <file.apk> [--headless] [--duration-ms N] [--eval JS]...
                      [--width 412] [--height 915] [--browser <path>] [--url <url>]
  apknative screenshot <file.apk> [out.png] [--width 412] [--height 915]
                      [--wait-ms 800] [--timeout-ms 20000] [--browser <path>]
                      [--url <url>]
  apknative manifest <file.apk>            show AndroidManifest.xml
  apknative info <file.apk>
  apknative classes <file.apk>

NOTES:
  `run` executes a static main(String[]) if the DEX has one. Real APKs don't,
  so it falls back to the launcher Activity named in AndroidManifest.xml and
  invokes its onCreate(Bundle). `--simulate-page` additionally drives the
  app's WebViewClient (onPageStarted/onPageFinished) and drains Handler posts,
  capturing the scripts it injects.

  `screenshot` runs the launcher Activity, captures what its WebView loaded
  (URL, user-agent, injected scripts, JS interfaces), then replays that into
  a headless Linux Chromium -- found on PATH or set with APKNATIVE_BROWSER --
  and writes a PNG. No emulator involved.

  `live` is the interactive version: it opens a real browser window on the
  app's page and keeps the APK running -- every call the page makes into the
  app's JS bridge (window.WynkAndroid.postMessage(...)) is dispatched into
  the app's own bytecode, and scripts the app evaluates go back into the
  page. Close the window to end it. --headless (with --duration-ms and
  --eval) runs the same session scripted, for tests. Any APK works: WebView
  apps get the live page, and every app gets its Activity lifecycle, logs,
  toasts and prefs run by the interpreter.

  `play` runs a game/view app frame by frame (game-loop threads get
  interpreter slices, Handler posts drain, the app's onDraw is called into
  a recording Canvas) and rasterizes the last frame to a PNG. Pure-Java
  Canvas games play for real, touch included; GLSurfaceView games get
  their renderer pumped (recorded clears/draws model what we can); games
  whose rendering lives in native code can't draw yet.

  An .apks bundle (APK set) is accepted by every command: its base plus every
  split APK's DEX files are loaded as one app.
";

fn main() -> ExitCode {
    let argv: Vec<String> = env::args().collect();
    // No arguments (or a bare APK path) opens the GUI — it's the primary
    // interface; the CLI subcommands below remain for scripting.
    let gui_initial = if argv.len() == 1 {
        Some(None)
    } else if argv.len() == 2 && argv[1] == "gui" {
        Some(None)
    } else if argv.len() == 3 && argv[1] == "gui" {
        Some(argv.get(2).map(std::path::PathBuf::from))
    } else if argv.len() == 2
        && (argv[1].ends_with(".apk") || argv[1].ends_with(".apks") || argv[1].ends_with(".dex"))
    {
        Some(argv.get(1).map(std::path::PathBuf::from))
    } else {
        None
    };
    if let Some(initial) = gui_initial {
        return match gui::run_gui(initial) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e} (no display? the CLI works headless: try `run`, `live` or `screenshot`)");
                print!("{USAGE}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.len() == 2 && matches!(argv[1].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if argv.len() < 3 {
        print!("{USAGE}");
        return ExitCode::from(2);
    }
    let result = match argv[1].as_str() {
        "run" => cmd_run(&argv[2], &argv[3..]),
        "live" => cmd_live(&argv[2], &argv[3..]),
        "play" => cmd_play(&argv[2], &argv[3..]),
        "screenshot" => cmd_screenshot(&argv[2], &argv[3..]),
        "manifest" => cmd_manifest(&argv[2]),
        "info" => cmd_info(&argv[2]),
        "verify" => cmd_verify(&argv[2]),
        "classes" => cmd_classes(&argv[2]),
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        other => Err(format!("unknown command `{other}`\n\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Open the target as either a raw DEX or an APK archive.
enum Source {
    Dex(Vec<u8>),
    Apk(zip::Zip),
    /// An `.apks` bundle: the base APK first, then its splits in load order.
    Apks(Vec<zip::Zip>),
}

impl Source {
    /// The APK whose manifest is the app's manifest (base first).
    fn base_apk(&self) -> Option<&zip::Zip> {
        match self {
            Source::Apk(z) => Some(z),
            Source::Apks(zs) => zs.first(),
            Source::Dex(_) => None,
        }
    }
    /// Every APK in the source, base first.
    fn apks(&self) -> Vec<&zip::Zip> {
        match self {
            Source::Apk(z) => vec![z],
            Source::Apks(zs) => zs.iter().collect(),
            Source::Dex(_) => Vec::new(),
        }
    }
}

fn open(path: &str) -> Result<Source, String> {
    let data = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    if data.len() >= 4 && &data[0..4] == b"dex\n" {
        return Ok(Source::Dex(data));
    }
    let z = zip::Zip::open(data).map_err(|e| format!("{path}: {e}"))?;
    // An .apks bundle is a ZIP of APKs (base + splits): load every contained
    // APK as one app, base first, so multidex and split-provided classes all
    // resolve. Detected by content (nested *.apk entries, no classes.dex at
    // the top level) as well as by the .apks extension.
    let names = z.names()?;
    let nested_apks: Vec<String> = names
        .iter()
        .filter(|n| n.ends_with(".apk"))
        .cloned()
        .collect();
    let has_top_dex = names
        .iter()
        .any(|n| n.starts_with("classes") && n.ends_with(".dex"));
    if !nested_apks.is_empty() && !has_top_dex {
        // Base first (`base.apk`, `*-master.apk`, or the unsuffixed APK),
        // splits after it in name order.
        let base_key = |n: &String| -> (u8, String) {
            let lower = n.to_lowercase();
            let rank = if lower.contains("base.apk") || lower.contains("/base") {
                0
            } else if lower.contains("master") {
                1
            } else if !lower.contains("config.") && !lower.contains("split") {
                2
            } else {
                3
            };
            (rank, n.clone())
        };
        let mut ordered = nested_apks.clone();
        ordered.sort_by_key(base_key);
        let mut zips = Vec::new();
        for n in ordered {
            let bytes = z.read(&n)?;
            match zip::Zip::open(bytes) {
                Ok(inner) => zips.push(inner),
                Err(e) => eprintln!("apknative: skipping {n} in the APK set: {e}"),
            }
        }
        if zips.is_empty() {
            return Err(format!("{path}: APK set contains no readable APK"));
        }
        return Ok(Source::Apks(zips));
    }
    Ok(Source::Apk(z))
}

/// Pull the primary DEX out of a source.
fn primary_dex(src: &Source) -> Result<Vec<u8>, String> {
    Ok(all_dexes(src)?.remove(0).1)
}

/// Every DEX blob in the source, in load order. Real apps are usually multidex,
/// so a class we care about may not be in `classes.dex`.
fn all_dexes(src: &Source) -> Result<Vec<(String, Vec<u8>)>, String> {
    match src {
        Source::Dex(d) => Ok(vec![("<input>".to_string(), d.clone())]),
        Source::Apk(z) => {
            let names = z.names()?;
            let mut v = Vec::new();
            for n in names
                .iter()
                .filter(|n| n.starts_with("classes") && n.ends_with(".dex"))
            {
                v.push((n.clone(), z.read(n)?));
            }
            if v.is_empty() {
                return Err("archive contains no classes.dex".into());
            }
            Ok(v)
        }
        Source::Apks(zips) => {
            let mut v = Vec::new();
            for (i, z) in zips.iter().enumerate() {
                let mut dexes: Vec<String> = z
                    .names()?
                    .into_iter()
                    .filter(|n| n.starts_with("classes") && n.ends_with(".dex"))
                    .collect();
                dexes.sort();
                for n in dexes {
                    v.push((format!("apk{i}/{n}"), z.read(&n)?));
                }
            }
            if v.is_empty() {
                return Err("APK set contains no classes.dex".into());
            }
            Ok(v)
        }
    }
}

/// Open a target and build its runtime: parse every DEX, hand over the
/// APK's assets, a private data directory, and the manifest package name.
fn load_runtime(path: &str) -> Result<(Runtime, Source), String> {
    let src = open(path)?;
    let raw_dexes = all_dexes(&src)?;
    let parsed: Vec<Dex> = raw_dexes
        .iter()
        .map(|(_, raw)| Dex::parse(raw.clone()))
        .collect::<Result<_, _>>()?;
    let mut rt = Runtime::new(parsed);
    if !matches!(src, Source::Dex(_)) {
        let mut assets = std::collections::HashMap::new();
        // Base APK first; a split's asset only wins if the base lacks it.
        for z in src.apks() {
            for name in z.names()? {
                if let Some(rel) = name.strip_prefix("assets/") {
                    assets.entry(rel.to_string()).or_insert(z.read(&name)?);
                }
            }
        }
        rt.set_assets(assets);
        let stem = std::path::Path::new(path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "app".into());
        rt.set_data_dir(std::env::temp_dir().join("apknative-data").join(stem));
        let manifest = src
            .base_apk()
            .map(|z| z.read("AndroidManifest.xml"))
            .unwrap_or(Err("no manifest".into()));
        if let Ok(manifest) = manifest {
            if let Ok(root) = axml::parse(&manifest) {
                // The document root wraps <manifest>, which carries package=.
                let pkg = root
                    .children
                    .iter()
                    .find(|c| c.name == "manifest")
                    .and_then(|m| m.attr("package"));
                if let Some(pkg) = pkg {
                    rt.set_package_name(pkg.to_string());
                }
            }
        }
    }
    Ok((rt, src))
}

fn launcher_activity_of(src: &Source) -> Result<String, String> {
    let manifest = match src.base_apk() {
        Some(z) => z.read("AndroidManifest.xml")?,
        None => return Err("no `main(String[])` in this DEX".into()),
    };
    let root = axml::parse(&manifest)?;
    axml::launcher_activity(&root)
        .ok_or_else(|| "no launcher activity in AndroidManifest.xml".to_string())
}

fn cmd_run(path: &str, rest: &[String]) -> Result<(), String> {
    let mut entry: Option<String> = None;
    let mut simulate_page = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--entry" => {
                entry = rest.get(i + 1).cloned();
                i += 2;
            }
            "--simulate-page" => {
                simulate_page = true;
                i += 1;
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
    }

    let (mut rt, src) = load_runtime(path)?;
    let n = rt.dexes.len();

    if let Some(spec) = entry {
        let (cls, meth) = spec
            .rsplit_once('.')
            .ok_or("--entry expects <Class.method>")?;
        let target =
            find_entry(&rt, cls, meth).ok_or(format!("no static method `{spec}` in DEX"))?;
        return rt.run_entry(target);
    }

    // A plain `main(String[])` wins if any DEX has one.
    if rt.find_main().is_some() {
        return rt.run_main();
    }

    // Otherwise this is a real Android app: start its launcher Activity.
    let activity = launcher_activity_of(&src)?;

    println!("no main(); launching Activity: {activity}");
    if !rt.has_class(&activity) {
        return Err(format!(
            "class {activity} not found in any of the {n} DEX files"
        ));
    }
    if n > 1 {
        println!("({n} DEX files loaded)");
    }
    let t0 = std::time::Instant::now();
    rt.run_activity(&activity)?;
    if simulate_page && !rt.webviews.is_empty() {
        let injected = rt.simulate_webview_page_load();
        println!(
            "apknative: simulated page load (+{injected} injected script(s) captured)"
        );
    }
    println!(
        "apknative: lifecycle finished in {:?} ({} steps)",
        t0.elapsed(),
        rt.steps_executed()
    );
    for line in rt.webview_summary() {
        println!("apknative: {line}");
    }
    if !rt.webviews.is_empty() {
        println!(
            "apknative: `run` executes the lifecycle once and exits by design.\n\
             apknative: to keep this app running and use it, run:  ./apknative live {path}\n\
             apknative: or open the window with:  ./apknative gui {path}"
        );
    }
    Ok(())
}

/// `live`: run the app and keep it running against a real browser window,
/// dispatching page -> bridge calls into the app's bytecode and app ->
/// page script evaluations back out. Any APK works: apps with a WebView get
/// the live page; every app gets its Activity lifecycle (already run above)
/// and logs.
fn cmd_live(path: &str, rest: &[String]) -> Result<(), String> {
    let mut headless = false;
    let mut duration_ms: Option<u64> = None;
    let mut evals: Vec<String> = Vec::new();
    let mut width: u32 = 412;
    let mut height: u32 = 915;
    let mut browser_path: Option<String> = None;
    let mut url_override: Option<String> = None;
    let mut profile: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let flag = rest[i].as_str();
        let take = |i: &mut usize| -> Result<String, String> {
            let v = rest
                .get(*i + 1)
                .cloned()
                .ok_or_else(|| format!("missing value for `{flag}`"))?;
            *i += 2;
            Ok(v)
        };
        match flag {
            "--headless" => {
                headless = true;
                i += 1;
            }
            "--duration-ms" => {
                duration_ms = Some(take(&mut i)?.parse().map_err(|_| "--duration-ms expects a number")?)
            }
            "--eval" => evals.push(take(&mut i)?),
            "--width" => width = take(&mut i)?.parse().map_err(|_| "--width expects a number")?,
            "--height" => {
                height = take(&mut i)?.parse().map_err(|_| "--height expects a number")?
            }
            "--browser" => browser_path = Some(take(&mut i)?),
            "--url" => url_override = Some(take(&mut i)?),
            "--profile" => profile = Some(take(&mut i)?),
            other => return Err(format!("unknown flag `{other}`")),
        }
    }

    let (mut rt, src) = load_runtime(path)?;
    let activity = launcher_activity_of(&src)?;
    println!("no main(); launching Activity: {activity}");
    let t0 = std::time::Instant::now();
    rt.run_activity(&activity)?;
    let injected = rt.simulate_webview_page_load();
    println!(
        "apknative: lifecycle + page simulation in {:?} ({} steps, +{injected} injected script(s))",
        t0.elapsed(),
        rt.steps_executed()
    );

    let Some((_, state)) = rt.primary_webview() else {
        // No WebView: the app is a plain/Compose Activity. Its lifecycle has
        // already run; drain anything it posted and report honestly.
        rt.drain_posted_runnables();
        println!("apknative-live: this APK has no WebView, so there is no page to open.");
        println!("apknative-live: its Activity ran in the interpreter; output above.");
        for line in rt.webview_summary() {
            println!("apknative: {line}");
        }
        return Ok(());
    };

    let mut scripts: Vec<String> = Vec::new();
    for s in state
        .document_start_scripts
        .iter()
        .chain(rt.document_start_scripts.iter())
        .chain(state.evaluated_scripts.iter())
    {
        if !scripts.contains(s) {
            scripts.push(s.clone());
        }
    }
    let mut interfaces: Vec<String> = Vec::new();
    for name in state
        .js_interfaces
        .iter()
        .chain(rt.web_message_listeners.iter())
    {
        if !interfaces.contains(name) {
            interfaces.push(name.clone());
        }
    }
    println!(
        "apknative-live: page {} | interfaces {:?} | {} injected script(s)",
        url_override
            .as_deref()
            .or(state.url.as_deref())
            .unwrap_or("<data>"),
        interfaces,
        scripts.len()
    );

    let stem = std::path::Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".into());
    let profile_dir = profile
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("apknative-live").join(&stem));
    if headless && duration_ms.is_none() {
        duration_ms = Some(3000);
    }
    let req = browser::LiveRequest {
        url: url_override.or_else(|| state.url.clone()),
        html: state.html.clone(),
        html_base_url: state.html_base_url.clone(),
        user_agent: state.user_agent.clone(),
        width,
        height,
        scripts,
        js_interfaces: interfaces,
        browser: browser_path,
        profile_dir,
        headless,
        duration_ms,
        evals,
        timeout_ms: 20_000,
    };
    let title = browser::live(&req, &mut rt)?;
    println!("apknative-live: session ended (title: {title})");
    Ok(())
}

/// First app class defining onCreate (for bare DEX inputs with no manifest).
fn find_activity_class(rt: &Runtime) -> Option<String> {
    for dex in &rt.dexes {
        for cd in &dex.classes {
            let name = dex.class_name(cd.class_idx);
            if name.starts_with("android/")
                || name.starts_with("androidx/")
                || name.starts_with("java/")
                || name.starts_with("kotlin/")
            {
                continue;
            }
            if let Ok(data) = dex.class_data(cd.class_data_off) {
                let has_oncreate = data
                    .direct_methods
                    .iter()
                    .chain(data.virtual_methods.iter())
                    .any(|em| {
                        dex.string(dex.methods[em.method_idx as usize].name) == "onCreate"
                    });
                if has_oncreate {
                    return Some(name.replace('/', "."));
                }
            }
        }
    }
    None
}

/// `play`: pump the app's frame loop (thread/Handler slices + onDraw into
/// a recording Canvas, GL renderer callbacks for GLSurfaceView apps) and
/// rasterize the final frame to a PNG.
fn cmd_play(path: &str, rest: &[String]) -> Result<(), String> {
    let mut frames: u32 = 30;
    let mut width: i32 = 412;
    let mut height: i32 = 915;
    let mut budget: u64 = 150_000;
    let mut out: Option<String> = None;
    let mut touches: Vec<(u32, f32, f32, i32)> = Vec::new(); // (frame, x, y, action)
    let mut entry: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let flag = rest[i].as_str();
        let take = |i: &mut usize| -> Result<String, String> {
            let v = rest
                .get(*i + 1)
                .cloned()
                .ok_or_else(|| format!("missing value for `{flag}`"))?;
            *i += 2;
            Ok(v)
        };
        match flag {
            "--frames" => frames = take(&mut i)?.parse().map_err(|_| "--frames expects a number")?,
            "--width" => width = take(&mut i)?.parse().map_err(|_| "--width expects a number")?,
            "--height" => height = take(&mut i)?.parse().map_err(|_| "--height expects a number")?,
            "--budget" => budget = take(&mut i)?.parse().map_err(|_| "--budget expects a number")?,
            "--out" | "-o" => out = Some(take(&mut i)?),
            "--entry" => entry = Some(take(&mut i)?),
            "--touch" => {
                let spec = take(&mut i)?;
                // X,Y[@FRAME[:ACTION]] — action 0=down 1=up 2=move
                let (main, frame_no, action) = match spec.split_once('@') {
                    Some((m, f)) => {
                        let mut it = f.split(':');
                        let fr: u32 = it.next().unwrap_or("0").parse().unwrap_or(0);
                        let ac: i32 = it.next().unwrap_or("0").parse().unwrap_or(0);
                        (m.to_string(), fr, ac)
                    }
                    None => (spec.clone(), 0, 0),
                };
                let mut xy = main.split(',');
                let x: f32 = xy.next().unwrap_or("0").parse().map_err(|_| "--touch expects X,Y[@FRAME]")?;
                let y: f32 = xy.next().unwrap_or("0").parse().map_err(|_| "--touch expects X,Y[@FRAME]")?;
                touches.push((frame_no, x, y, action));
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
    }

    let (mut rt, src) = load_runtime(path)?;
    let activity = entry
        .filter(|e| !e.is_empty())
        .or_else(|| launcher_activity_of(&src).ok())
        .or_else(|| find_activity_class(&rt))
        .ok_or("no launcher activity, --entry, or onCreate class found")?;
    println!("no main(); launching Activity: {activity}");
    let t0 = std::time::Instant::now();
    rt.run_activity(&activity)?;
    let Some(view) = rt.playable_view() else {
        return Err(
            "no playable view found: this app has no Canvas custom view to draw              (GL/native-rendered games run their lifecycle but cannot draw yet)"
                .into(),
        );
    };
    let view_name = rt
        .obj(view)
        .map(|o| rt.dexes[o.dex].class_name(o.class_idx).to_string())
        .unwrap_or_default();
    println!("apknative-play: drawing {view_name} at {width}x{height}");
    let mut ops: Vec<runtime::DrawOp> = Vec::new();
    for f in 0..frames {
        for &(tf, x, y, action) in &touches {
            if tf == f {
                rt.dispatch_touch(x, y, action);
            }
        }
        ops = rt.frame(width, height, budget);
        if f % 10 == 0 || f + 1 == frames {
            println!("apknative-play: frame {f}: {} draw op(s)", ops.len());
        }
    }
    let bg = ops.iter().find_map(|op| match op {
        runtime::DrawOp::Color(c) => Some((*c >> 16) as u8),
        _ => None,
    });
    let bg = match ops.first() {
        Some(runtime::DrawOp::Color(c)) => (((*c >> 16) & 0xff) as u8, ((*c >> 8) & 0xff) as u8, (*c & 0xff) as u8),
        _ => {
            let _ = bg;
            (18, 18, 18)
        }
    };
    if ops.is_empty() {
        println!("apknative-play: no draw operations recorded \u{2014} this app renders in native code, which cannot draw here yet");
    }
    let img = render::render_ops(&ops, width.max(1) as u32, height.max(1) as u32, bg);
    let stem = std::path::Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".into());
    let out_path = std::path::PathBuf::from(out.unwrap_or_else(|| format!("{stem}-play.png")));
    img.save(&out_path)
        .map_err(|e| format!("{}: {e}", out_path.display()))?;
    println!(
        "apknative-play: saved {} ({}x{}, {} ops, {:?}, {} steps)",
        out_path.display(),
        width,
        height,
        ops.len(),
        t0.elapsed(),
        rt.steps_executed()
    );
    Ok(())
}

fn cmd_screenshot(path: &str, rest: &[String]) -> Result<(), String> {
    let mut out: Option<String> = None;
    let mut width: u32 = 412;
    let mut height: u32 = 915;
    let mut settle_ms: u64 = 800;
    let mut timeout_ms: u64 = 20_000;
    let mut browser_path: Option<String> = None;
    let mut url_override: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let flag = rest[i].as_str();
        let take = |i: &mut usize| -> Result<String, String> {
            let v = rest
                .get(*i + 1)
                .cloned()
                .ok_or_else(|| format!("missing value for `{flag}`"))?;
            *i += 2;
            Ok(v)
        };
        match flag {
            "--out" | "-o" => out = Some(take(&mut i)?),
            "--width" => width = take(&mut i)?.parse().map_err(|_| "--width expects a number")?,
            "--height" => {
                height = take(&mut i)?.parse().map_err(|_| "--height expects a number")?
            }
            "--wait-ms" | "--settle-ms" => {
                settle_ms = take(&mut i)?.parse().map_err(|_| "--wait-ms expects a number")?
            }
            "--timeout-ms" => {
                timeout_ms = take(&mut i)?.parse().map_err(|_| "--timeout-ms expects a number")?
            }
            "--browser" => browser_path = Some(take(&mut i)?),
            "--url" => url_override = Some(take(&mut i)?),
            other if out.is_none() && !other.starts_with('-') => {
                out = Some(other.to_string());
                i += 1;
            }
            other => return Err(format!("unknown flag `{other}`")),
        }
    }

    let (mut rt, src) = load_runtime(path)?;
    let activity = launcher_activity_of(&src)?;
    println!("no main(); launching Activity: {activity}");
    let t0 = std::time::Instant::now();
    rt.run_activity(&activity)?;
    let injected = rt.simulate_webview_page_load();
    println!(
        "apknative: lifecycle + page simulation in {:?} ({} steps, +{injected} injected script(s))",
        t0.elapsed(),
        rt.steps_executed()
    );
    for line in rt.webview_summary() {
        println!("apknative: {line}");
    }

    let (wv_ref, state) = rt.primary_webview().ok_or_else(|| {
        let summary = rt.webview_summary();
        if summary.is_empty() {
            "no WebView was created by this app, so there is nothing to render".to_string()
        } else {
            format!(
                "no WebView loadUrl was captured:\n{}",
                summary
                    .iter()
                    .map(|l| format!("  {l}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        }
    })?;
    let _ = wv_ref;

    // Scripts in the order the app meant them to run: document-start first,
    // then whatever onPageStarted evaluated. Identical repeats (a script
    // captured on both paths) inject once.
    let mut scripts: Vec<String> = Vec::new();
    for s in state
        .document_start_scripts
        .iter()
        .chain(rt.document_start_scripts.iter())
        .chain(state.evaluated_scripts.iter())
    {
        if !scripts.contains(s) {
            scripts.push(s.clone());
        }
    }
    let mut interfaces: Vec<String> = Vec::new();
    for name in state
        .js_interfaces
        .iter()
        .chain(rt.web_message_listeners.iter())
    {
        if !interfaces.contains(name) {
            interfaces.push(name.clone());
        }
    }

    let stem = std::path::Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".into());
    let out_path = std::path::PathBuf::from(out.unwrap_or_else(|| format!("{stem}-screenshot.png")));

    let req = browser::CaptureRequest {
        url: url_override.clone().or_else(|| state.url.clone()),
        html: if url_override.is_some() {
            None
        } else {
            state.html.clone()
        },
        html_base_url: state.html_base_url.clone(),
        user_agent: state.user_agent.clone(),
        width,
        height,
        settle_ms,
        timeout_ms,
        scripts,
        js_interfaces: interfaces,
        browser: browser_path,
    };
    let result = browser::capture(&req, &out_path)?;
    let bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    println!(
        "apknative: screenshot {} ({}x{}, {bytes} bytes) via {} in {:?} [{}ms]",
        out_path.display(),
        result.width,
        result.height,
        result.browser_path.display(),
        t0.elapsed(),
        result.elapsed_ms
    );
    if !result.title.is_empty() {
        println!("apknative: page title: {}", result.title);
    }
    for w in &result.warnings {
        println!("apknative: warning: {w}");
    }
    Ok(())
}

fn cmd_manifest(path: &str) -> Result<(), String> {
    let src = open(path)?;
    let z = match src.base_apk() {
        Some(z) => z,
        None => return Err("not an APK (no archive)".into()),
    };
    let data = z.read("AndroidManifest.xml")?;
    let root = axml::parse(&data)?;
    let mut out = String::new();
    axml::dump(&root, 0, &mut out);
    print!("{out}");
    if let Some(a) = axml::launcher_activity(&root) {
        println!("\nlauncher activity: {a}");
    }
    Ok(())
}

fn cmd_verify(path: &str) -> Result<(), String> {
    let src = open(path)?;
    let dexes = all_dexes(&src)?;
    let mut total = 0usize;
    for (name, raw) in &dexes {
        let d = Dex::parse(raw.clone())?;
        let errs = verify::verify(&d);
        if !errs.is_empty() {
            println!("--- {name}: {} problem(s) ---", errs.len());
            for e in errs.iter().take(40) {
                println!("  {e}");
            }
            if errs.len() > 40 {
                println!("  ... and {} more", errs.len() - 40);
            }
        }
        total += errs.len();
    }
    if total == 0 {
        println!("no problems found");
        Ok(())
    } else {
        println!("total: {total} problem(s)");
        Ok(())
    }
}

fn find_entry(rt: &Runtime, cls: &str, meth: &str) -> Option<u32> {
    for cd in &rt.primary().classes {
        if rt.primary().class_name(cd.class_idx) != cls {
            continue;
        }
        let data = rt.primary().class_data(cd.class_data_off).ok()?;
        for em in data
            .direct_methods
            .iter()
            .chain(data.virtual_methods.iter())
        {
            if rt.primary().string(rt.primary().methods[em.method_idx as usize].name) == meth {
                return Some(em.method_idx);
            }
        }
    }
    None
}

fn cmd_info(path: &str) -> Result<(), String> {
    let src = open(path)?;
    let raw = primary_dex(&src)?;
    println!("file       {path}");
    println!("bytes      {}", raw.len());
    let d = Dex::parse(raw)?;
    println!("dex        {}", d.version);
    println!("strings    {}", d.strings.len());
    println!("types      {}", d.types.len());
    println!("protos     {}", d.protos.len());
    println!("fields     {}", d.fields.len());
    println!("methods    {}", d.methods.len());
    println!("classes    {}", d.classes.len());
    Ok(())
}

fn cmd_classes(path: &str) -> Result<(), String> {
    let src = open(path)?;
    let raw = primary_dex(&src)?;
    let d = Dex::parse(raw)?;
    for cd in &d.classes {
        let flags = match cd.access_flags & 0x000f {
            0x1 => "public",
            0x2 => "private",
            0x4 => "protected",
            _ => "",
        };
        println!("class {} {flags}", d.class_name(cd.class_idx));
        let data = d
            .class_data(cd.class_data_off)
            .map_err(|e| format!("{}: {e}", d.class_name(cd.class_idx)))?;
        for em in data.direct_methods.iter().chain(data.virtual_methods.iter()) {
            let m = &d.methods[em.method_idx as usize];
            let ret = d.return_type(m);
            let params: Vec<&str> = d
                .proto(m.proto)
                .map(|p| p.params.iter().map(|&t| d.type_name(t)).collect())
                .unwrap_or_default();
            let tag = if em.access_flags & 0x0008 != 0 {
                "static"
            } else {
                "virtual"
            };
            println!(
                "    {tag} {} {}({})",
                d.string(m.name),
                ret,
                params.join(", ")
            );
        }
    }
    Ok(())
}