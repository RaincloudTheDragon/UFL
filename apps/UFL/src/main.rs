//! Unified Farm Launcher desktop shell (egui/eframe; no webview).
//! SheepIt / Flamenco operation mode, payload preview, OpenSSH Start/Stop/Attach.

use std::collections::BTreeSet;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use eframe::egui;
use ufl_core::flamenco::{self, FlamencoError};
use ufl_core::prefs::{
    self, lines_to_list, list_to_lines, next_worker_id, FlamencoConfig, Prefs, SheepItConfig,
    SshConfig, WorkerConfig, WorkerTypeConfig,
};
use ufl_core::sheepit::{self, SheepItError};
use ufl_core::ssh::SshClient;
use ufl_core::worker::{self, WorkerKind};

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
            .with_inner_size([1100.0, 720.0])
            .with_title("Unified Farm Launcher"),
        ..Default::default()
    }
}

/// Which backend Start/Stop/Attach will use (Avalonia `OperationMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OperationMode {
    SheepIt,
    Flamenco,
}

impl OperationMode {
    fn toggle(self) -> Self {
        match self {
            Self::SheepIt => Self::Flamenco,
            Self::Flamenco => Self::SheepIt,
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::SheepIt => "SheepIt",
            Self::Flamenco => "Flamenco",
        }
    }

    /// Avalonia toolbar label: emoji + name.
    fn toolbar_label(self) -> &'static str {
        match self {
            Self::SheepIt => "🐑 SheepIt",
            Self::Flamenco => "🔥 Flamenco",
        }
    }

    fn worker_kind(self) -> WorkerKind {
        match self {
            Self::SheepIt => WorkerKind::SheepIt,
            Self::Flamenco => WorkerKind::Flamenco,
        }
    }
}

/// Background Start/Stop/Attach result for the UI thread.
enum JobEvent {
    StartOk { name: String, mode: String },
    StopOk { name: String, mode: String },
    AttachOk { name: String, mode: String },
    Failed { action: String, detail: String },
}

/// List filter tabs (independent of [`OperationMode`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilterTab {
    All,
    SheepIt,
    Flamenco,
}

struct UflApp {
    prefs: Prefs,
    prefs_path_hint: String,
    operation_mode: OperationMode,
    filter: FilterTab,
    /// Selected worker indices into `prefs.workers`.
    selected: BTreeSet<usize>,
    /// Anchor index for Shift+click ranges (visible-list semantics).
    select_anchor: Option<usize>,
    /// Primary worker for the detail / payload panel (last clicked).
    active: Option<usize>,
    status: String,
    /// Flamenco multiline editors for the active worker.
    drives_edit: String,
    paths_edit: String,
    /// SheepIt GPU editor for the active worker.
    gpu_edit: String,
    /// SheepIt JAR URL list (global) multiline buffer.
    jar_urls_edit: String,
    payload_preview: String,
    /// In-flight Start/Stop/Attach (blocks overlapping remote jobs).
    job_busy: bool,
    job_tx: Sender<JobEvent>,
    job_rx: Receiver<JobEvent>,
}

impl UflApp {
    fn new() -> Self {
        let prefs = prefs::load();
        let prefs_path_hint = prefs::prefs_dir()
            .map(|d| d.join("prefs.json").display().to_string())
            .unwrap_or_else(|| "(prefs path unavailable)".into());
        let _ = prefs::ensure_logs_dir();
        let jar_urls_edit = list_to_lines(&prefs.global_settings.sheepit_jar_urls);
        let (job_tx, job_rx) = mpsc::channel();
        let mut app = Self {
            prefs,
            prefs_path_hint,
            operation_mode: OperationMode::SheepIt,
            filter: FilterTab::All,
            selected: BTreeSet::new(),
            select_anchor: None,
            active: None,
            status: String::new(),
            drives_edit: String::new(),
            paths_edit: String::new(),
            gpu_edit: String::new(),
            jar_urls_edit,
            payload_preview: String::new(),
            job_busy: false,
            job_tx,
            job_rx,
        };
        app.select_first_visible();
        app
    }

