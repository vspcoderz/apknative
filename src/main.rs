mod axml;
mod browser;
mod dex;
mod gui;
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
  apknative gui [app.apk]                  open a window to add and run APKs
  apknative run <file.apk|classes.dex> [--entry <Class.method>] [--simulate-page]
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
";

fn main() -> ExitCode {
    let argv: Vec<String> = env::args().collect();
    // The GUI takes at most one optional APK path to pre-select.
    if argv.len() >= 2 && argv[1] == "gui" {
        let initial = argv.get(2).map(std::path::PathBuf::from);
        return match gui::run_gui(initial) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.len() < 3 {
        print!("{USAGE}");
        return ExitCode::from(2);
    }
    let result = match argv[1].as_str() {
        "run" => cmd_run(&argv[2], &argv[3..]),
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
}

fn open(path: &str) -> Result<Source, String> {
    let data = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    if data.len() >= 4 && &data[0..4] == b"dex\n" {
        return Ok(Source::Dex(data));
    }
    let z = zip::Zip::open(data).map_err(|e| format!("{path}: {e}"))?;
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
    if let Source::Apk(z) = &src {
        let mut assets = std::collections::HashMap::new();
        for name in z.names()? {
            if let Some(rel) = name.strip_prefix("assets/") {
                assets.insert(rel.to_string(), z.read(&name)?);
            }
        }
        rt.set_assets(assets);
        let stem = std::path::Path::new(path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "app".into());
        rt.set_data_dir(std::env::temp_dir().join("apknative-data").join(stem));
        if let Ok(manifest) = z.read("AndroidManifest.xml") {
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
    let manifest = match src {
        Source::Apk(z) => z.read("AndroidManifest.xml")?,
        Source::Dex(_) => return Err("no `main(String[])` in this DEX".into()),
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
    let z = match src {
        Source::Apk(z) => z,
        Source::Dex(_) => return Err("not an APK (no archive)".into()),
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