//! Unified Farm Launcher desktop shell (egui/eframe; no webview).
//! SheepIt / Flamenco operation mode, payload preview, OpenSSH Start/Stop/Attach/Flamenco ops.

use std::collections::BTreeSet;
use std::io::Write;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use eframe::egui;
use ufl_core::flamenco::{self, FlamencoError, DEFAULT_FLAMENCO_REMOTE_DIR, TASK_TYPE_PRESETS};
use ufl_core::flamenco_deploy;
use ufl_core::prefs::{
    self, default_flamenco_task_types, lines_to_list, list_to_lines, next_worker_id, FlamencoConfig,
    GlobalSettings, OperationMode, Prefs, SheepItConfig, SshConfig, WorkerConfig, WorkerTypeConfig,
};
use ufl_core::sheepit::{self, SheepItError};
use ufl_core::ssh::SshClient;
use ufl_core::worker::{self, WorkerKind};

fn main() -> eframe::Result<()> {
    // Keep panics and UI errors visible in `cargo run` / debug terminals.
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        eprintln!("[UFL] PANIC: {info}");
        let _ = std::io::stderr().flush();
        prev(info);
    }));
    eprintln!("[UFL] starting (errors stream to stderr)");
    let _ = std::io::stderr().flush();

    let result = eframe::run_native(
        "Unified Farm Launcher",
        native_options(),
        Box::new(|_cc| Ok(Box::new(UflApp::new()))),
    );
    if let Err(ref e) = result {
        eprintln!("[UFL] ERROR: eframe exited: {e}");
        let _ = std::io::stderr().flush();
    }
    result
}

/// Write a line to stderr and flush so `cargo run` shows it immediately.
fn log_stderr(kind: &str, msg: &str) {
    eprintln!("[UFL] {kind}: {msg}");
    let _ = std::io::stderr().flush();
}

fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 720.0])
            .with_title("Unified Farm Launcher"),
        ..Default::default()
    }
}

/// UI helpers for persisted [`OperationMode`].
trait OperationModeUi {
    fn toggle(self) -> Self;
    fn display_name(self) -> &'static str;
    fn toolbar_label(self) -> &'static str;
    fn worker_kind(self) -> WorkerKind;
}