    fn poll_jobs(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.job_rx.try_recv() {
            self.job_busy = false;
            match ev {
                JobEvent::StartOk { name, mode } => {
                    self.status = format!("Worker '{name}' ({mode}) started successfully.");
                }
                JobEvent::StopOk { name, mode } => {
                    self.status = format!("Stop command sent to worker '{name}' ({mode}).");
                }
                JobEvent::AttachOk { name, mode } => {
                    self.status = format!("Attach session started for '{name}' ({mode}).");
                }
                JobEvent::Failed { action, detail } => {
                    self.status = format!("Failed to {action} worker: {detail}");
                }
            }
        }
        if self.job_busy {
            ctx.request_repaint();
        }
    }

    fn start_active_worker(&mut self) {
        if self.job_busy {
            self.status = "A remote job is already running.".into();
            return;
        }
        self.apply_editor_to_active();
        let Some(idx) = self.active else {
            self.status = "Select a worker to start.".into();
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx).cloned() else {
            return;
        };
        let kind = self.operation_mode.worker_kind();
        let mode_name = self.operation_mode.display_name().to_string();
        if !self.active_supports_mode() {
            self.status = format!(
                "Worker '{}' does not have {mode_name} configured.",
                worker.name
            );
            return;
        }
        if worker.ssh.host.trim().is_empty() {
            self.status = "SSH host is empty.".into();
            return;
        }
        let global = self.prefs.global_settings.clone();
        let tx = self.job_tx.clone();
        self.job_busy = true;
        self.status = format!("Starting {} on '{}'...", mode_name, worker.name);
        thread::spawn(move || {
            let ssh = SshClient::new();
            let result = worker::start_worker(&ssh, &worker, &global, kind);
            let _ = tx.send(match result {
                Ok(()) => JobEvent::StartOk {
                    name: worker.name,
                    mode: mode_name,
                },
                Err(e) => JobEvent::Failed {
                    action: "start".into(),
                    detail: e.to_string(),
                },
            });
        });
    }

    fn stop_active_worker(&mut self) {
        if self.job_busy {
            self.status = "A remote job is already running.".into();
            return;
        }
        self.apply_editor_to_active();
        let Some(idx) = self.active else {
            self.status = "Select a worker to stop.".into();
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx).cloned() else {
            return;
        };
        let kind = self.operation_mode.worker_kind();
        let mode_name = self.operation_mode.display_name().to_string();
        if !self.active_supports_mode() {
            self.status = format!(
                "Worker '{}' does not have {mode_name} configured.",
                worker.name
            );
            return;
        }
        if worker.ssh.host.trim().is_empty() {
            self.status = "SSH host is empty.".into();
            return;
        }
        let tx = self.job_tx.clone();
        self.job_busy = true;
        self.status = format!("Stopping {} on '{}'...", mode_name, worker.name);
        thread::spawn(move || {
            let ssh = SshClient::new();
            let result = worker::stop_worker(&ssh, &worker, kind);
            let _ = tx.send(match result {
                Ok(()) => JobEvent::StopOk {
                    name: worker.name,
                    mode: mode_name,
                },
                Err(e) => JobEvent::Failed {
                    action: "stop".into(),
                    detail: e.to_string(),
                },
            });
        });
    }

    fn attach_active_worker(&mut self) {
        if self.job_busy {
            self.status = "A remote job is already running.".into();
            return;
        }
        self.apply_editor_to_active();
        let Some(idx) = self.active else {
            self.status = "Select a worker to attach.".into();
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx).cloned() else {
            return;
        };
        let kind = self.operation_mode.worker_kind();
        let mode_name = self.operation_mode.display_name().to_string();
        if !self.active_supports_mode() {
            self.status = format!(
                "Worker '{}' does not have {mode_name} configured.",
                worker.name
            );
            return;
        }
        if worker.ssh.host.trim().is_empty() {
            self.status = "SSH host is empty.".into();
            return;
        }
        let tx = self.job_tx.clone();
        self.job_busy = true;
        self.status = format!("Attaching to {} on '{}'...", mode_name, worker.name);
        thread::spawn(move || {
            let ssh = SshClient::new();
            let result = worker::attach_worker(&ssh, &worker, kind);
            let _ = tx.send(match result {
                Ok(()) => JobEvent::AttachOk {
                    name: worker.name,
                    mode: mode_name,
                },
                Err(e) => JobEvent::Failed {
                    action: "attach".into(),
                    detail: e.to_string(),
                },
            });
        });
    }

