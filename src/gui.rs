//! A window around the runner: add an APK, press Run, watch the output —
//! or press Screenshot and see the app's WebView rendered as an image.
//!
//! The run itself is the same `apknative run` code path, spawned as a child
//! process of this binary. Keeping it out of process means the GUI cannot
//! corrupt the interpreter's process-wide state, and the output stream is
//! exactly what a terminal would have shown.

use eframe::egui;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Instant;

pub fn run_gui(initial_apk: Option<PathBuf>) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 760.0])
            .with_min_inner_size([640.0, 440.0])
            .with_title("apknative"),
        ..Default::default()
    };
    eframe::run_native(
        "apknative",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            let mut gui = Gui::default();
            if let Some(p) = initial_apk {
                gui.add(p);
            }
            Ok(Box::new(gui))
        }),
    )
    .map_err(|e| e.to_string())
}

/// `<apk>-screenshot.png` next to the APK — the same name the CLI defaults to.
fn screenshot_path_for(apk: &PathBuf) -> PathBuf {
    let stem = apk
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".into());
    apk.with_file_name(format!("{stem}-screenshot.png"))
}

/// Package + launcher activity for the info panel, from the APK's own
/// manifest. Best-effort: any failure just leaves the panel sparser.
fn apk_details(path: &PathBuf) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(size) = std::fs::metadata(path).map(|m| m.len()) {
        out.push((
            "size".into(),
            format!("{:.1} MB", size as f64 / 1_048_576.0),
        ));
    }
    if let Ok(data) = std::fs::read(path) {
        if let Ok(zip) = crate::zip::Zip::open(data) {
            if let Ok(names) = zip.names() {
                let dexes = names
                    .iter()
                    .filter(|n| n.starts_with("classes") && n.ends_with(".dex"))
                    .count();
                if dexes > 0 {
                    out.push(("dex files".into(), dexes.to_string()));
                }
            }
            if let Ok(manifest) = zip.read("AndroidManifest.xml") {
                if let Ok(root) = crate::axml::parse(&manifest) {
                    if let Some(m) = root.children.iter().find(|c| c.name == "manifest") {
                        if let Some(pkg) = m.attr("package") {
                            out.push(("package".into(), pkg.to_string()));
                        }
                    }
                    if let Some(act) = crate::axml::launcher_activity(&root) {
                        out.push(("launcher".into(), act));
                    }
                }
            }
        }
    }
    out
}

/// An in-process game session: the runtime lives in the GUI process so
/// frames and touch events pump without a child process in between.
struct PlaySession {
    rt: crate::runtime::Runtime,
    frames: u64,
    started: Instant,
    down: bool,
}

#[derive(Default)]
struct Gui {
    path_input: String,
    apks: Vec<PathBuf>,
    selected: Option<usize>,
    log: Vec<String>,
    child: Option<Child>,
    output: Option<Receiver<String>>,
    /// Whether the running child is a screenshot (vs a plain run).
    running_screenshot: bool,
    live_running: bool,
    /// Where the running screenshot will land, loaded as a preview on exit.
    last_screenshot: Option<PathBuf>,
    preview: Option<egui::TextureHandle>,
    preview_pending: Option<PathBuf>,
    started: Option<Instant>,
    /// Cached info-panel contents for `info_for` (recomputed on selection change).
    info_for: Option<PathBuf>,
    info: Vec<(String, String)>,
    has_screenshot: bool,
    play: Option<PlaySession>,
}

impl Gui {
    fn add(&mut self, path: PathBuf) {
        if path.extension().map(|e| e == "apk").unwrap_or(false)
            && path.is_file()
            && !self.apks.contains(&path)
        {
            self.apks.push(path);
            self.selected = Some(self.apks.len() - 1);
        }
    }

    fn running(&self) -> bool {
        self.child.is_some()
    }

    fn selected_path(&self) -> Option<PathBuf> {
        self.selected.and_then(|i| self.apks.get(i)).cloned()
    }

    fn run_selected(&mut self) {
        self.spawn_for_selected(0);
    }

    /// Launch the selected APK live: a real browser window for WebView apps
    /// (bridge calls dispatched into the app), the interpreter console for
    /// everything else. Closes when the window closes.
    fn launch_selected(&mut self) {
        self.spawn_for_selected(2);
    }

