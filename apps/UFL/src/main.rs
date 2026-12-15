//! Unified Farm Launcher desktop shell (egui/eframe; no webview).
//! Scaffold: prefs load + empty UI. Remote SSH control comes later.

use eframe::egui;
use ufl_core::prefs::{self, Prefs};

fn main() -> eframe::Result<()> {
    eframe::run_native(
        "Unified Farm Launcher",
        native_options(),
        Box::new(|_cc| Ok(Box::new(UflApp::new()))),
    )
}

fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 560.0])
            .with_title("Unified Farm Launcher"),
        ..Default::default()
    }
}

struct UflApp {
    prefs: Prefs,
    prefs_path_hint: String,
}

impl UflApp {
    fn new() -> Self {
        let prefs = prefs::load();
        let prefs_path_hint = prefs::prefs_dir()
            .map(|d| d.join("prefs.json").display().to_string())
            .unwrap_or_else(|| "(prefs path unavailable)".into());
        let _ = prefs::ensure_logs_dir();
        Self {
            prefs,
            prefs_path_hint,
        }
    }
}

impl eframe::App for UflApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(48.0);
                ui.heading("Unified Farm Launcher");
                ui.add_space(8.0);
                ui.label(
                    "Remote Flamenco and SheepIt worker control. This build loads local prefs only.",
                );
                ui.add_space(24.0);
            });

            ui.separator();
            ui.add_space(12.0);

            ui.label(format!("Prefs: {}", self.prefs_path_hint));
            ui.label(format!("Workers configured: {}", self.prefs.workers.len()));

            if self.prefs.workers.is_empty() {
                ui.add_space(8.0);
                ui.label("No workers yet. Add and edit workers in a later build.");
            } else {
                ui.add_space(8.0);
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for w in &self.prefs.workers {
                        let enabled = if w.enabled { "on" } else { "off" };
                        let types = match (
                            w.worker_types.sheepit.is_some(),
                            w.worker_types.flamenco.is_some(),
                        ) {
                            (true, true) => "SheepIt, Flamenco",
                            (true, false) => "SheepIt",
                            (false, true) => "Flamenco",
                            (false, false) => "(no types)",
                        };
                        ui.label(format!(
                            "#{id} {name} [{enabled}] {types} @ {host}:{port}",
                            id = w.id,
                            name = w.name,
                            host = w.ssh.host,
                            port = w.ssh.port,
                        ));
                    }
                });
            }
        });
    }
}