    fn visible_indices(&self) -> Vec<usize> {
        self.prefs
            .workers
            .iter()
            .enumerate()
            .filter(|(_, w)| match self.filter {
                FilterTab::All => true,
                FilterTab::SheepIt => sheepit::is_sheepit_worker(w),
                FilterTab::Flamenco => flamenco::is_flamenco_worker(w),
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn select_first_visible(&mut self) {
        let visible = self.visible_indices();
        self.selected.clear();
        if let Some(&idx) = visible.first() {
            self.selected.insert(idx);
            self.select_anchor = Some(idx);
            self.active = Some(idx);
        } else {
            self.select_anchor = None;
            self.active = None;
        }
        self.sync_editor_from_active();
    }

    fn set_single_selection(&mut self, idx: usize) {
        self.apply_editor_to_active();
        self.selected.clear();
        self.selected.insert(idx);
        self.select_anchor = Some(idx);
        self.active = Some(idx);
        self.sync_editor_from_active();
    }

    fn toggle_selection(&mut self, idx: usize) {
        self.apply_editor_to_active();
        if self.selected.contains(&idx) {
            self.selected.remove(&idx);
            if self.active == Some(idx) {
                self.active = self.selected.iter().next().copied();
            }
        } else {
            self.selected.insert(idx);
            self.active = Some(idx);
        }
        self.select_anchor = Some(idx);
        self.sync_editor_from_active();
    }

    fn select_visible_range(&mut self, to_idx: usize) {
        self.apply_editor_to_active();
        let visible = self.visible_indices();
        let Some(anchor) = self.select_anchor else {
            self.set_single_selection(to_idx);
            return;
        };
        let Some(a) = visible.iter().position(|&i| i == anchor) else {
            self.set_single_selection(to_idx);
            return;
        };
        let Some(b) = visible.iter().position(|&i| i == to_idx) else {
            return;
        };
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        self.selected.clear();
        for &idx in &visible[lo..=hi] {
            self.selected.insert(idx);
        }
        self.active = Some(to_idx);
        self.sync_editor_from_active();
    }

    fn sync_editor_from_active(&mut self) {
        let Some(idx) = self.active else {
            self.drives_edit.clear();
            self.paths_edit.clear();
            self.gpu_edit.clear();
            self.payload_preview.clear();
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx) else {
            self.active = None;
            self.selected.remove(&idx);
            return;
        };
        if let Some(f) = worker.worker_types.flamenco.as_ref() {
            self.drives_edit = list_to_lines(&f.network_drives);
            self.paths_edit = list_to_lines(&f.network_paths);
        } else {
            self.drives_edit.clear();
            self.paths_edit.clear();
        }
        if let Some(s) = worker.worker_types.sheepit.as_ref() {
            self.gpu_edit = s.gpu.clone();
        } else {
            self.gpu_edit.clear();
        }
        self.refresh_payload_preview();
    }

    fn apply_editor_to_active(&mut self) {
        self.prefs.global_settings.sheepit_jar_urls = lines_to_list(&self.jar_urls_edit);

        let Some(idx) = self.active else {
            return;
        };
        let Some(worker) = self.prefs.workers.get_mut(idx) else {
            return;
        };
        if worker.worker_types.flamenco.is_some() {
            let flamenco = flamenco::ensure_flamenco(worker);
            flamenco.network_drives = lines_to_list(&self.drives_edit);
            flamenco.network_paths = lines_to_list(&self.paths_edit);
        }
        if worker.worker_types.sheepit.is_some() {
            let sheepit = sheepit::ensure_sheepit(worker);
            sheepit.gpu = self.gpu_edit.trim().to_string();
        }
    }

    fn active_supports_mode(&self) -> bool {
        let Some(idx) = self.active else {
            return false;
        };
        let Some(worker) = self.prefs.workers.get(idx) else {
            return false;
        };
        match self.operation_mode {
            OperationMode::SheepIt => sheepit::is_sheepit_worker(worker),
            OperationMode::Flamenco => flamenco::is_flamenco_worker(worker),
        }
    }

    fn refresh_payload_preview(&mut self) {
        self.apply_editor_to_active();
        let Some(idx) = self.active else {
            self.payload_preview.clear();
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx) else {
            self.payload_preview.clear();
            return;
        };

        match self.operation_mode {
            OperationMode::Flamenco => match flamenco::build_payload(worker, &self.prefs.global_settings)
            {
                Ok(script) => {
                    self.payload_preview = script;
                }
                Err(FlamencoError::NotConfigured) => {
                    self.payload_preview.clear();
                    self.status = format!(
                        "Worker '{}' does not have Flamenco configured.",
                        worker.name
                    );
                }
                Err(e) => {
                    self.payload_preview.clear();
                    self.status = format!("Flamenco payload: {e}");
                }
            },
            OperationMode::SheepIt => match sheepit::build_payload(worker, &self.prefs.global_settings)
            {
                Ok(script) => {
                    self.payload_preview = script;
                }
                Err(SheepItError::NotConfigured) => {
                    self.payload_preview.clear();
                    self.status = format!(
                        "Worker '{}' does not have SheepIt configured.",
                        worker.name
                    );
                }
                Err(e) => {
                    self.payload_preview.clear();
                    self.status = format!("SheepIt payload: {e}");
                }
            },
        }
    }

    fn delete_selected_workers(&mut self) {
        if self.selected.is_empty() {
            return;
        }
        self.apply_editor_to_active();
        let mut doomed: Vec<usize> = self.selected.iter().copied().collect();
        doomed.sort_unstable();
        doomed.dedup();
        let count = doomed.len();
        for idx in doomed.into_iter().rev() {
            if idx < self.prefs.workers.len() {
                self.prefs.workers.remove(idx);
            }
        }
        self.selected.clear();
        self.select_anchor = None;
        self.active = None;
        self.drives_edit.clear();
        self.paths_edit.clear();
        self.gpu_edit.clear();
        self.payload_preview.clear();
        self.status = format!(
            "Removed {count} worker{}. Save prefs to persist.",
            if count == 1 { "" } else { "s" }
        );
        // Keep a sensible selection if anything remains in the filter.
        if !self.visible_indices().is_empty() {
            self.select_first_visible();
            self.status = format!(
                "Removed {count} worker{}. Save prefs to persist.",
                if count == 1 { "" } else { "s" }
            );
        }
    }

    fn add_worker_for_mode(&mut self) {
        self.apply_editor_to_active();
        let id = next_worker_id(&self.prefs.workers);
        let mode_name = self.operation_mode.display_name();
        let (sheepit, flamenco) = match self.operation_mode {
            OperationMode::SheepIt => (Some(SheepItConfig::default()), None),
            OperationMode::Flamenco => (None, Some(FlamencoConfig::default())),
        };
        self.prefs.workers.push(WorkerConfig {
            id,
            name: format!("worker-{id}"),
            enabled: true,
            ssh: SshConfig::default(),
            worker_types: WorkerTypeConfig { sheepit, flamenco },
        });
        self.filter = match self.operation_mode {
            OperationMode::SheepIt => FilterTab::SheepIt,
            OperationMode::Flamenco => FilterTab::Flamenco,
        };
        let idx = self.prefs.workers.len() - 1;
        self.set_single_selection(idx);
        self.status = format!("Added {mode_name} worker #{id} (not saved yet).");
    }

    fn save_prefs(&mut self) {
        self.apply_editor_to_active();
        match prefs::save(&self.prefs) {
            Ok(()) => {
                self.status = format!("Saved prefs to {}", self.prefs_path_hint);
                self.refresh_payload_preview();
            }
            Err(e) => self.status = format!("Save failed: {e}"),
        }
    }

    fn handle_worker_click(&mut self, idx: usize, modifiers: egui::Modifiers) {
        if modifiers.shift {
            self.select_visible_range(idx);
        } else if modifiers.command {
            // Ctrl on Windows/Linux, Cmd on macOS (egui maps both to `command` for this).
            self.toggle_selection(idx);
        } else {
            self.set_single_selection(idx);
        }
    }

    fn toggle_operation_mode(&mut self) {
        self.apply_editor_to_active();
        self.operation_mode = self.operation_mode.toggle();
        self.status = format!("Operation mode: {}", self.operation_mode.display_name());
        self.refresh_payload_preview();
    }

    fn ui_worker_list(&mut self, ui: &mut egui::Ui) {
        ui.heading("Workers");
        ui.horizontal(|ui| {
            for (tab, label) in [
                (FilterTab::All, "All"),
                (FilterTab::SheepIt, "SheepIt"),
                (FilterTab::Flamenco, "Flamenco"),
            ] {
                if ui
                    .selectable_value(&mut self.filter, tab, label)
                    .clicked()
                {
                    self.select_first_visible();
                }
            }
        });
        let add_label = format!("Add {} worker", self.operation_mode.display_name());
        if ui.button(add_label).clicked() {
            self.add_worker_for_mode();
        }
        ui.label(
            egui::RichText::new("Ctrl/Cmd+click toggle, Shift+click range, Del remove.")
                .small()
                .weak(),
        );

        ui.add_space(6.0);
        let visible = self.visible_indices();
        let mut clicked: Option<(usize, egui::Modifiers)> = None;
        let mut secondary: Option<usize> = None;
        let mut context_delete = false;

        egui::ScrollArea::vertical()
            .id_salt("worker_list")
            .max_height(280.0)
            .show(ui, |ui| {
                if visible.is_empty() {
                    ui.label("No workers in this filter.");
                    return;
                }
                for idx in visible {
                    let w = &self.prefs.workers[idx];
                    let label = format!(
                        "#{id} {name} [{}]",
                        if w.enabled { "on" } else { "off" },
                        id = w.id,
                        name = w.name,
                    );
                    let selected = self.selected.contains(&idx);
                    let response = ui.selectable_label(selected, label);
                    if response.clicked() {
                        clicked = Some((idx, response.ctx.input(|i| i.modifiers)));
                    }
                    if response.secondary_clicked() {
                        secondary = Some(idx);
                    }
                    response.context_menu(|ui| {
                        if ui.button("Delete").clicked() {
                            context_delete = true;
                            ui.close();
                        }
                    });
                }
            });

        // Right-click on an unselected row selects it before the context menu acts.
        if let Some(idx) = secondary {
            if !self.selected.contains(&idx) {
                self.set_single_selection(idx);
            } else {
                self.active = Some(idx);
                self.sync_editor_from_active();
            }
        }

        if let Some((idx, modifiers)) = clicked {
            self.handle_worker_click(idx, modifiers);
        }

        if context_delete {
            self.delete_selected_workers();
        }

        // Delete key: remove selection when not typing in a text field.
        let wants_text = ui.ctx().egui_wants_keyboard_input();
        let del_pressed = ui.input(|i| i.key_pressed(egui::Key::Delete));
        if del_pressed && !wants_text && !self.selected.is_empty() {
            self.delete_selected_workers();
        }
    }

    fn ui_global_for_mode(&mut self, ui: &mut egui::Ui) {
        match self.operation_mode {
            OperationMode::Flamenco => {
                ui.heading("Flamenco (global)");
                ui.label("Worker install directory on remote hosts:");
                if ui
                    .text_edit_singleline(&mut self.prefs.global_settings.flamenco_worker_path)
                    .changed()
                {
                    self.refresh_payload_preview();
                }
                ui.label("Executable name (empty = flamenco-worker.exe):");
                if ui
                    .text_edit_singleline(&mut self.prefs.global_settings.flamenco_worker_exe)
                    .changed()
                {
                    self.refresh_payload_preview();
                }
            }
            OperationMode::SheepIt => {
                ui.heading("SheepIt (global)");
                ui.label("Username:");
                if ui
                    .text_edit_singleline(&mut self.prefs.global_settings.sheep_it_username)
                    .changed()
                {
                    self.refresh_payload_preview();
                }
                ui.label("Render key:");
                if ui
                    .text_edit_singleline(&mut self.prefs.global_settings.sheep_it_render_key)
                    .changed()
                {
                    self.refresh_payload_preview();
                }
                ui.label("JAR URLs (one per line):");
                if ui
                    .add(
                        egui::TextEdit::multiline(&mut self.jar_urls_edit)
                            .desired_width(f32::INFINITY)
                            .desired_rows(3),
                    )
                    .changed()
                {
                    self.refresh_payload_preview();
                }
            }
        }
    }

    fn ui_worker_detail(&mut self, ui: &mut egui::Ui) {
        ui.heading("Selected worker");
        if self.selected.len() > 1 {
            ui.label(format!(
                "{} workers selected. Editing active worker below.",
                self.selected.len()
            ));
        }

        let Some(idx) = self.active else {
            ui.label("Select or add a worker.");
            return;
        };
        if idx >= self.prefs.workers.len() {
            self.active = None;
            return;
        }

        {
            let worker = &mut self.prefs.workers[idx];
            ui.horizontal(|ui| {
                ui.label("Name");
                ui.text_edit_singleline(&mut worker.name);
            });
            ui.checkbox(&mut worker.enabled, "Enabled");
            ui.horizontal(|ui| {
                ui.label("SSH host");
                ui.text_edit_singleline(&mut worker.ssh.host);
            });
            ui.horizontal(|ui| {
                ui.label("Port");
                ui.add(egui::DragValue::new(&mut worker.ssh.port).range(1..=65535));
            });
            ui.horizontal(|ui| {
                ui.label("SSH args");
                ui.text_edit_singleline(&mut worker.ssh.args);
            });
        }

        ui.add_space(8.0);
        match self.operation_mode {
            OperationMode::Flamenco => {
                let has = self.prefs.workers[idx].worker_types.flamenco.is_some();
                if !has {
                    ui.label("This worker has no Flamenco configuration.");
                    if ui.button("Enable Flamenco on this worker").clicked() {
                        flamenco::ensure_flamenco(&mut self.prefs.workers[idx]);
                        self.sync_editor_from_active();
                    }
                } else {
                    ui.label("Network drives (one per line, e.g. Z:):");
                    if ui
                        .add(
                            egui::TextEdit::multiline(&mut self.drives_edit)
                                .desired_width(f32::INFINITY)
                                .desired_rows(3),
                        )
                        .changed()
                    {
                        self.refresh_payload_preview();
                    }
                    ui.label("Network UNC paths (one per line):");
                    if ui
                        .add(
                            egui::TextEdit::multiline(&mut self.paths_edit)
                                .desired_width(f32::INFINITY)
                                .desired_rows(3),
                        )
                        .changed()
                    {
                        self.refresh_payload_preview();
                    }
                }
            }
            OperationMode::SheepIt => {
                let has = self.prefs.workers[idx].worker_types.sheepit.is_some();
                if !has {
                    ui.label("This worker has no SheepIt configuration.");
                    if ui.button("Enable SheepIt on this worker").clicked() {
                        sheepit::ensure_sheepit(&mut self.prefs.workers[idx]);
                        self.sync_editor_from_active();
                    }
                } else {
                    ui.label("GPU device id (SheepIt -gpu):");
                    if ui.text_edit_singleline(&mut self.gpu_edit).changed() {
                        self.refresh_payload_preview();
                    }
                }
            }
        }

        if ui.button("Refresh payload preview").clicked() {
            self.refresh_payload_preview();
        }
    }

    fn ui_payload(&mut self, ui: &mut egui::Ui) {
        ui.heading(format!(
            "{} payload preview",
            self.operation_mode.display_name()
        ));
        ui.label("Generated locally; Start sends it over SSH under the remote controller.");
        if self.active.is_some() && !self.active_supports_mode() {
            ui.colored_label(
                egui::Color32::from_rgb(200, 140, 40),
                format!(
                    "Active worker is missing {} config.",
                    self.operation_mode.display_name()
                ),
            );
        }
        egui::ScrollArea::both()
            .id_salt("payload_preview")
            .max_height(260.0)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut self.payload_preview)
                        .desired_width(f32::INFINITY)
                        .code_editor()
                        .interactive(false),
                );
            });
    }
}