    /// Run the screenshot command for the selected APK: execute its
    /// lifecycle, capture its WebView, and render it with the system
    /// browser to `<apk-stem>-screenshot.png` next to the APK.
    fn screenshot_selected(&mut self) {
        self.spawn_for_selected(1);
    }

    /// Start an in-process Play session for the selected APK.
    fn start_play(&mut self) {
        let Some(path) = self.selected_path() else {
            return;
        };
        self.log.clear();
        self.log.push(format!("> play {}", path.display()));
        let path_str = path.to_string_lossy().into_owned();
        let loaded = crate::load_runtime(&path_str);
        let (mut rt, src) = match loaded {
            Ok(v) => v,
            Err(e) => {
                self.log.push(format!("load failed: {e}"));
                return;
            }
        };
        let activity = crate::launcher_activity_of(&src)
            .ok()
            .or_else(|| crate::find_activity_class(&rt));
        let Some(activity) = activity else {
            self.log.push("no launcher activity found".into());
            return;
        };
        self.log.push(format!("launching {activity}"));
        if let Err(e) = rt.run_activity(&activity) {
            self.log.push(format!("activity failed: {e}"));
            return;
        }
        match rt.playable_view() {
            Some(view) => {
                let name = rt
                    .obj(view)
                    .map(|o| rt.dexes[o.dex].class_name(o.class_idx).to_string())
                    .unwrap_or_default();
                self.log.push(format!("playing {name} — click/touch the game area"));
                self.play = Some(PlaySession {
                    rt,
                    frames: 0,
                    started: Instant::now(),
                    down: false,
                });
            }
            None => {
                self.log.push(
                    "no playable Canvas view (native/GL rendering unavailable)".into(),
                );
            }
        }
    }

    fn stop_play(&mut self) {
        if self.play.take().is_some() {
            self.log.push("play stopped".into());
        }
    }

