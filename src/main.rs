mod convert;

use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------- shared progress

#[derive(Default)]
struct Shared {
    stage: String,
    fraction: f32,
    log: Vec<String>,
    running: bool,
    result: Option<Result<convert::Outcome, String>>,
}

struct UiProgress {
    shared: Arc<Mutex<Shared>>,
    ctx: Option<egui::Context>,
}

impl convert::Progress for UiProgress {
    fn stage(&self, text: &str, fraction: f32) {
        let mut s = self.shared.lock().unwrap();
        if s.stage != text {
            s.log.push(text.to_string());
        }
        s.stage = text.to_string();
        s.fraction = fraction;
        drop(s);
        if let Some(c) = &self.ctx {
            c.request_repaint();
        }
    }
    fn log(&self, text: &str) {
        self.shared.lock().unwrap().log.push(text.to_string());
        if let Some(c) = &self.ctx {
            c.request_repaint();
        }
    }
}

struct ConsoleProgress;
impl convert::Progress for ConsoleProgress {
    fn stage(&self, text: &str, fraction: f32) {
        println!("[{:>3.0}%] {text}", fraction * 100.0);
    }
    fn log(&self, text: &str) {
        println!("       {text}");
    }
}

// ---------------------------------------------------------------- the window

struct App {
    deb: String,
    out_dir: String,
    with_scripts: bool,
    info: Option<Result<convert::DebInfo, String>>,
    info_for: String,
    shared: Arc<Mutex<Shared>>,
    screenshot: Option<PathBuf>,
    frames: u32,
    shot_requested: bool,
    shot_done: Arc<Mutex<bool>>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, deb: Option<String>, screenshot: Option<PathBuf>) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = egui::Color32::from_rgb(30, 30, 34);
        visuals.selection.bg_fill = egui::Color32::from_rgb(230, 120, 30);
        cc.egui_ctx.set_visuals(visuals);
        let deb = deb.unwrap_or_default();
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        Self {
            deb,
            out_dir: format!("{home}/RPM packages"),
            with_scripts: false,
            info: None,
            info_for: String::new(),
            shared: Arc::new(Mutex::new(Shared::default())),
            screenshot,
            frames: 0,
            shot_requested: false,
            shot_done: Arc::new(Mutex::new(false)),
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let deb = PathBuf::from(self.deb.trim());
        let out = PathBuf::from(self.out_dir.trim());
        let with_scripts = self.with_scripts;
        {
            let mut s = self.shared.lock().unwrap();
            *s = Shared { running: true, ..Default::default() };
        }
        let progress = UiProgress { shared: self.shared.clone(), ctx: Some(ctx.clone()) };
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                convert::convert(&deb, &out, with_scripts, &progress)
            }))
            .unwrap_or_else(|_| Err("the converter failed on this file".into()));
            let mut s = progress.shared.lock().unwrap();
            if let Err(e) = &r {
                s.log.push(format!("Error: {e}"));
            }
            s.result = Some(r);
            s.running = false;
            drop(s);
            if let Some(c) = &progress.ctx {
                c.request_repaint();
            }
        });
    }

    fn handle_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.screenshot.clone() else { return };
        ctx.request_repaint();
        self.frames += 1;
        if *self.shot_done.lock().unwrap() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if self.frames >= 120 && !self.shot_requested {
            self.shot_requested = true;
            let done = self.shot_done.clone();
            let c = ctx.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                let [w, h] = img.resolution();
                let mut buf = Vec::with_capacity(w * h * 4);
                for p in img.pixels() {
                    buf.extend_from_slice(&[p.r(), p.g(), p.b(), 255]);
                }
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match image::RgbaImage::from_raw(w as u32, h as u32, buf) {
                    Some(im) => {
                        if let Err(e) = im.save(&path) {
                            eprintln!("Couldn't save the screenshot: {e}");
                        }
                    }
                    None => eprintln!("Screenshot with an invalid size"),
                }
                *done.lock().unwrap() = true;
                c.request_repaint();
            })));
        }
    }
}

fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(egui::Color32::from_rgb(40, 40, 46))
        .corner_radius(6.0)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new(title).strong().size(15.0).color(egui::Color32::from_rgb(240, 150, 60)));
            ui.add_space(6.0);
            add(ui);
        });
    ui.add_space(10.0);
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_screenshot(&ctx);

        // Re-read the package information whenever the chosen .deb changes.
        if self.info_for != self.deb {
            self.info_for = self.deb.clone();
            self.with_scripts = false;
            self.info = if self.deb.trim().is_empty() {
                None
            } else {
                Some(convert::read_info(Path::new(self.deb.trim())))
            };
        }
        let (running, stage, fraction, log, result) = {
            let s = self.shared.lock().unwrap();
            (s.running, s.stage.clone(), s.fraction, s.log.clone(), s.result.clone())
        };

        egui::Panel::top("title").show(ui, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                // A simple drawn "package box" icon.
                let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
                let p = ui.painter();
                let orange = egui::Color32::from_rgb(230, 120, 30);
                p.rect_filled(rect.shrink(3.0), 4.0, orange);
                p.rect_filled(
                    egui::Rect::from_center_size(rect.center(), egui::vec2(6.0, rect.height() - 6.0)),
                    0.0,
                    egui::Color32::from_rgb(250, 200, 120),
                );
                p.line_segment(
                    [rect.left_top() + egui::vec2(3.0, 12.0), rect.right_top() + egui::vec2(-3.0, 12.0)],
                    egui::Stroke::new(1.5, egui::Color32::from_rgb(150, 70, 15)),
                );
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("DEB to RPM Converter").size(22.0).strong());
                    ui.label("Turns a Debian/Ubuntu package into one for Fedora Linux.");
                });
            });
            ui.add_space(8.0);
        });

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                section(ui, "1. The .deb package", |ui| {
                    ui.horizontal(|ui| {
                        ui.add_enabled(!running, egui::TextEdit::singleline(&mut self.deb).desired_width(ui.available_width() - 100.0));
                        if ui.add_enabled(!running, egui::Button::new("Choose…")).clicked() {
                            if let Some(p) = rfd::FileDialog::new().add_filter("Debian package", &["deb"]).pick_file() {
                                self.deb = p.to_string_lossy().to_string();
                            }
                        }
                    });
                    ui.add_space(6.0);
                    match &self.info {
                        None => {
                            ui.weak("Choose the .deb file you want to convert.");
                        }
                        Some(Err(e)) => {
                            ui.colored_label(egui::Color32::from_rgb(240, 90, 90), e);
                        }
                        Some(Ok(info)) => {
                            egui::Grid::new("info").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
                                for (label, key) in [("Name", "Package"), ("Version", "Version"), ("Architecture", "Architecture"), ("Maintainer", "Maintainer")] {
                                    ui.weak(label);
                                    ui.label(info.get(key));
                                    ui.end_row();
                                }
                                ui.weak("Debian dependencies");
                                ui.label(format!("{} (translated to Fedora's names)", info.depends().len()));
                                ui.end_row();
                            });
                        }
                    }
                });

                section(ui, "2. Where to save the .rpm", |ui| {
                    ui.horizontal(|ui| {
                        ui.add_enabled(!running, egui::TextEdit::singleline(&mut self.out_dir).desired_width(ui.available_width() - 100.0));
                        if ui.add_enabled(!running, egui::Button::new("Choose…")).clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_folder() {
                                self.out_dir = p.to_string_lossy().to_string();
                            }
                        }
                    });
                });

                section(ui, "3. Convert", |ui| {
                    if matches!(&self.info, Some(Ok(i)) if !i.scripts.is_empty()) {
                        ui.add_enabled(
                            !running,
                            egui::Checkbox::new(
                                &mut self.with_scripts,
                                "Include the .deb's install steps (they run as administrator: only if you trust the package)",
                            ),
                        );
                        ui.add_space(6.0);
                    }
                    let ready = matches!(self.info, Some(Ok(_))) && !self.out_dir.trim().is_empty();
                    let button = egui::Button::new(egui::RichText::new("  Create RPM package  ").size(16.0).strong())
                        .fill(egui::Color32::from_rgb(200, 100, 25));
                    if ui.add_enabled(ready && !running, button).clicked() {
                        self.start(&ctx);
                    }
                    ui.add_space(8.0);
                    if running || result.is_some() {
                        ui.add(egui::ProgressBar::new(fraction).text(stage.clone()).animate(running));
                    } else {
                        ui.weak("A big package takes a few minutes. You can leave the window open while it works.");
                    }
                    match &result {
                        Some(Ok(o)) => {
                            ui.add_space(8.0);
                            ui.colored_label(egui::Color32::from_rgb(110, 210, 110), "Package created and checked.");
                            ui.label(format!(
                                "{}  ({:.0} MB · {} files · {} dependencies)",
                                o.rpm_path.display(),
                                o.size_bytes as f64 / 1_048_576.0,
                                o.file_count,
                                o.requires.len()
                            ));
                            for w in &o.warnings {
                                ui.colored_label(egui::Color32::from_rgb(240, 200, 90), format!("Warning: {w}"));
                            }
                            ui.add_space(6.0);
                            ui.label("To install it on Fedora, open a terminal and type:");
                            let cmd = format!("sudo dnf install \"{}\"", o.rpm_path.display());
                            ui.horizontal(|ui| {
                                ui.code(&cmd);
                                if ui.button("Copy").clicked() {
                                    ui.ctx().copy_text(cmd.clone());
                                }
                            });
                        }
                        Some(Err(e)) => {
                            ui.colored_label(egui::Color32::from_rgb(240, 90, 90), format!("Couldn't convert it: {e}"));
                        }
                        None => {}
                    }
                });

                if !log.is_empty() {
                    section(ui, "Log", |ui| {
                        for line in log.iter().rev().take(12).rev() {
                            ui.monospace(line);
                        }
                    });
                }
                ui.weak("Works with most programs that come as a .deb. Pieces of Debian/Ubuntu itself are refused.");
            });
        });
    }
}