impl eframe::App for UflApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_jobs(ui.ctx());

        egui::Panel::top("ufl_top").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Unified Farm Launcher");
                ui.separator();
                if ui.button("Save prefs").clicked() {
                    self.save_prefs();
                }
                ui.add_enabled_ui(!self.job_busy, |ui| {
                    if ui.button("Start").on_hover_text("Start active worker for current mode").clicked()
                    {
                        self.start_active_worker();
                    }
                    if ui.button("Stop").on_hover_text("Stop active worker for current mode").clicked()
                    {
                        self.stop_active_worker();
                    }
                    if ui
                        .button("Attach")
                        .on_hover_text("Open interactive SSH log session for current mode")
                        .clicked()
                    {
                        self.attach_active_worker();
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button(self.operation_mode.toolbar_label())
                        .on_hover_text("Toggle SheepIt / Flamenco operation mode")
                        .clicked()
                    {
                        self.toggle_operation_mode();
                    }
                    ui.label(egui::RichText::new(&self.prefs_path_hint).small());
                });
            });
            if self.job_busy {
                ui.spinner();
            }
            if !self.status.is_empty() {
                ui.label(&self.status);
            }
        });

        egui::Panel::left("ufl_workers")
            .default_size(260.0)
            .show(ui, |ui| {
                self.ui_worker_list(ui);
            });

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                self.ui_global_for_mode(ui);
                ui.add_space(12.0);
                ui.separator();
                self.ui_worker_detail(ui);
                ui.add_space(12.0);
                ui.separator();
                self.ui_payload(ui);
            });
        });
    }
}