    fn spawn_for_selected(&mut self, mode: u8) {
        let screenshot = mode == 1;
        let live = mode == 2;
        let Some(path) = self.selected_path() else {
            return;
        };
        self.log.clear();
        self.started = Some(Instant::now());
        self.running_screenshot = screenshot;
        self.live_running = live;
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("apknative"));
        let mut cmd = std::process::Command::new(exe);
        if live {
            self.last_screenshot = None;
            self.log.push(format!(
                "> apknative live {} (opens a browser window \u{2014} close it to stop)",
                path.display()
            ));
            cmd.arg("live").arg(&path);
        } else if screenshot {
            let out = screenshot_path_for(&path);
            self.log.push(format!(
                "> apknative screenshot {} {}",
                path.display(),
                out.display()
            ));
            self.last_screenshot = Some(out);
            cmd.arg("screenshot").arg(&path);
        } else {
            self.last_screenshot = None;
            self.log.push(format!("> apknative run {}", path.display()));
            cmd.arg("run").arg(&path);
        }
        let spawned = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        match spawned {
            Ok(mut child) => {
                let (tx, rx) = channel();
                for pipe in [
                    child
                        .stdout
                        .take()
                        .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
                    child
                        .stderr
                        .take()
                        .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
                ]
                .into_iter()
                .flatten()
                {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                            let _ = tx.send(line);
                        }
                    });
                }
                self.child = Some(child);
                self.output = Some(rx);
            }
            Err(e) => {
                self.started = None;
                self.log.push(format!("failed to start: {e}"));
            }
        }
    }

    fn stop(&mut self) {
        if let Some(c) = &mut self.child {
            let _ = c.kill();
        }
    }

    /// Load a screenshot PNG into an egui texture for the preview panel.
    fn load_preview(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.preview = None;
        match std::fs::read(&path) {
            Ok(bytes) => match image::load_from_memory(&bytes) {
                Ok(img) => {
                    let rgba = img.to_rgba8();
                    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
                    let image = egui::ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw());
                    self.preview = Some(ctx.load_texture(
                        format!("screenshot:{}", path.display()),
                        image,
                        egui::TextureOptions::default(),
                    ));
                    self.log
                        .push(format!("screenshot: {} ({w}x{h})", path.display()));
                }
                Err(e) => self
                    .log
                    .push(format!("could not decode {}: {e}", path.display())),
            },
            Err(e) => self
                .log
                .push(format!("could not read {}: {e}", path.display())),
        }
    }

    /// Pull whatever the child has printed since the last frame, and notice
    /// when it exits.
    fn poll(&mut self, ctx: &egui::Context) {
        // A pre-selected APK may already have a screenshot beside it.
        if self.preview.is_none() {
            if let Some(p) = self.preview_pending.take() {
                if p.is_file() {
                    self.load_preview(ctx, p);
                }
            }
        }
        let mut done: Option<std::process::ExitStatus> = None;
        if let Some(rx) = &self.output {
            while let Ok(line) = rx.try_recv() {
                self.log.push(line);
            }
        }
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(Some(status)) => done = Some(status),
                _ => ctx.request_repaint_after(std::time::Duration::from_millis(100)),
            }
        }
        if let Some(status) = done {
            self.log.push(format!("--- exit: {status} ---"));
            self.child = None;
            self.output = None;
            self.started = None;
            self.live_running = false;
            if self.running_screenshot {
                self.running_screenshot = false;
                if status.success() {
                    if let Some(out) = self.last_screenshot.clone() {
                        self.load_preview(ctx, out);
                    }
                }
            }
            self.refresh_info();
        }
    }

    /// Pump one frame of the play session and paint its draw ops.
    fn draw_game(&mut self, ui: &mut egui::Ui) {
        use crate::runtime::DrawOp;
        let ops = match &mut self.play {
            Some(sess) => {
                let ops = sess.rt.frame(412, 915, 150_000);
                sess.frames += 1;
                ops
            }
            None => return,
        };
        let (rect, _resp) =
            ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, egui::Color32::from_rgb(18, 18, 24));
        let scale = (rect.width() / 412.0).min(rect.height() / 915.0);
        let origin = rect.center() - egui::vec2(412.0 * scale / 2.0, 915.0 * scale / 2.0);
        let tf = |x: f32, y: f32| origin + egui::vec2(x * scale, y * scale);
        let col = |c: u32| {
            egui::Color32::from_rgba_unmultiplied(
                ((c >> 16) & 0xff) as u8,
                ((c >> 8) & 0xff) as u8,
                (c & 0xff) as u8,
                ((c >> 24) & 0xff) as u8,
            )
        };
        for op in &ops {
            match *op {
                DrawOp::Color(c) => {
                    painter.rect_filled(
                        egui::Rect::from_two_pos(tf(0.0, 0.0), tf(412.0, 915.0)),
                        0.0,
                        col(c),
                    );
                }
                DrawOp::Rect { x1, y1, x2, y2, color, style, stroke_width } => {
                    let r = egui::Rect::from_two_pos(tf(x1, y1), tf(x2, y2));
                    if style == 1 {
                        let st = egui::Stroke::new(stroke_width * scale, col(color));
                        let (a, b, cc, d) = (r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom());
                        for seg in [(a, b), (b, cc), (cc, d), (d, a)] {
                            painter.line_segment([seg.0, seg.1], st);
                        }
                    } else {
                        painter.rect_filled(r, 0.0, col(color));
                    }
                }
                DrawOp::Circle { cx, cy, r, color, style, stroke_width } => {
                    let c = tf(cx, cy);
                    if style == 1 {
                        painter.circle_stroke(
                            c,
                            r * scale,
                            egui::Stroke::new(stroke_width * scale, col(color)),
                        );
                    } else {
                        painter.circle_filled(c, r * scale, col(color));
                    }
                }
                DrawOp::Line { x1, y1, x2, y2, color, stroke_width } => {
                    painter.line_segment(
                        [tf(x1, y1), tf(x2, y2)],
                        egui::Stroke::new(stroke_width * scale, col(color)),
                    );
                }
                DrawOp::Text { x, y, ref text, color, size } => {
                    painter.text(
                        tf(x, y),
                        egui::Align2::LEFT_BOTTOM,
                        text,
                        egui::FontId::proportional(size * scale),
                        col(color),
                    );
                }
                DrawOp::Path { ref pts, color, style, stroke_width } => {
                    let v: Vec<egui::Pos2> = pts.iter().map(|(x, y)| tf(*x, *y)).collect();
                    if style == 0 && v.len() >= 3 {
                        painter.add(egui::Shape::convex_polygon(
                            v.clone(),
                            col(color),
                            egui::Stroke::NONE,
                        ));
                    }
                    let st = egui::Stroke::new(stroke_width * scale, col(color));
                    for w in v.windows(2) {
                        painter.line_segment([w[0], w[1]], st);
                    }
                }
                DrawOp::Bitmap { x, y, w, h, color } => {
                    let r = egui::Rect::from_two_pos(tf(x, y), tf(x + w, y + h));
                    let st = egui::Stroke::new(1.0, col(color));
                    painter.rect_stroke(r, 0.0, st, egui::StrokeKind::Inside);
                }
            }
        }
        // Pointer -> touch dispatch for the playable view.
        let (pos, down_now) = ui.input(|i| (i.pointer.interact_pos(), i.pointer.primary_down()));
        if let (Some(pos), Some(sess)) = (pos, &mut self.play) {
            if rect.contains(pos) {
                let vx = (pos.x - origin.x) / scale;
                let vy = (pos.y - origin.y) / scale;
                if down_now && !sess.down {
                    sess.rt.dispatch_touch(vx, vy, 0);
                    sess.down = true;
                } else if down_now && sess.down {
                    sess.rt.dispatch_touch(vx, vy, 2);
                } else if !down_now && sess.down {
                    sess.rt.dispatch_touch(vx, vy, 1);
                    sess.down = false;
                }
            }
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
    }

    fn refresh_info(&mut self) {
        if let Some(p) = self.selected_path() {
            self.info_for = Some(p.clone());
            self.info = apk_details(&p);
            self.has_screenshot = screenshot_path_for(&p).is_file();
        } else {
            self.info_for = None;
            self.info.clear();
            self.has_screenshot = false;
        }
    }

    fn pick_file(&mut self) {
        let picked = rfd::FileDialog::new()
            .set_title("Add an Android APK")
            .add_filter("Android APK", &["apk"])
            .pick_file();
        if let Some(p) = picked {
            self.add(p);
            self.refresh_info();
        }
    }

    fn elapsed(&self) -> String {
        match self.started {
            Some(t) => format!("{:.1}s", t.elapsed().as_secs_f64()),
            None => String::new(),
        }
    }
}