impl OperationModeUi for OperationMode {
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

/// Background Start/Stop/Attach / Flamenco deploy result for the UI thread.
enum JobEvent {
    StartOk { name: String, mode: String },
    StopOk { name: String, mode: String },
    AttachOk { name: String, mode: String },
    DeployBinariesOk { name: String, detail: String },
    DeployYamlOk { name: String },
    ReviveOk { name: String },
    Failed { action: String, detail: String },
}

/// SheepIt GPU presets from Avalonia WorkerEditWindow (custom values still allowed).
const GPU_PRESETS: &[&str] = &["OPTIX_0", "CUDA_0", "OPENCL_0"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    SheepIt,
    Flamenco,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerEditTab {
    Basic,
    SheepIt,
    Flamenco,
}

/// Draft for Avalonia Global Settings modal.
#[derive(Debug, Clone)]
struct SettingsDraft {
    tab: SettingsTab,
    sheep_it_username: String,
    sheep_it_render_key: String,
    render_key_visible: bool,
    jar_urls_edit: String,
    flamenco_install_root: String,
    flamenco_worker_path: String,
    flamenco_worker_exe: String,
    flamenco_manager_url: String,
    flamenco_task_types: Vec<String>,
    flamenco_task_type_input: String,
}

impl SettingsDraft {
    fn from_prefs(prefs: &Prefs) -> Self {
        Self {
            tab: SettingsTab::SheepIt,
            sheep_it_username: prefs.global_settings.sheep_it_username.clone(),
            sheep_it_render_key: prefs.global_settings.sheep_it_render_key.clone(),
            render_key_visible: false,
            jar_urls_edit: list_to_lines(&prefs.global_settings.sheepit_jar_urls),
            flamenco_install_root: prefs.global_settings.flamenco_install_root.clone(),
            flamenco_worker_path: prefs.global_settings.flamenco_worker_path.clone(),
            flamenco_worker_exe: prefs.global_settings.flamenco_worker_exe.clone(),
            flamenco_manager_url: prefs.global_settings.flamenco_manager_url.clone(),
            flamenco_task_types: prefs.global_settings.flamenco_task_types.clone(),
            flamenco_task_type_input: String::new(),
        }
    }

    fn into_global_settings(self) -> GlobalSettings {
        GlobalSettings {
            sheepit_jar_urls: lines_to_list(&self.jar_urls_edit),
            sheep_it_username: self.sheep_it_username,
            sheep_it_render_key: self.sheep_it_render_key,
            flamenco_worker_path: self.flamenco_worker_path,
            flamenco_worker_exe: self.flamenco_worker_exe,
            flamenco_install_root: self.flamenco_install_root,
            flamenco_manager_url: self.flamenco_manager_url,
            flamenco_task_types: self.flamenco_task_types,
        }
    }

    fn toggle_task_type(&mut self, ty: &str) {
        if let Some(i) = self.flamenco_task_types.iter().position(|t| t == ty) {
            self.flamenco_task_types.remove(i);
        } else {
            self.flamenco_task_types.push(ty.to_string());
        }
    }
}

/// Draft for Avalonia Add/Edit Worker modal.
#[derive(Debug, Clone)]
struct WorkerEditDraft {
    is_new: bool,
    /// Index into `prefs.workers` when editing; unused for add.
    edit_index: Option<usize>,
    tab: WorkerEditTab,
    id: i32,
    name: String,
    enabled: bool,
    ssh_host: String,
    ssh_port: u16,
    ssh_args: String,
    has_sheepit: bool,
    sheepit_gpu: String,
    has_flamenco: bool,
    flamenco_install_dir: String,
    flamenco_manager_url: String,
    task_types: Vec<String>,
    task_type_input: String,
    network_drives: Vec<String>,
    network_paths: Vec<String>,
    drive_input: String,
    path_input: String,
    selected_drive: Option<usize>,
    selected_path: Option<usize>,
    /// Inline validation message shown in the modal.
    error: String,
}

impl WorkerEditDraft {
    /// New worker in the shared pool; both backends enabled (mode only affects Start/setup).
    fn for_new(prefs: &Prefs) -> Self {
        let id = next_worker_id(&prefs.workers);
        Self {
            is_new: true,
            edit_index: None,
            tab: WorkerEditTab::Basic,
            id,
            name: format!("worker-{id}"),
            enabled: true,
            ssh_host: String::new(),
            ssh_port: 22,
            ssh_args: String::new(),
            has_sheepit: true,
            sheepit_gpu: "OPTIX_0".into(),
            has_flamenco: true,
            flamenco_install_dir: String::new(),
            flamenco_manager_url: String::new(),
            task_types: prefs.global_settings.flamenco_task_types.clone(),
            task_type_input: String::new(),
            network_drives: Vec::new(),
            network_paths: Vec::new(),
            drive_input: String::new(),
            path_input: String::new(),
            selected_drive: None,
            selected_path: None,
            error: String::new(),
        }
    }

    fn from_worker(idx: usize, worker: &WorkerConfig) -> Self {
        let has_sheepit = worker.worker_types.sheepit.is_some();
        let sheepit_gpu = worker
            .worker_types
            .sheepit
            .as_ref()
            .map(|s| {
                if s.gpu.trim().is_empty() {
                    "OPTIX_0".into()
                } else {
                    s.gpu.clone()
                }
            })
            .unwrap_or_else(|| "OPTIX_0".into());
        let flamenco = worker.worker_types.flamenco.as_ref();
        let network_drives = flamenco
            .map(|f| f.network_drives.clone())
            .unwrap_or_default();
        let network_paths = flamenco
            .map(|f| f.network_paths.clone())
            .unwrap_or_default();
        let flamenco_install_dir = flamenco
            .map(|f| f.install_dir.clone())
            .unwrap_or_default();
        let flamenco_manager_url = flamenco
            .map(|f| f.manager_url.clone())
            .unwrap_or_default();
        let task_types = flamenco.map(|f| f.task_types.clone()).unwrap_or_default();
        Self {
            is_new: false,
            edit_index: Some(idx),
            tab: WorkerEditTab::Basic,
            id: worker.id,
            name: worker.name.clone(),
            enabled: worker.enabled,
            ssh_host: worker.ssh.host.clone(),
            ssh_port: worker.ssh.port,
            ssh_args: worker.ssh.args.clone(),
            has_sheepit,
            sheepit_gpu,
            has_flamenco: flamenco.is_some(),
            flamenco_install_dir,
            flamenco_manager_url,
            task_types,
            task_type_input: String::new(),
            network_drives,
            network_paths,
            drive_input: String::new(),
            path_input: String::new(),
            selected_drive: None,
            selected_path: None,
            error: String::new(),
        }
    }

    fn to_worker_config(&self) -> WorkerConfig {
        WorkerConfig {
            id: self.id,
            name: self.name.trim().to_string(),
            enabled: self.enabled,
            ssh: SshConfig {
                host: self.ssh_host.clone(),
                port: self.ssh_port,
                args: self.ssh_args.clone(),
            },
            worker_types: WorkerTypeConfig {
                sheepit: if self.has_sheepit {
                    Some(SheepItConfig {
                        gpu: self.sheepit_gpu.clone(),
                    })
                } else {
                    None
                },
                flamenco: if self.has_flamenco {
                    Some(FlamencoConfig {
                        network_drives: self.network_drives.clone(),
                        network_paths: self.network_paths.clone(),
                        install_dir: self.flamenco_install_dir.trim().to_string(),
                        manager_url: self.flamenco_manager_url.trim().to_string(),
                        task_types: self.task_types.clone(),
                    })
                } else {
                    None
                },
            },
        }
    }

    fn toggle_task_type(&mut self, ty: &str) {
        if let Some(i) = self.task_types.iter().position(|t| t == ty) {
            self.task_types.remove(i);
        } else {
            self.task_types.push(ty.to_string());
        }
    }
}

#[derive(Debug, Clone)]
enum DialogKind {
    Settings(SettingsDraft),
    WorkerEdit(WorkerEditDraft),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogAction {
    Continue,
    Cancel,
    Ok,
}

struct UflApp {
    prefs: Prefs,
    /// Set when prefs mutate; flushed by [`Self::autosave_prefs`].
    prefs_dirty: bool,
    operation_mode: OperationMode,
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
    /// Avalonia Settings / Add / Edit Worker modal (None when closed).
    dialog: Option<DialogKind>,
}

impl UflApp {
    fn new() -> Self {
        let prefs = prefs::load();
        let _ = prefs::ensure_logs_dir();
        let jar_urls_edit = list_to_lines(&prefs.global_settings.sheepit_jar_urls);
        let (job_tx, job_rx) = mpsc::channel();
        let operation_mode = prefs.operation_mode;
        let mut app = Self {
            prefs,
            prefs_dirty: false,
            operation_mode,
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
            dialog: None,
        };
        app.select_first_visible();
        app
    }

    /// Update the status line and mirror to stderr (errors get an ERROR: prefix).
    fn set_status(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        let lower = msg.to_ascii_lowercase();
        let is_error = lower.contains("fail")
            || lower.contains("error")
            || lower.contains("unable")
            || lower.contains("empty")
            || lower.contains("does not have")
            || lower.contains("required")
            || lower.contains("missing")
            || lower.contains("select a worker");
        if is_error {
            log_stderr("ERROR", &msg);
        } else if !msg.is_empty() {
            log_stderr("info", &msg);
        }
        self.status = msg;
    }

    fn open_settings(&mut self) {
        self.apply_editor_to_active();
        self.dialog = Some(DialogKind::Settings(SettingsDraft::from_prefs(&self.prefs)));
    }

    fn open_add_worker(&mut self) {
        self.apply_editor_to_active();
        self.dialog = Some(DialogKind::WorkerEdit(WorkerEditDraft::for_new(&self.prefs)));
    }

    fn open_edit_worker(&mut self) {
        self.apply_editor_to_active();
        let Some(idx) = self.active else {
            self.set_status("Select a worker to edit.");
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx).cloned() else {
            return;
        };
        self.dialog = Some(DialogKind::WorkerEdit(WorkerEditDraft::from_worker(
            idx, &worker,
        )));
    }

    fn open_edit_worker_at(&mut self, idx: usize) {
        self.apply_editor_to_active();
        let Some(worker) = self.prefs.workers.get(idx).cloned() else {
            return;
        };
        if !self.selected.contains(&idx) {
            self.set_single_selection(idx);
        } else {
            self.active = Some(idx);
            self.sync_editor_from_active();
        }
        self.dialog = Some(DialogKind::WorkerEdit(WorkerEditDraft::from_worker(
            idx, &worker,
        )));
    }

    fn apply_settings_ok(&mut self, draft: SettingsDraft) {
        self.prefs.global_settings = draft.into_global_settings();
        self.jar_urls_edit = list_to_lines(&self.prefs.global_settings.sheepit_jar_urls);
        self.mark_prefs_dirty();
        self.autosave_prefs();
        self.refresh_payload_preview();
        if !self.prefs_dirty {
            self.set_status("Settings saved.");
        }
    }

    fn apply_worker_edit_ok(&mut self, draft: WorkerEditDraft) {
        let worker = draft.to_worker_config();
        let name = worker.name.clone();
        let id = worker.id;
        let idx = if draft.is_new {
            self.prefs.workers.push(worker);
            self.prefs.workers.len() - 1
        } else if let Some(idx) = draft.edit_index {
            if idx < self.prefs.workers.len() {
                self.prefs.workers[idx] = worker;
                idx
            } else {
                return;
            }
        } else {
            return;
        };
        // Select without apply_editor_to_active so stale inline buffers do not overwrite the draft.
        self.selected.clear();
        self.selected.insert(idx);
        self.select_anchor = Some(idx);
        self.active = Some(idx);
        self.sync_editor_from_active();
        self.mark_prefs_dirty();
        self.autosave_prefs();
        self.refresh_payload_preview();
        if !self.prefs_dirty {
            self.set_status(format!("Saved worker '{name}' (#{id})."));
        }
    }

    fn show_dialogs(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let mut action = DialogAction::Continue;
        match dialog {
            DialogKind::Settings(draft) => {
                let modal = egui::Modal::new(egui::Id::unique("ufl_settings")).show(ctx, |ui| {
                        ui.set_min_width(420.0);
                        ui.heading("Global Settings");
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut draft.tab, SettingsTab::SheepIt, "SheepIt");
                            ui.selectable_value(&mut draft.tab, SettingsTab::Flamenco, "Flamenco");
                        });
                        ui.separator();
                        match draft.tab {
                            SettingsTab::SheepIt => {
                                ui.label("Username:");
                                ui.text_edit_singleline(&mut draft.sheep_it_username);
                                ui.add_space(6.0);
                                ui.label("Render key:");
                                ui.horizontal(|ui| {
                                    let edit =
                                        egui::TextEdit::singleline(&mut draft.sheep_it_render_key)
                                            .password(!draft.render_key_visible)
                                            .desired_width(280.0);
                                    ui.add(edit);
                                    let tip = if draft.render_key_visible {
                                        "Hide render key"
                                    } else {
                                        "Show render key"
                                    };
                                    let label =
                                        if draft.render_key_visible { "Hide" } else { "Show" };
                                    if ui.button(label).on_hover_text(tip).clicked() {
                                        draft.render_key_visible = !draft.render_key_visible;
                                    }
                                });
                                ui.add_space(6.0);
                                ui.label("JAR URLs (one per line):");
                                ui.add(
                                    egui::TextEdit::multiline(&mut draft.jar_urls_edit)
                                        .desired_width(f32::INFINITY)
                                        .desired_rows(4),
                                );
                            }
                            SettingsTab::Flamenco => {
                                ui.label("Install root (control PC; source for Deploy binaries):");
                                ui.text_edit_singleline(&mut draft.flamenco_install_root);
                                ui.add_space(6.0);
                                ui.label(format!(
                                    "Default remote install/cwd (empty = {DEFAULT_FLAMENCO_REMOTE_DIR}):"
                                ));
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.flamenco_worker_path)
                                        .hint_text(DEFAULT_FLAMENCO_REMOTE_DIR),
                                );
                                ui.add_space(6.0);
                                ui.label("Executable name (empty = flamenco-worker.exe):");
                                ui.text_edit_singleline(&mut draft.flamenco_worker_exe);
                                ui.add_space(6.0);
                                ui.label("Default Manager URL:");
                                ui.text_edit_singleline(&mut draft.flamenco_manager_url);
                                ui.add_space(6.0);
                                ui.label("Default task_types (used when a worker list is empty):");
                                ui.horizontal_wrapped(|ui| {
                                    for preset in TASK_TYPE_PRESETS {
                                        let on =
                                            draft.flamenco_task_types.iter().any(|t| t == preset);
                                        if ui.selectable_label(on, *preset).clicked() {
                                            draft.toggle_task_type(preset);
                                        }
                                    }
                                });
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(
                                            &mut draft.flamenco_task_type_input,
                                        )
                                        .desired_width(160.0)
                                        .hint_text("custom type"),
                                    );
                                    if ui.button("Add type").clicked() {
                                        let t = draft.flamenco_task_type_input.trim().to_string();
                                        if !t.is_empty()
                                            && !draft.flamenco_task_types.iter().any(|x| x == &t)
                                        {
                                            draft.flamenco_task_types.push(t);
                                            draft.flamenco_task_type_input.clear();
                                        }
                                    }
                                    if ui.button("Reset defaults").clicked() {
                                        draft.flamenco_task_types = default_flamenco_task_types();
                                    }
                                });
                                if !draft.flamenco_task_types.is_empty() {
                                    ui.label(format!(
                                        "Selected: {}",
                                        draft.flamenco_task_types.join(", ")
                                    ));
                                }
                            }
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action = DialogAction::Cancel;
                            }
                            if ui.button("OK").clicked() {
                                action = DialogAction::Ok;
                            }
                        });
                    });
                if modal.should_close() && action == DialogAction::Continue {
                    action = DialogAction::Cancel;
                }
            }
            DialogKind::WorkerEdit(draft) => {
                let title = if draft.is_new {
                    "Add Worker"
                } else {
                    "Edit Worker"
                };
                let modal = egui::Modal::new(egui::Id::unique("ufl_worker_edit")).show(ctx, |ui| {
                    ui.set_min_width(480.0);
                    ui.set_max_height(520.0);
                    ui.heading(title);
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut draft.tab, WorkerEditTab::Basic, "Basic Info");
                        ui.selectable_value(&mut draft.tab, WorkerEditTab::SheepIt, "SheepIt");
                        ui.selectable_value(&mut draft.tab, WorkerEditTab::Flamenco, "Flamenco");
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("worker_edit_body")
                        .max_height(400.0)
                        .show(ui, |ui| match draft.tab {
                            WorkerEditTab::Basic => {
                                if !draft.is_new {
                                    ui.label(format!("Id: {}", draft.id));
                                }
                                ui.label("Worker name:");
                                ui.text_edit_singleline(&mut draft.name);
                                ui.checkbox(&mut draft.enabled, "Enabled");
                                ui.add_space(6.0);
                                ui.label("SSH host:");
                                ui.text_edit_singleline(&mut draft.ssh_host);
                                ui.label("SSH port:");
                                ui.add(egui::DragValue::new(&mut draft.ssh_port).range(1..=65535));
                                ui.label("SSH args:");
                                ui.text_edit_singleline(&mut draft.ssh_args);
                            }
                            WorkerEditTab::SheepIt => {
                                ui.checkbox(&mut draft.has_sheepit, "Enable SheepIt Worker");
                                if draft.has_sheepit {
                                    ui.label("GPU:");
                                    ui.horizontal(|ui| {
                                        egui::ComboBox::from_id_salt("gpu_preset")
                                            .selected_text(&draft.sheepit_gpu)
                                            .show_ui(ui, |ui| {
                                                for preset in GPU_PRESETS {
                                                    ui.selectable_value(
                                                        &mut draft.sheepit_gpu,
                                                        (*preset).to_string(),
                                                        *preset,
                                                    );
                                                }
                                            });
                                        ui.text_edit_singleline(&mut draft.sheepit_gpu);
                                    });
                                    ui.label(
                                        egui::RichText::new(
                                            "Username and Render Key are configured in Global Settings.",
                                        )
                                        .small()
                                        .weak(),
                                    );
                                }
                            }
                            WorkerEditTab::Flamenco => {
                                ui.checkbox(&mut draft.has_flamenco, "Enable Flamenco Worker");
                                if draft.has_flamenco {
                                    ui.label("Install dir override (empty = Settings default):");
                                    ui.add(
                                        egui::TextEdit::singleline(
                                            &mut draft.flamenco_install_dir,
                                        )
                                        .hint_text(DEFAULT_FLAMENCO_REMOTE_DIR),
                                    );
                                    ui.label("Manager URL override (empty = Settings default):");
                                    ui.text_edit_singleline(&mut draft.flamenco_manager_url);
                                    ui.add_space(4.0);
                                    ui.label("task_types:");
                                    ui.horizontal_wrapped(|ui| {
                                        for preset in TASK_TYPE_PRESETS {
                                            let on = draft.task_types.iter().any(|t| t == preset);
                                            if ui.selectable_label(on, *preset).clicked() {
                                                draft.toggle_task_type(preset);
                                            }
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut draft.task_type_input)
                                                .desired_width(160.0)
                                                .hint_text("custom type"),
                                        );
                                        if ui.button("Add type").clicked() {
                                            let t = draft.task_type_input.trim().to_string();
                                            if !t.is_empty()
                                                && !draft.task_types.iter().any(|x| x == &t)
                                            {
                                                draft.task_types.push(t);
                                                draft.task_type_input.clear();
                                            }
                                        }
                                    });
                                    if !draft.task_types.is_empty() {
                                        ui.label(format!(
                                            "Selected: {}",
                                            draft.task_types.join(", ")
                                        ));
                                    }
                                    ui.add_space(4.0);
                                    ui.label("Network drives:");
                                    Self::ui_string_list(
                                        ui,
                                        &mut draft.network_drives,
                                        &mut draft.drive_input,
                                        &mut draft.selected_drive,
                                        "drive_list",
                                    );
                                    ui.add_space(6.0);
                                    ui.label("Network paths:");
                                    Self::ui_string_list(
                                        ui,
                                        &mut draft.network_paths,
                                        &mut draft.path_input,
                                        &mut draft.selected_path,
                                        "path_list",
                                    );
                                }
                            }
                        });
                    if !draft.error.is_empty() {
                        ui.colored_label(egui::Color32::from_rgb(200, 80, 80), &draft.error);
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            action = DialogAction::Cancel;
                        }
                        if ui.button("OK").clicked() {
                            if draft.name.trim().is_empty() {
                                draft.error = "Worker name is required.".into();
                            } else {
                                draft.error.clear();
                                action = DialogAction::Ok;
                            }
                        }
                    });
                });
                if modal.should_close() && action == DialogAction::Continue {
                    action = DialogAction::Cancel;
                }
            }
        }

        match action {
            DialogAction::Continue => {}
            DialogAction::Cancel => {
                self.dialog = None;
            }
            DialogAction::Ok => match self.dialog.take() {
                Some(DialogKind::Settings(draft)) => self.apply_settings_ok(draft),
                Some(DialogKind::WorkerEdit(draft)) => self.apply_worker_edit_ok(draft),
                None => {}
            },
        }
    }

    /// Editable string list with Add / Remove (Flamenco drives/paths in Edit dialog).
    fn ui_string_list(
        ui: &mut egui::Ui,
        items: &mut Vec<String>,
        input: &mut String,
        selected: &mut Option<usize>,
        id_salt: &str,
    ) {
        egui::ScrollArea::vertical()
            .id_salt(id_salt)
            .max_height(100.0)
            .show(ui, |ui| {
                if items.is_empty() {
                    ui.label(egui::RichText::new("(empty)").weak());
                }
                let mut clicked = None;
                for (i, item) in items.iter().enumerate() {
                    if ui
                        .selectable_label(*selected == Some(i), item)
                        .clicked()
                    {
                        clicked = Some(i);
                    }
                }
                if let Some(i) = clicked {
                    *selected = Some(i);
                }
            });
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(input)
                    .desired_width(220.0)
                    .hint_text("Add…"),
            );
            if ui.button("Add").clicked() {
                let value = input.trim().to_string();
                if !value.is_empty() {
                    items.push(value);
                    input.clear();
                    *selected = Some(items.len().saturating_sub(1));
                }
            }
            if ui.button("Remove").clicked() {
                if let Some(i) = *selected {
                    if i < items.len() {
                        items.remove(i);
                        *selected = None;
                    }
                }
            }
        });
    }

    fn poll_jobs(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.job_rx.try_recv() {
            self.job_busy = false;
            match ev {
                JobEvent::StartOk { name, mode } => {
                    self.set_status(format!("Worker '{name}' ({mode}) started successfully."));
                }
                JobEvent::StopOk { name, mode } => {
                    self.set_status(format!("Stop command sent to worker '{name}' ({mode})."));
                }
                JobEvent::AttachOk { name, mode } => {
                    self.set_status(format!("Attach session started for '{name}' ({mode})."));
                }
                JobEvent::DeployBinariesOk { name, detail } => {
                    self.set_status(format!("Deployed Flamenco binaries to '{name}': {detail}"));
                }
                JobEvent::DeployYamlOk { name } => {
                    self.set_status(format!("Deployed flamenco-worker.yaml to '{name}'."));
                }
                JobEvent::ReviveOk { name } => {
                    self.set_status(format!("Revived Flamenco worker '{name}'."));
                }
                JobEvent::Failed { action, detail } => {
                    self.set_status(format!("Failed to {action} worker: {detail}"));
                }
            }
        }
        if self.job_busy {
            ctx.request_repaint();
        }
    }

    fn start_active_worker(&mut self) {
        if self.job_busy {
            self.set_status("A remote job is already running.");
            return;
        }
        self.apply_editor_to_active();
        let Some(idx) = self.active else {
            self.set_status("Select a worker to start.");
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx).cloned() else {
            return;
        };
        let kind = self.operation_mode.worker_kind();
        let mode_name = self.operation_mode.display_name().to_string();
        if !self.active_supports_mode() {
            self.set_status(format!(
                "Worker '{}' does not have {mode_name} configured.",
                worker.name
            ));
            return;
        }
        if worker.ssh.host.trim().is_empty() {
            self.set_status("SSH host is empty.");
            return;
        }
        let global = self.prefs.global_settings.clone();
        let tx = self.job_tx.clone();
        self.job_busy = true;
        self.set_status(format!("Starting {} on '{}'...", mode_name, worker.name));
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
            self.set_status("A remote job is already running.");
            return;
        }
        self.apply_editor_to_active();
        let Some(idx) = self.active else {
            self.set_status("Select a worker to stop.");
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx).cloned() else {
            return;
        };
        let kind = self.operation_mode.worker_kind();
        let mode_name = self.operation_mode.display_name().to_string();
        if !self.active_supports_mode() {
            self.set_status(format!(
                "Worker '{}' does not have {mode_name} configured.",
                worker.name
            ));
            return;
        }
        if worker.ssh.host.trim().is_empty() {
            self.set_status("SSH host is empty.");
            return;
        }
        let tx = self.job_tx.clone();
        self.job_busy = true;
        self.set_status(format!("Stopping {} on '{}'...", mode_name, worker.name));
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
            self.set_status("A remote job is already running.");
            return;
        }
        self.apply_editor_to_active();
        let Some(idx) = self.active else {
            self.set_status("Select a worker to attach.");
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx).cloned() else {
            return;
        };
        let kind = self.operation_mode.worker_kind();
        let mode_name = self.operation_mode.display_name().to_string();
        if !self.active_supports_mode() {
            self.set_status(format!(
                "Worker '{}' does not have {mode_name} configured.",
                worker.name
            ));
            return;
        }
        if worker.ssh.host.trim().is_empty() {
            self.set_status("SSH host is empty.");
            return;
        }
        let tx = self.job_tx.clone();
        self.job_busy = true;
        self.set_status(format!("Attaching to {} on '{}'...", mode_name, worker.name));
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

    /// Shared gates for Flamenco-only remote ops (deploy / revive).
    fn prepare_flamenco_job(&mut self, action: &str) -> Option<(WorkerConfig, GlobalSettings)> {
        if self.job_busy {
            self.set_status("A remote job is already running.");
            return None;
        }
        self.apply_editor_to_active();
        let Some(idx) = self.active else {
            self.set_status(format!("Select a worker to {action}."));
            return None;
        };
        let Some(worker) = self.prefs.workers.get(idx).cloned() else {
            return None;
        };
        if !flamenco::is_flamenco_worker(&worker) {
            self.set_status(format!("Worker '{}' does not have Flamenco configured.", worker.name));
            return None;
        }
        if worker.ssh.host.trim().is_empty() {
            self.set_status("SSH host is empty.");
            return None;
        }
        Some((worker, self.prefs.global_settings.clone()))
    }

    fn deploy_flamenco_binaries_active(&mut self) {
        let Some((worker, global)) = self.prepare_flamenco_job("deploy binaries") else {
            return;
        };
        let tx = self.job_tx.clone();
        self.job_busy = true;
        self.set_status(format!("Deploying Flamenco binaries to '{}'...", worker.name));
        thread::spawn(move || {
            let ssh = SshClient::new();
            let result = flamenco_deploy::deploy_flamenco_binaries(&ssh, &worker, &global);
            let _ = tx.send(match result {
                Ok(detail) => JobEvent::DeployBinariesOk {
                    name: worker.name,
                    detail,
                },
                Err(e) => JobEvent::Failed {
                    action: "deploy binaries for".into(),
                    detail: e.to_string(),
                },
            });
        });
    }

    fn deploy_flamenco_yaml_active(&mut self) {
        let Some((worker, global)) = self.prepare_flamenco_job("deploy YAML") else {
            return;
        };
        let tx = self.job_tx.clone();
        self.job_busy = true;
        self.set_status(format!("Deploying flamenco-worker.yaml to '{}'...", worker.name));
        thread::spawn(move || {
            let ssh = SshClient::new();
            let result = flamenco_deploy::deploy_flamenco_yaml(&ssh, &worker, &global);
            let _ = tx.send(match result {
                Ok(()) => JobEvent::DeployYamlOk {
                    name: worker.name,
                },
                Err(e) => JobEvent::Failed {
                    action: "deploy YAML for".into(),
                    detail: e.to_string(),
                },
            });
        });
    }

    fn revive_flamenco_active(&mut self) {
        let Some((worker, global)) = self.prepare_flamenco_job("revive") else {
            return;
        };
        let tx = self.job_tx.clone();
        self.job_busy = true;
        self.set_status(format!("Reviving Flamenco worker '{}'...", worker.name));
        thread::spawn(move || {
            let ssh = SshClient::new();
            let result = flamenco_deploy::revive_flamenco_worker(&ssh, &worker, &global);
            let _ = tx.send(match result {
                Ok(()) => JobEvent::ReviveOk {
                    name: worker.name,
                },
                Err(e) => JobEvent::Failed {
                    action: "revive".into(),
                    detail: e.to_string(),
                },
            });
        });
    }

    /// Shared worker pool indices (no SheepIt/Flamenco list filter).
    fn visible_indices(&self) -> Vec<usize> {
        (0..self.prefs.workers.len()).collect()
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
                    self.set_status(format!(
                        "Worker '{}' does not have Flamenco configured.",
                        worker.name
                    ));
                }
                Err(e) => {
                    self.payload_preview.clear();
                    self.set_status(format!("Flamenco payload: {e}"));
                }
            },
            OperationMode::SheepIt => match sheepit::build_payload(worker, &self.prefs.global_settings)
            {
                Ok(script) => {
                    self.payload_preview = script;
                }
                Err(SheepItError::NotConfigured) => {
                    self.payload_preview.clear();
                    self.set_status(format!(
                        "Worker '{}' does not have SheepIt configured.",
                        worker.name
                    ));
                }
                Err(e) => {
                    self.payload_preview.clear();
                    self.set_status(format!("SheepIt payload: {e}"));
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
        self.mark_prefs_dirty();
        self.autosave_prefs();
        self.set_status(format!(
            "Removed {count} worker{}.",
            if count == 1 { "" } else { "s" }
        ));
        if !self.prefs.workers.is_empty() {
            self.select_first_visible();
        }
    }

    fn mark_prefs_dirty(&mut self) {
        self.prefs_dirty = true;
    }

    /// Write prefs when dirty. Quiet on success; status line only on failure.
    fn autosave_prefs(&mut self) {
        if !self.prefs_dirty {
            return;
        }
        self.apply_editor_to_active();
        match prefs::save(&self.prefs) {
            Ok(()) => {
                self.prefs_dirty = false;
            }
            Err(e) => self.set_status(format!("Autosave failed: {e}")),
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
        self.prefs.operation_mode = self.operation_mode;
        self.mark_prefs_dirty();
        self.autosave_prefs();
        self.set_status(format!("Operation mode: {}.", self.operation_mode.display_name()));
        self.refresh_payload_preview();
    }

    fn ui_worker_list(&mut self, ui: &mut egui::Ui) {
        ui.heading("Workers");
        ui.horizontal(|ui| {
            if ui.button("Add worker").clicked() {
                self.open_add_worker();
            }
            if ui
                .add_enabled(self.active.is_some(), egui::Button::new("Edit"))
                .on_hover_text("Edit selected worker")
                .clicked()
            {
                self.open_edit_worker();
            }
        });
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
        let mut context_edit: Option<usize> = None;

        egui::ScrollArea::vertical()
            .id_salt("worker_list")
            .max_height(280.0)
            .show(ui, |ui| {
                if visible.is_empty() {
                    ui.label("No workers yet.");
                    return;
                }
                for idx in visible {
                    let w = &self.prefs.workers[idx];
                    let mut caps = Vec::new();
                    if sheepit::is_sheepit_worker(w) {
                        caps.push("S");
                    }
                    if flamenco::is_flamenco_worker(w) {
                        caps.push("F");
                    }
                    let caps = if caps.is_empty() {
                        "-".to_string()
                    } else {
                        caps.join("")
                    };
                    let label = format!(
                        "#{id} {name} [{caps}|{on}]",
                        id = w.id,
                        name = w.name,
                        on = if w.enabled { "on" } else { "off" },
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
                        if ui.button("Edit").clicked() {
                            context_edit = Some(idx);
                            ui.close();
                        }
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

        if let Some(idx) = context_edit {
            self.open_edit_worker_at(idx);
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
                ui.label("Install root (control PC):");
                if ui
                    .text_edit_singleline(&mut self.prefs.global_settings.flamenco_install_root)
                    .changed()
                {
                    self.mark_prefs_dirty();
                    self.refresh_payload_preview();
                }
                ui.label(format!(
                    "Default remote install/cwd (empty = {DEFAULT_FLAMENCO_REMOTE_DIR}):"
                ));
                if ui
                    .add(
                        egui::TextEdit::singleline(
                            &mut self.prefs.global_settings.flamenco_worker_path,
                        )
                        .hint_text(DEFAULT_FLAMENCO_REMOTE_DIR),
                    )
                    .changed()
                {
                    self.mark_prefs_dirty();
                    self.refresh_payload_preview();
                }
                ui.label("Executable name (empty = flamenco-worker.exe):");
                if ui
                    .text_edit_singleline(&mut self.prefs.global_settings.flamenco_worker_exe)
                    .changed()
                {
                    self.mark_prefs_dirty();
                    self.refresh_payload_preview();
                }
                ui.label("Default Manager URL:");
                if ui
                    .text_edit_singleline(&mut self.prefs.global_settings.flamenco_manager_url)
                    .changed()
                {
                    self.mark_prefs_dirty();
                    self.refresh_payload_preview();
                }
                ui.label("Default task_types:");
                ui.label(
                    egui::RichText::new(self.prefs.global_settings.flamenco_task_types.join(", "))
                        .small()
                        .weak(),
                );
            }
            OperationMode::SheepIt => {
                ui.heading("SheepIt (global)");
                ui.label("Username:");
                if ui
                    .text_edit_singleline(&mut self.prefs.global_settings.sheep_it_username)
                    .changed()
                {
                    self.mark_prefs_dirty();
                    self.refresh_payload_preview();
                }
                ui.label("Render key:");
                if ui
                    .text_edit_singleline(&mut self.prefs.global_settings.sheep_it_render_key)
                    .changed()
                {
                    self.mark_prefs_dirty();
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
                    self.mark_prefs_dirty();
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
            let mut touched = false;
            ui.horizontal(|ui| {
                ui.label("Name");
                if ui.text_edit_singleline(&mut worker.name).changed() {
                    touched = true;
                }
            });
            if ui.checkbox(&mut worker.enabled, "Enabled").changed() {
                touched = true;
            }
            ui.horizontal(|ui| {
                ui.label("SSH host");
                if ui.text_edit_singleline(&mut worker.ssh.host).changed() {
                    touched = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("Port");
                if ui
                    .add(egui::DragValue::new(&mut worker.ssh.port).range(1..=65535))
                    .changed()
                {
                    touched = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("SSH args");
                if ui.text_edit_singleline(&mut worker.ssh.args).changed() {
                    touched = true;
                }
            });
            if touched {
                self.mark_prefs_dirty();
            }
        }

        ui.add_space(8.0);
        match self.operation_mode {
            OperationMode::Flamenco => {
                let has = self.prefs.workers[idx].worker_types.flamenco.is_some();
                if !has {
                    ui.label("This worker has no Flamenco configuration.");
                    if ui.button("Enable Flamenco on this worker").clicked() {
                        flamenco::ensure_flamenco(&mut self.prefs.workers[idx]);
                        self.mark_prefs_dirty();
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
                        self.mark_prefs_dirty();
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
                        self.mark_prefs_dirty();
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
                        self.mark_prefs_dirty();
                        self.sync_editor_from_active();
                    }
                } else {
                    ui.label("GPU device id (SheepIt -gpu):");
                    if ui.text_edit_singleline(&mut self.gpu_edit).changed() {
                        self.mark_prefs_dirty();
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
                if ui
                    .button("Settings")
                    .on_hover_text("Global SheepIt / Flamenco settings")
                    .clicked()
                {
                    self.open_settings();
                }
                if ui
                    .add_enabled(self.active.is_some(), egui::Button::new("Edit"))
                    .on_hover_text("Edit selected worker")
                    .clicked()
                {
                    self.open_edit_worker();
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
                    let flamenco_ops = self.active.is_some()
                        && self
                            .active
                            .and_then(|i| self.prefs.workers.get(i))
                            .is_some_and(flamenco::is_flamenco_worker);
                    ui.add_enabled_ui(flamenco_ops, |ui| {
                        if ui
                            .button("Deploy binaries")
                            .on_hover_text("Copy Flamenco exe + tools from install root to remote cwd")
                            .clicked()
                        {
                            self.deploy_flamenco_binaries_active();
                        }
                        if ui
                            .button("Deploy YAML")
                            .on_hover_text("Write flamenco-worker.yaml (manager URL + task_types)")
                            .clicked()
                        {
                            self.deploy_flamenco_yaml_active();
                        }
                        if ui
                            .button("Revive")
                            .on_hover_text("Force-stop, redeploy YAML, and start Flamenco worker")
                            .clicked()
                        {
                            self.revive_flamenco_active();
                        }
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button(self.operation_mode.toolbar_label())
                        .on_hover_text("Toggle SheepIt / Flamenco operation mode")
                        .clicked()
                    {
                        self.toggle_operation_mode();
                    }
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

        self.show_dialogs(ui.ctx());
        // Flush while not typing so mid-keystroke edits batch into one write.
        if self.prefs_dirty && !ui.ctx().egui_wants_keyboard_input() {
            self.autosave_prefs();
        }
    }

    fn on_exit(&mut self) {
        self.autosave_prefs();
    }
}