// ---------------------------------------------------------------- start-up

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // Headless: deb2rpm --convert <file.deb> <output folder>
    if let Some(i) = args.iter().position(|a| a == "--convert") {
        let (Some(deb), Some(out)) = (args.get(i + 1), args.get(i + 2)) else {
            eprintln!("Usage: deb2rpm --convert <package.deb> <output folder> [--scripts]");
            std::process::exit(2);
        };
        let with_scripts = args.iter().any(|a| a == "--scripts");
        match convert::convert(Path::new(deb), Path::new(out), with_scripts, &ConsoleProgress) {
            Ok(o) => {
                println!("\nRPM: {}", o.rpm_path.display());
                println!("Size: {:.1} MB", o.size_bytes as f64 / 1_048_576.0);
                println!("Files: {}  Folders: {}  Links: {}", o.file_count, o.dir_count, o.link_count);
                println!("Requires ({}):", o.requires.len());
                for r in &o.requires {
                    println!("  {r}");
                }
                println!("Recommends: {}", o.recommends.join(", "));
                println!("Suggests ({}): {}", o.suggests.len(), o.suggests.join(", "));
                for w in &o.warnings {
                    println!("Warning: {w}");
                }
                return;
            }
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
    }
    let screenshot = args.iter().position(|a| a == "--screenshot").and_then(|i| args.get(i + 1)).map(PathBuf::from);
    let deb = args.iter().skip(1).find(|a| a.ends_with(".deb")).cloned();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("DEB to RPM Converter")
        // Matches deb2rpm.desktop, so the desktop shows the right name and icon.
        .with_app_id("deb2rpm")
        .with_inner_size([760.0, 640.0])
        .with_min_inner_size([560.0, 420.0]);
    if screenshot.is_some() {
        viewport = viewport.with_active(false);
        #[cfg(target_os = "windows")]
        {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
    }
    let options = eframe::NativeOptions { viewport, run_and_return: false, ..Default::default() };
    if let Err(e) = eframe::run_native(
        "DEB to RPM Converter",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, deb, screenshot)))),
    ) {
        eprintln!("Couldn't open the window: {e}");
        std::process::exit(1);
    }
}
