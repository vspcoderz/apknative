//! A window around the runner: add an APK, press Run, watch the output.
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

pub fn run_gui() -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([880.0, 640.0])
            .with_min_inner_size([560.0, 360.0])
            .with_title("apknative"),
        ..Default::default()
    };
    eframe::run_native(
        "apknative",
        options,
        Box::new(|_cc| Ok(Box::new(Gui::default()))),
    )
    .map_err(|e| e.to_string())
}

#[derive(Default)]
struct Gui {
    path_input: String,
    apks: Vec<PathBuf>,
    selected: Option<usize>,
    log: Vec<String>,
    child: Option<Child>,
    output: Option<Receiver<String>>,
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

    fn run_selected(&mut self) {
        let Some(path) = self.selected.and_then(|i| self.apks.get(i)).cloned() else {
            return;
        };
        self.log.clear();
        self.log.push(format!("> apknative run {}", path.display()));
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("apknative"));
        let spawned = std::process::Command::new(exe)
            .arg("run")
            .arg(&path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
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
                self.log.push(format!("failed to start: {e}"));
            }
        }
    }

    /// Pull whatever the child has printed since the last frame, and notice
    /// when it exits.
    fn poll(&mut self, ctx: &egui::Context) {
        let mut done = false;
        if let Some(rx) = &self.output {
            while let Ok(line) = rx.try_recv() {
                self.log.push(line);
            }
        }
        if let Some(child) = &mut self.child {
            if let Ok(Some(status)) = child.try_wait() {
                self.log.push(format!("--- exit: {status} ---"));
                done = true;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        if done {
            self.child = None;
            self.output = None;
        }
    }
}

impl eframe::App for Gui {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        // Files dragged onto the window are added, like a file dialog.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        for p in dropped {
            self.add(p);
        }

        egui::Panel::top("bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("apknative");
                ui.separator();
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.path_input)
                        .hint_text("/path/to/app.apk")
                        .desired_width(360.0),
                );
                let submitted = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Add").clicked() || submitted {
                    let p = PathBuf::from(self.path_input.trim());
                    if p.is_file() {
                        self.add(p);
                        self.path_input.clear();
                    } else {
                        self.log.push(format!("not a file: {}", p.display()));
                    }
                }
            });
            ui.add_space(4.0);
        });

        egui::Panel::bottom("actions").show(ui, |ui| {
            ui.horizontal(|ui| {
                let can_run = self.selected.is_some() && !self.running();
                if ui
                    .add_enabled(can_run, egui::Button::new("Run"))
                    .clicked()
                {
                    self.run_selected();
                }
                if ui
                    .add_enabled(self.running(), egui::Button::new("Stop"))
                    .clicked()
                {
                    if let Some(c) = &mut self.child {
                        let _ = c.kill();
                    }
                }
                if ui
                    .add_enabled(!self.running() && !self.log.is_empty(), egui::Button::new("Clear log"))
                    .clicked()
                {
                    self.log.clear();
                }
                ui.separator();
                ui.label(if self.running() { "running..." } else { "idle" });
            });
            ui.add_space(4.0);
        });

        egui::Panel::left("apps").show(ui, |ui| {
            ui.heading("APKs");
            ui.add_space(4.0);
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (i, p) in self.apks.iter().enumerate() {
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if ui
                        .selectable_label(self.selected == Some(i), format!("{i}: {name}"))
                        .on_hover_text(p.display().to_string())
                        .clicked()
                    {
                        self.selected = Some(i);
                    }
                }
                if self.apks.is_empty() {
                    ui.weak("Add an APK above,\nor drop one here.");
                }
            });
        });

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Output");
            ui.add_space(2.0);
            egui::ScrollArea::both()
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.monospace(line);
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