impl eframe::App for Gui {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        // Keep the info panel in sync with the selection.
        if self.info_for != self.selected_path() {
            self.refresh_info();
            // Queue an existing screenshot for preview when the selection
            // changes to an APK that already has one.
            if self.preview.is_none() {
                if let Some(p) = self.selected_path() {
                    let shot = screenshot_path_for(&p);
                    if shot.is_file() {
                        self.preview_pending = Some(shot);
                    }
                }
            }
        }
        // Files dragged onto the window are added, like a file dialog.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        let had_drops = !dropped.is_empty();
        for p in dropped {
            self.add(p);
        }
        if had_drops {
            self.refresh_info();
        }

        egui::Panel::top("bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("apknative");
                ui.label(
                    egui::RichText::new("Android apps, natively on Linux — no emulator").weak(),
                );
                ui.separator();
                if ui.button("Add APK…").clicked() {
                    self.pick_file();
                }
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.path_input)
                        .hint_text("/path/to/app.apk")
                        .desired_width(300.0),
                );
                let submitted = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Add").clicked() || submitted {
                    let p = PathBuf::from(self.path_input.trim());
                    if p.is_file() {
                        self.add(p);
                        self.path_input.clear();
                        self.refresh_info();
                    } else {
                        self.log.push(format!("not a file: {}", p.display()));
                    }
                }
            });
            ui.add_space(4.0);
        });

        egui::Panel::bottom("actions").show(ui, |ui| {
            ui.horizontal(|ui| {
                let can_run = self.selected.is_some() && !self.running() && self.play.is_none();
                if self.play.is_some() {
                    if ui.button("Stop game").clicked() {
                        self.stop_play();
                    }
                } else {
                    let play_btn = ui
                        .add_enabled(can_run, egui::Button::new("Play"))
                        .on_hover_text("Play Canvas games in-window (touch/click supported)");
                    if play_btn.clicked() {
                        self.start_play();
                    }
                }
                let launch = ui
                    .add_enabled(can_run, egui::Button::new("Launch app"))
                    .on_hover_text("Open a live, interactive window for this app");
                if launch.clicked() {
                    self.launch_selected();
                }
                if ui.add_enabled(can_run, egui::Button::new("Run")).clicked() {
                    self.run_selected();
                }
                let shot = ui
                    .add_enabled(can_run, egui::Button::new("Screenshot"))
                    .on_hover_text("Run the app and render its WebView to a PNG (next to the APK)");
                if shot.clicked() {
                    self.screenshot_selected();
                }
                if ui
                    .add_enabled(self.running(), egui::Button::new("Stop"))
                    .clicked()
                {
                    self.stop();
                }
                if ui
                    .add_enabled(
                        !self.running() && !self.log.is_empty(),
                        egui::Button::new("Clear log"),
                    )
                    .clicked()
                {
                    self.log.clear();
                }
                ui.separator();
                if let Some(sess) = &self.play {
                    let secs = sess.started.elapsed().as_secs_f64().max(0.001);
                    ui.label(format!(
                        "playing \u{00b7} {:.0} fps \u{00b7} {} frames",
                        sess.frames as f64 / secs,
                        sess.frames
                    ));
                } else if self.running() {
                    let what = if self.running_screenshot {
                        "screenshotting…"
                    } else if self.live_running {
                        "live — browser window open "
                    } else {
                        "running…"
                    };
                    ui.label(format!("{what} {}", self.elapsed()));
                } else {
                    ui.label("idle");
                }
                if self.has_screenshot {
                    ui.label("· screenshot on disk");
                }
            });
            ui.add_space(4.0);
        });

        egui::Panel::left("apps")
            .default_size(260.0)
            .resizable(true)
            .show(ui, |ui| {
                ui.heading("APKs");
                ui.add_space(4.0);
                let mut remove: Option<usize> = None;
                let mut clicked: Option<usize> = None;
                let apks_snapshot = self.apks.clone();
                let selected_snapshot = self.selected;
                let is_running = self.running();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for (i, p) in apks_snapshot.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let name = p
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let label = ui
                                .selectable_label(
                                    selected_snapshot == Some(i),
                                    format!("{i}: {name}"),
                                )
                                .on_hover_text(p.display().to_string());
                            if label.clicked() {
                                clicked = Some(i);
                            }
                            if !is_running && ui.small_button("×").on_hover_text("Remove").clicked()
                            {
                                remove = Some(i);
                            }
                        });
                    }
                    if apks_snapshot.is_empty() {
                        ui.weak("Add an APK above, use\n“Add APK…”, or drop\none here.");
                    }
                });
                if let Some(i) = clicked {
                    self.selected = Some(i);
                }
                if let Some(i) = remove {
                    if i < self.apks.len() {
                        self.apks.remove(i);
                    }
                    self.selected = if self.apks.is_empty() {
                        None
                    } else {
                        Some(self.selected.unwrap_or(0).min(self.apks.len() - 1))
                    };
                    self.preview = None;
                    self.refresh_info();
                }
                ui.separator();
                ui.heading("Selected APK");
                ui.add_space(2.0);
                match self.selected_path() {
                    Some(p) => {
                        ui.label(p.to_string_lossy());
                        for (k, v) in &self.info {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(k).weak());
                                ui.label(v);
                            });
                        }
                        if self.has_screenshot {
                            if ui.small_button("Show screenshot").clicked() {
                                let shot = screenshot_path_for(&p);
                                self.load_preview(ui.ctx(), shot);
                            }
                        }
                    }
                    None => {
                        ui.weak("nothing selected");
                    }
                }
            });

        egui::CentralPanel::default().show(ui, |ui| {
            if self.play.is_some() {
                self.draw_game(ui);
                return;
            }
            let total = ui.available_height();
            let log_h = (total * 0.52).max(120.0);
            ui.heading("Output");
            ui.add_space(2.0);
            egui::ScrollArea::vertical()
                .id_salt("log")
                .max_height(log_h)
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.monospace(line);
                    }
                    if self.log.is_empty() && !self.running() {
                        ui.weak(
                            "Add an APK, then Run it — or Screenshot to render\n\
                             its WebView as an image.",
                        );
                    }
                });
            ui.separator();
            ui.heading("Screenshot");
            ui.add_space(2.0);
            egui::ScrollArea::both()
                .id_salt("shot")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if let Some(tex) = &self.preview {
                        let avail = ui.available_width().max(50.0);
                        ui.add(
                            egui::Image::from_texture(tex)
                                .max_width(avail)
                                .maintain_aspect_ratio(true),
                        );
                    } else if self.running_screenshot {
                        ui.label("rendering…");
                    } else if self.has_screenshot {
                        ui.weak("press “Show screenshot” in the left panel");
                    } else {
                        ui.weak(
                            "No screenshot yet. Screenshot captures the app’s\n\
                             WebView with a Linux browser and shows it here.",
                        );
                    }
                });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(c) = &mut self.child {
            let _ = c.kill();
        }
    }
}
