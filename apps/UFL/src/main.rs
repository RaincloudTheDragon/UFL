//! Unified Farm Launcher desktop shell (egui/eframe; no webview).
//! SheepIt / Flamenco operation mode, OpenSSH Start/Stop/Flamenco ops.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use eframe::egui;
use ufl_core::flamenco::{self, DEFAULT_FLAMENCO_REMOTE_DIR, TASK_TYPE_PRESETS};
use ufl_core::flamenco_deploy;
use ufl_core::prefs::{
    self, default_flamenco_task_types, lines_to_list, list_local_network_drive_maps, list_to_lines,
    next_worker_id, renumber_worker_ids, FlamencoConfig, GlobalSettings, NetworkDriveMap,
    OperationMode, Prefs, SheepItConfig, SshConfig, WorkerConfig, WorkerTypeConfig,
};
use ufl_core::sheepit;
use ufl_core::ssh::SshClient;
use ufl_core::worker::{self, WorkerKind, WorkerSession};

#[cfg(any(windows, target_os = "linux"))]
mod tray;

fn main() -> eframe::Result<()> {
    // Keep panics and UI errors visible in `cargo run` / debug terminals.
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ufl_core::log::line("PANIC", info.to_string());
        prev(info);
    }));
    ufl_core::log::enable_ansi();
    ufl_core::log::plain("starting (errors stream to stderr)");

    let result = eframe::run_native(
        "Unified Farm Launcher",
        native_options(),
        Box::new(|_cc| Ok(Box::new(UflApp::new()))),
    );
    if let Err(ref e) = result {
        ufl_core::log::line("ERROR", format!("eframe exited: {e}"));
    }
    result
}

/// Mirror status to stderr with ANSI colors (same channel as core deploy/start logs).
fn log_stderr(kind: &str, msg: &str) {
    ufl_core::log::line(kind, msg);
}

/// Heuristic for status / log coloring (mirrors GigaMux session line rules, UFL-tuned).
fn status_looks_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    // Batch summaries say "0 failed" on success; that must not paint red.
    let looks_fail = if lower.contains("0 failed") {
        lower.contains("failed to") || lower.contains("failure")
    } else {
        lower.contains("fail")
    };
    looks_fail
        || lower.contains("error")
        || lower.contains("unable")
        || lower.contains("empty")
        || lower.contains("does not have")
        || lower.contains("required")
        || lower.contains("missing")
        || lower.contains("select a worker")
}

/// Cap in-memory session log (GigaMux parity).
fn trim_log(lines: &mut Vec<String>) {
    if lines.len() > 500 {
        let drain = lines.len() - 500;
        lines.drain(0..drain);
    }
}

/// Standard two-overlapping-squares copy control (stroke only; no emoji glyph).
fn copy_icon_button(ui: &mut egui::Ui) -> egui::Response {
    let size = egui::vec2(18.0, 18.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let visuals = ui.style().interact(&response);
    let stroke = egui::Stroke::new(1.2, visuals.fg_stroke.color);
    let painter = ui.painter();
    let back = egui::Rect::from_min_size(rect.min + egui::vec2(5.0, 2.5), egui::vec2(9.0, 9.0));
    let front = egui::Rect::from_min_size(rect.min + egui::vec2(2.5, 5.5), egui::vec2(9.0, 9.0));
    if response.hovered() || response.highlighted() {
        painter.rect_filled(rect, 3.0, visuals.weak_bg_fill);
    }
    painter.rect_stroke(back, 1.0, stroke, egui::StrokeKind::Outside);
    painter.rect_filled(front, 1.0, visuals.weak_bg_fill);
    painter.rect_stroke(front, 1.0, stroke, egui::StrokeKind::Outside);
    response
}

fn log_line_color(line: &str) -> egui::Color32 {
    let lower = line.trim_start().to_ascii_lowercase();
    if lower.contains("warn") || lower.contains("skip") {
        egui::Color32::from_rgb(220, 180, 60)
    } else if status_looks_error(line) {
        egui::Color32::from_rgb(230, 90, 90)
    } else if lower.contains("started successfully")
        || lower.contains("stop command sent")
        || lower.contains("deployed")
        || lower.contains("revived")
        || lower.contains("saved")
        || lower.contains("added worker")
        || (lower.contains(" finished:") && lower.contains(" ok") && !lower.contains("failed to"))
    {
        egui::Color32::from_rgb(90, 200, 120)
    } else if lower.contains("starting")
        || lower.contains("stopping")
        || lower.contains("attaching")
        || lower.contains("deploying")
        || lower.contains("reviving")
    {
        egui::Color32::from_rgb(100, 170, 230)
    } else {
        egui::Color32::from_rgb(200, 200, 200)
    }
}

/// Colored monospace galley for the log TextEdit layouter.
fn layout_log_text(ui: &egui::Ui, text: &str, wrap_width: f32) -> std::sync::Arc<egui::Galley> {
    use egui::text::{LayoutJob, TextFormat};
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let mut job = LayoutJob::default();
    let width = if wrap_width.is_finite() && wrap_width > 0.0 {
        wrap_width
    } else {
        f32::INFINITY
    };
    job.wrap.max_width = width;
    job.wrap.break_anywhere = width.is_finite();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            job.append(
                "\n",
                0.0,
                TextFormat {
                    font_id: font_id.clone(),
                    color: ui.visuals().text_color(),
                    ..Default::default()
                },
            );
        }
        job.append(
            line,
            0.0,
            TextFormat {
                font_id: font_id.clone(),
                color: log_line_color(line),
                ..Default::default()
            },
        );
    }
    ui.fonts_mut(|f| f.layout_job(job))
}

fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 720.0])
            .with_title("Unified Farm Launcher"),
        // Default centers on the virtual desktop (all monitors); pin to primary instead.
        centered: true,
        ..Default::default()
    }
}

/// ScrollArea for panes with TextEdits: wheel + scrollbar only.
/// Disables content drag-scroll so click-drag can select text (GigaMux pattern; also needed when a touch screen is reported).
fn text_scroll() -> egui::ScrollArea {
    use egui::scroll_area::ScrollSource;
    egui::ScrollArea::vertical().scroll_source(ScrollSource::SCROLL_BAR | ScrollSource::MOUSE_WHEEL)
}

/// Pointer travel before a worker-list press becomes a marquee instead of a click (GigaMux).
const BOX_SELECT_SLOP: f32 = 5.0;

/// In-progress click-drag rectangle for multi-select in the worker list.
struct BoxSelect {
    origin: egui::Pos2,
    current: egui::Pos2,
    /// Ctrl/Cmd held at press; union with selection at press time.
    additive: bool,
    baseline: BTreeSet<usize>,
    /// True once drag exceeded [`BOX_SELECT_SLOP`].
    active: bool,
    /// Press started on a row (vs empty list padding).
    started_on_row: bool,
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

/// Background Start/Stop / Flamenco deploy result for the UI thread.
enum JobEvent {
    StartOk {
        name: String,
        mode: String,
        kind: WorkerKind,
        session: WorkerSession,
    },
    StopOk {
        name: String,
        mode: String,
        kind: WorkerKind,
    },
    DeployBinariesOk { name: String, detail: String },
    DeployYamlOk { name: String },
    ReviveOk {
        name: String,
        /// `None` when a desired-online farm operator kept the new ssh -t child.
        session: Option<WorkerSession>,
    },
    /// Farm operator brought a desired-online worker up (session stays on the operator thread).
    OperatorUp {
        name: String,
        mode: String,
        kind: WorkerKind,
    },
    /// Transient Start/session failure; farm operator will retry. Never opens the error modal.
    Retrying {
        name: String,
        attempt: u32,
        detail: String,
    },
    Failed { action: String, name: String, detail: String },
    /// Ends a selection-scoped batch; clears `job_busy`. Optional summary for multi-worker runs.
    BatchFinished { summary: Option<String> },
}

/// Shared flags for one desired-online farm operator (Start sets desired; Stop/exit clear it).
struct OperatorControl {
    /// When false, the farm operator tears down and exits instead of reconnecting.
    desired: AtomicBool,
    /// App close: skip Manager/cred signoff; hang up ssh and remote-kill leftover workers.
    exiting: AtomicBool,
    /// One-shot Revive while this worker is already desired-online.
    revive: AtomicBool,
    /// Reply channel so the Revive batch can wait for the farm operator's recover pass.
    revive_reply: std::sync::Mutex<Option<Sender<Result<(), String>>>>,
}

/// Live farm operator for a worker the user asked to keep up.
struct OperatorHandle {
    control: Arc<OperatorControl>,
    join: Option<thread::JoinHandle<()>>,
}

/// Legacy Start-All waited 5s after a failed/disconnected attempt, 2s after a clean remote exit.
fn operator_retry_delay(clean_exit: bool) -> Duration {
    if clean_exit {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(5)
    }
}

/// Sleep in short slices so Stop/exit can cancel a retry wait promptly.
fn sleep_while_desired(control: &OperatorControl, dur: Duration) {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if !control.desired.load(Ordering::SeqCst) || control.revive.load(Ordering::SeqCst) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Keep one worker desired-online: start, watch the ssh -t child, retry forever until Stop/exit.
fn run_operator(
    worker: WorkerConfig,
    global: GlobalSettings,
    kind: WorkerKind,
    mode_name: String,
    prior_session: Option<WorkerSession>,
    mut session: Option<WorkerSession>,
    control: Arc<OperatorControl>,
    tx: Sender<JobEvent>,
) {
    let ssh = SshClient::new();
    // A leftover Revive session must sign off before this farm operator owns Start.
    if let Some(prior) = prior_session {
        let _ = worker::stop_worker(&ssh, &worker, &global, kind, Some(prior));
    }
    let mut attempt: u32 = 0;
    let mut next_delay = Duration::ZERO;
    let mut clean_exit = false;
    while control.desired.load(Ordering::SeqCst) {
        if control.revive.swap(false, Ordering::SeqCst) {
            if let Some(s) = session.take() {
                let _ = worker::stop_worker(&ssh, &worker, &global, WorkerKind::Flamenco, Some(s));
            }
            match flamenco_deploy::revive_flamenco_worker(&ssh, &worker, &global) {
                Ok(s) => {
                    session = Some(s);
                    if let Ok(mut slot) = control.revive_reply.lock() {
                        if let Some(reply) = slot.take() {
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut slot) = control.revive_reply.lock() {
                        if let Some(reply) = slot.take() {
                            let _ = reply.send(Err(e.to_string()));
                        }
                    }
                }
            }
            continue;
        }
        if session.is_none() {
            if !next_delay.is_zero() {
                attempt = attempt.saturating_add(1);
                let msg = format!(
                    "Restarting '{}' (attempt {attempt}){}",
                    worker.name,
                    if clean_exit { "" } else { " after disconnect/failure" }
                );
                ufl_core::log::worker(&worker.name, &msg);
                let _ = tx.send(JobEvent::Retrying {
                    name: worker.name.clone(),
                    attempt,
                    detail: msg,
                });
                sleep_while_desired(&control, next_delay);
                if !control.desired.load(Ordering::SeqCst) {
                    break;
                }
                if control.revive.load(Ordering::SeqCst) {
                    continue;
                }
            } else {
                attempt = 1;
            }
            match worker::start_worker(&ssh, &worker, &global, kind) {
                Ok(s) => {
                    session = Some(s);
                    next_delay = Duration::ZERO;
                    let _ = tx.send(JobEvent::OperatorUp {
                        name: worker.name.clone(),
                        mode: mode_name.clone(),
                        kind,
                    });
                }
                Err(e) => {
                    clean_exit = false;
                    next_delay = operator_retry_delay(false);
                    let _ = tx.send(JobEvent::Retrying {
                        name: worker.name.clone(),
                        attempt,
                        detail: format!("Start '{}' failed: {e}", worker.name),
                    });
                }
            }
            continue;
        }
        if let Some(s) = session.as_mut() {
            if let Some(code) = s.poll_exit() {
                session = None;
                clean_exit = code == 0;
                next_delay = operator_retry_delay(clean_exit);
                let _ = tx.send(JobEvent::Retrying {
                    name: worker.name.clone(),
                    attempt,
                    detail: format!(
                        "Worker '{}' session ended (exit {code}); reconnecting",
                        worker.name
                    ),
                });
                continue;
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
    // Stop/exit: tear down whatever session is live so the remote worker cannot linger.
    if control.exiting.load(Ordering::SeqCst) {
        let _ = worker::teardown_worker_on_exit(&worker, kind, session.take());
    } else {
        let _ = worker::stop_worker(&ssh, &worker, &global, kind, session.take());
    }
    let _ = mode_name;
    let _ = tx;
}

/// Remote toolbar op applied to each selected (eligible) worker.
#[derive(Clone, Copy)]
enum BatchOp {
    Start,
    Stop,
    DeployBinaries,
    DeployYaml,
    Revive,
}

impl BatchOp {
    fn progress_verb(self) -> &'static str {
        match self {
            Self::Start => "Starting",
            Self::Stop => "Stopping",
            Self::DeployBinaries => "Deploying binaries to",
            Self::DeployYaml => "Deploying YAML to",
            Self::Revive => "Reviving",
        }
    }

    fn done_verb(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Stop => "Stop",
            Self::DeployBinaries => "Deploy binaries",
            Self::DeployYaml => "Deploy YAML",
            Self::Revive => "Revive",
        }
    }

    fn requires_flamenco(self) -> bool {
        matches!(
            self,
            Self::DeployBinaries | Self::DeployYaml | Self::Revive
        )
    }
}

/// Run one remote op for a single worker. Returns `(event, success)`.
/// `prior_session` is the live ssh -t child for this worker when Stop/Start/Revive must sign off first.
fn execute_batch_op(
    op: BatchOp,
    worker: &WorkerConfig,
    global: &GlobalSettings,
    kind: WorkerKind,
    mode_name: &str,
    prior_session: Option<WorkerSession>,
) -> (JobEvent, bool) {
    let ssh = SshClient::new();
    let name = worker.name.clone();
    match op {
        BatchOp::Start => {
            // Sign off previous instance before starting (hard-kill alone leaves Manager in error).
            if let Some(prior) = prior_session {
                let _ = worker::stop_worker(&ssh, worker, global, kind, Some(prior));
            }
            match worker::start_worker(&ssh, worker, global, kind) {
                Ok(session) => (
                    JobEvent::StartOk {
                        name,
                        mode: mode_name.to_string(),
                        kind,
                        session,
                    },
                    true,
                ),
                Err(e) => (
                    JobEvent::Failed {
                        action: "start".into(),
                        name,
                        detail: e.to_string(),
                    },
                    false,
                ),
            }
        }
        BatchOp::Stop => match worker::stop_worker(&ssh, worker, global, kind, prior_session) {
            Ok(()) => (
                JobEvent::StopOk {
                    name,
                    mode: mode_name.to_string(),
                    kind,
                },
                true,
            ),
            Err(e) => (
                JobEvent::Failed {
                    action: "stop".into(),
                    name,
                    detail: e.to_string(),
                },
                false,
            ),
        },
        BatchOp::DeployBinaries => match flamenco_deploy::deploy_flamenco_binaries(&ssh, worker, global)
        {
            Ok(detail) => (JobEvent::DeployBinariesOk { name, detail }, true),
            Err(e) => (
                JobEvent::Failed {
                    action: "deploy binaries to".into(),
                    name,
                    detail: e.to_string(),
                },
                false,
            ),
        },
        BatchOp::DeployYaml => match flamenco_deploy::deploy_flamenco_yaml(&ssh, worker, global) {
            Ok(()) => (JobEvent::DeployYamlOk { name }, true),
            Err(e) => (
                JobEvent::Failed {
                    action: "deploy YAML to".into(),
                    name,
                    detail: e.to_string(),
                },
                false,
            ),
        },
        BatchOp::Revive => {
            if let Some(prior) = prior_session {
                let _ = worker::stop_worker(
                    &ssh,
                    worker,
                    global,
                    WorkerKind::Flamenco,
                    Some(prior),
                );
            }
            match flamenco_deploy::revive_flamenco_worker(&ssh, worker, global) {
                Ok(session) => (
                    JobEvent::ReviveOk {
                        name,
                        session: Some(session),
                    },
                    true,
                ),
                Err(e) => (
                    JobEvent::Failed {
                        action: "revive".into(),
                        name,
                        detail: e.to_string(),
                    },
                    false,
                ),
            }
        }
    }
}

/// SheepIt GPU presets from Avalonia WorkerEditWindow (custom values still allowed).
const GPU_PRESETS: &[&str] = &["OPTIX_0", "CUDA_0", "OPENCL_0"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Flamenco,
    SheepIt,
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
    /// Index into `flamenco_task_types` for Del / context Delete.
    selected_task_type: Option<usize>,
    network_drive_maps: Vec<NetworkDriveMap>,
    map_drive_input: String,
    map_unc_input: String,
    selected_map: Option<usize>,
    /// Status from "Import from this PC" (cleared on next successful import or add).
    map_import_status: String,
    /// Selected map uses its own username/password instead of the default share creds.
    map_unique_creds: bool,
    /// Edit buffer for the selected map's unique username.
    map_username_edit: String,
    /// Edit buffer for the selected map's unique password (blank + unchanged = keep).
    map_password_edit: String,
    map_password_unchanged: Option<String>,
    map_password_visible: bool,
    network_share_username: String,
    /// Editable share password. Empty + [`Self::share_password_unchanged`] means keep the saved value.
    network_share_password: String,
    /// When set, a sealed password already exists; blank field keeps it and Show is disabled until the user types a replacement.
    share_password_unchanged: Option<String>,
    share_password_visible: bool,
    /// Ctrl+J session log keeps progress chatter when true.
    verbose: bool,
    /// Minimizing hides the window to the system tray when true.
    minimize_to_tray: bool,
    /// When true, Start uses ssh -t so workers can keep running after UFL death.
    workers_survive_ufl_death: bool,
}

impl SettingsDraft {
    fn from_prefs(prefs: &Prefs) -> Self {
        Self {
            tab: SettingsTab::Flamenco,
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
            selected_task_type: None,
            network_drive_maps: prefs.global_settings.network_drive_maps.clone(),
            map_drive_input: String::new(),
            map_unc_input: String::new(),
            selected_map: None,
            map_import_status: String::new(),
            map_unique_creds: false,
            map_username_edit: String::new(),
            map_password_edit: String::new(),
            map_password_unchanged: None,
            map_password_visible: false,
            network_share_username: prefs.global_settings.network_share_username.clone(),
            // Saved share passwords stay sealed on disk; do not put plaintext in a Show-able field.
            network_share_password: String::new(),
            share_password_unchanged: {
                let p = &prefs.global_settings.network_share_password;
                if p.is_empty() {
                    None
                } else {
                    Some(p.clone())
                }
            },
            share_password_visible: false,
            verbose: prefs.verbose,
            minimize_to_tray: prefs.minimize_to_tray,
            workers_survive_ufl_death: prefs.global_settings.workers_survive_ufl_death,
        }
    }

    fn into_global_settings(&mut self) -> GlobalSettings {
        self.commit_selected_map_creds();
        // Blank field keeps the previously saved password; typed text replaces it.
        let network_share_password = if self.network_share_password.is_empty() {
            self.share_password_unchanged.clone().unwrap_or_default()
        } else {
            self.network_share_password.clone()
        };
        GlobalSettings {
            sheepit_jar_urls: lines_to_list(&self.jar_urls_edit),
            sheep_it_username: self.sheep_it_username.clone(),
            sheep_it_render_key: self.sheep_it_render_key.clone(),
            flamenco_worker_path: self.flamenco_worker_path.clone(),
            flamenco_worker_exe: self.flamenco_worker_exe.clone(),
            flamenco_install_root: self.flamenco_install_root.clone(),
            flamenco_manager_url: self.flamenco_manager_url.clone(),
            flamenco_task_types: self.flamenco_task_types.clone(),
            network_drive_maps: self.network_drive_maps.clone(),
            network_share_username: self.network_share_username.clone(),
            network_share_password,
            workers_survive_ufl_death: self.workers_survive_ufl_death,
        }
    }

    /// Write the selected map's unique-cred edit buffers back into [`Self::network_drive_maps`].
    fn commit_selected_map_creds(&mut self) {
        let Some(i) = self.selected_map else {
            return;
        };
        let Some(map) = self.network_drive_maps.get_mut(i) else {
            return;
        };
        if !self.map_unique_creds {
            map.username.clear();
            map.password.clear();
            return;
        }
        map.username = self.map_username_edit.trim().to_string();
        map.password = if self.map_password_edit.is_empty() {
            self.map_password_unchanged.clone().unwrap_or_default()
        } else {
            self.map_password_edit.clone()
        };
    }

    /// Load unique-cred UI state from the selected map (password plaintext stays out of the Show-able field).
    fn load_selected_map_creds(&mut self) {
        self.map_username_edit.clear();
        self.map_password_edit.clear();
        self.map_password_visible = false;
        self.map_password_unchanged = None;
        let Some(map) = self
            .selected_map
            .and_then(|i| self.network_drive_maps.get(i))
        else {
            self.map_unique_creds = false;
            return;
        };
        if !map.has_unique_creds() {
            self.map_unique_creds = false;
            return;
        }
        self.map_unique_creds = true;
        self.map_username_edit = map.username.clone();
        if map.password.is_empty() {
            self.map_password_unchanged = None;
        } else {
            self.map_password_unchanged = Some(map.password.clone());
        }
    }

    fn toggle_task_type(&mut self, ty: &str) {
        if let Some(i) = self.flamenco_task_types.iter().position(|t| t == ty) {
            self.flamenco_task_types.remove(i);
            self.selected_task_type = None;
        } else {
            self.flamenco_task_types.push(ty.to_string());
            self.selected_task_type = Some(self.flamenco_task_types.len() - 1);
        }
    }

    /// Remove the selected global task type (chip selection / Del / context menu).
    fn remove_selected_task_type(&mut self) -> bool {
        let Some(i) = self.selected_task_type.take() else {
            return false;
        };
        if i < self.flamenco_task_types.len() {
            self.flamenco_task_types.remove(i);
            if !self.flamenco_task_types.is_empty() {
                self.selected_task_type = Some(i.min(self.flamenco_task_types.len() - 1));
            }
            true
        } else {
            false
        }
    }

    /// Add a drive↔UNC row from the input fields when both are non-empty.
    fn try_add_drive_map(&mut self) {
        let drive = self.map_drive_input.trim().to_string();
        let unc = self.map_unc_input.trim().to_string();
        if drive.is_empty() || unc.is_empty() {
            return;
        }
        self.commit_selected_map_creds();
        self.network_drive_maps.push(NetworkDriveMap {
            drive,
            unc,
            ..Default::default()
        });
        self.map_drive_input.clear();
        self.map_unc_input.clear();
        self.map_import_status.clear();
        self.selected_map = Some(self.network_drive_maps.len() - 1);
        self.load_selected_map_creds();
    }

    /// Replace the map list with letter↔UNC pairs from this PC's current session.
    fn import_local_drive_maps(&mut self) {
        match list_local_network_drive_maps() {
            Ok(maps) => {
                let n = maps.len();
                self.network_drive_maps = maps;
                self.selected_map = None;
                self.load_selected_map_creds();
                self.map_import_status = if n == 0 {
                    "No mapped network drives found on this PC.".into()
                } else {
                    format!("Imported {n} map(s) from this PC.")
                };
            }
            Err(e) => {
                self.map_import_status = format!("Import failed: {e}");
            }
        }
    }
}

/// Draft for Add Worker modal (edit happens inline on the main window).
#[derive(Debug, Clone)]
struct WorkerEditDraft {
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
    /// Inline validation message shown in the modal.
    error: String,
}

impl WorkerEditDraft {
    /// New worker in the shared pool; both backends enabled (mode only affects Start/setup).
    fn for_new(prefs: &Prefs) -> Self {
        let id = next_worker_id(&prefs.workers);
        Self {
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

/// Bulk plaintext editor for every worker's Flamenco `task_types` (GigaMux Copy list format).
#[derive(Debug, Clone)]
struct TaskTypesEditDraft {
    text: String,
    error: String,
    /// When opened from Settings, restore this draft on Apply/Cancel.
    return_to_settings: Option<SettingsDraft>,
}

#[derive(Debug, Clone)]
enum DialogKind {
    Settings(SettingsDraft),
    WorkerEdit(WorkerEditDraft),
    TaskTypesEdit(TaskTypesEditDraft),
}

/// Important remote-job error modal (GigaMux AlertPrompt). Does not expand the log panel.
#[derive(Debug, Clone)]
struct AlertPrompt {
    title: String,
    message: String,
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
    /// Primary worker for the detail panel (last clicked).
    active: Option<usize>,
    /// Click-drag marquee over the worker list (None when idle).
    box_select: Option<BoxSelect>,
    /// Last frame's left worker panel rect (Ctrl+A while hovering the pane).
    worker_panel_rect: Option<egui::Rect>,
    /// Visible row count for PgUp/PgDn (updated while painting the worker list).
    list_page_rows: usize,
    /// After keyboard nav, scroll the active row into view once.
    scroll_sel_into_view: bool,
    /// Latest status line (shown on the collapsed bottom bar).
    status: String,
    /// Session log lines (Ctrl+J panel); capped by [`trim_log`].
    session_log: Vec<String>,
    /// Bottom log panel expanded (Ctrl+J / caret).
    log_open: bool,
    /// Custom task_type input for the active Flamenco worker.
    task_type_input: String,
    /// SheepIt GPU editor for the active worker.
    gpu_edit: String,
    /// In-flight Start/Stop (blocks overlapping remote jobs).
    job_busy: bool,
    job_tx: Sender<JobEvent>,
    job_rx: Receiver<JobEvent>,
    /// Live ssh -t children for Revive sessions without a farm operator; Start farm operators own their own children.
    sessions: HashMap<(String, WorkerKind), WorkerSession>,
    /// Desired-online farm operators keyed like `sessions`. Stop/exit clear `desired` so retries halt.
    operators: HashMap<(String, WorkerKind), OperatorHandle>,
    /// Settings / Add Worker modal (None when closed).
    dialog: Option<DialogKind>,
    /// Remote job failure popup (separate so Settings is not clobbered).
    pending_alert: Option<AlertPrompt>,
    /// System tray icon while `prefs.minimize_to_tray` is on.
    #[cfg(any(windows, target_os = "linux"))]
    tray: tray::Tray,
}

impl UflApp {
    fn new() -> Self {
        let prefs = prefs::load();
        let _ = prefs::ensure_logs_dir();
        let (job_tx, job_rx) = mpsc::channel();
        let operation_mode = prefs.operation_mode;
        let mut app = Self {
            prefs,
            prefs_dirty: false,
            operation_mode,
            selected: BTreeSet::new(),
            select_anchor: None,
            active: None,
            box_select: None,
            worker_panel_rect: None,
            list_page_rows: 10,
            scroll_sel_into_view: false,
            status: String::new(),
            session_log: Vec::new(),
            log_open: false,
            task_type_input: String::new(),
            gpu_edit: String::new(),
            job_busy: false,
            job_tx,
            job_rx,
            sessions: HashMap::new(),
            operators: HashMap::new(),
            dialog: None,
            pending_alert: None,
            #[cfg(any(windows, target_os = "linux"))]
            tray: tray::Tray::default(),
        };
        app.select_first_visible();
        app
    }

    /// Update the bottom status line, always append to the Ctrl+J log, and mirror to stderr.
    fn set_status(&mut self, msg: impl Into<String>) {
        self.push_status(msg, true);
    }

    /// Like [`Self::set_status`], but the Ctrl+J log only keeps the line when `prefs.verbose`.
    fn set_status_verbose(&mut self, msg: impl Into<String>) {
        let keep = self.prefs.verbose;
        self.push_status(msg, keep);
    }

    fn push_status(&mut self, msg: impl Into<String>, to_session_log: bool) {
        let msg = msg.into();
        if msg.is_empty() {
            self.status.clear();
            return;
        }
        if status_looks_error(&msg) {
            log_stderr("ERROR", &msg);
        } else {
            log_stderr("info", &msg);
        }
        self.status = msg.clone();
        if to_session_log {
            self.session_log.push(msg);
            trim_log(&mut self.session_log);
        }
    }

    /// Global shortcuts. Ctrl+J always; everything else yields to TextEdit like GigaMux.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let (ctrl_j, ctrl_comma, ctrl_a, alt_up, alt_down) = ctx.input(|i| {
            (
                i.modifiers.command && i.key_pressed(egui::Key::J),
                i.modifiers.command && i.key_pressed(egui::Key::Comma),
                i.modifiers.command && i.key_pressed(egui::Key::A),
                i.modifiers.alt && i.key_pressed(egui::Key::ArrowUp),
                i.modifiers.alt && i.key_pressed(egui::Key::ArrowDown),
            )
        });
        // Ctrl+J toggles log even while typing in a field (GigaMux).
        if ctrl_j {
            self.log_open = !self.log_open;
        }
        // Leave Ctrl+A / arrows / clipboard to the focused TextEdit.
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        if ctrl_comma && self.dialog.is_none() {
            self.open_settings();
        }
        // Ctrl+A while hovering the left worker panel selects every worker (GigaMux pane select-all).
        if ctrl_a {
            if let Some(rect) = self.worker_panel_rect {
                if ctx
                    .pointer_latest_pos()
                    .is_some_and(|p| rect.contains(p))
                {
                    self.select_all_workers();
                }
            }
        }
        // Alt+↑/↓ reorder the active worker (same as list ↑/↓ buttons / context menu).
        if self.dialog.is_none() {
            if alt_up {
                self.move_active_worker(-1);
            } else if alt_down {
                self.move_active_worker(1);
            } else if self.pending_alert.is_none() && !egui::Popup::is_any_open(ctx) {
                self.handle_list_nav(ctx);
            }
        }
    }

    /// Worker-list nav (GigaMux): ↑/↓ step; PgUp/PgDn page; Ctrl+↑/↓ + Home/End jump edges; Shift+Home/End/PgUp/PgDn range-select.
    fn handle_list_nav(&mut self, ctx: &egui::Context) {
        let page = self.list_page_rows.max(1) as isize;
        let nav = ctx.input(|i| {
            let (ctrl, shift) = (i.modifiers.command, i.modifiers.shift);
            let key = |k| i.key_pressed(k);
            if key(egui::Key::Home) {
                Some((isize::MIN, shift))
            } else if key(egui::Key::End) {
                Some((isize::MAX, shift))
            } else if ctrl && key(egui::Key::ArrowUp) {
                Some((isize::MIN, false))
            } else if ctrl && key(egui::Key::ArrowDown) {
                Some((isize::MAX, false))
            } else if key(egui::Key::PageUp) {
                Some((-page, shift))
            } else if key(egui::Key::PageDown) {
                Some((page, shift))
            } else if key(egui::Key::ArrowUp) {
                Some((-1, false))
            } else if key(egui::Key::ArrowDown) {
                Some((1, false))
            } else {
                None
            }
        });
        if let Some((delta, extend)) = nav {
            self.navigate_list(delta, extend);
        }
    }

    /// Move the active worker by `delta` visible rows (clamped); `extend` range-selects from the anchor. `isize::MIN`/`MAX` jump to an edge.
    fn navigate_list(&mut self, delta: isize, extend: bool) {
        let visible = self.visible_indices();
        let Some(cur) = self
            .active
            .and_then(|a| visible.iter().position(|&i| i == a))
        else {
            return;
        };
        let next = (cur as isize)
            .saturating_add(delta)
            .clamp(0, visible.len() as isize - 1) as usize;
        if extend {
            self.select_anchor = self.select_anchor.or(self.active);
            self.select_visible_range(visible[next]);
        } else if next != cur {
            self.set_single_selection(visible[next]);
        } else if !matches!(delta, isize::MIN | isize::MAX) {
            // Stepping past an edge is a no-op; edge jumps still bring the row back into view.
            return;
        }
        self.scroll_sel_into_view = true;
    }

    /// Bottom status / expandable session log (GigaMux Ctrl+J panel).
    fn ui_log_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("ufl_log_bar")
            .exact_size(if self.log_open { 220.0 } else { 28.0 })
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if self.job_busy {
                        ui.spinner();
                    }
                    if self.status.is_empty() {
                        ui.label(egui::RichText::new("Log").weak());
                    } else {
                        let color = log_line_color(&self.status);
                        let mut text = egui::RichText::new(&self.status).color(color);
                        if status_looks_error(&self.status) {
                            text = text.strong();
                        }
                        ui.label(text);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let caret = if self.log_open { "v" } else { "^" };
                        if ui
                            .button(caret)
                            .on_hover_text(if self.log_open {
                                "Hide log (Ctrl+J)"
                            } else {
                                "Show log (Ctrl+J)"
                            })
                            .clicked()
                        {
                            self.log_open = !self.log_open;
                        }
                        if copy_icon_button(ui)
                            .on_hover_text("Copy log to clipboard")
                            .clicked()
                        {
                            ui.ctx().copy_text(self.session_log.join("\n"));
                        }
                        if ui
                            .checkbox(&mut self.prefs.verbose, "Verbose")
                            .on_hover_text(
                                "Keep progress chatter in this log; outcomes and errors always log",
                            )
                            .changed()
                        {
                            self.mark_prefs_dirty();
                        }
                    });
                });
                if !self.log_open {
                    return;
                }
                ui.separator();
                // Read-only TextEdit: click-drag select, Ctrl+A, copy (GigaMux log panel).
                text_scroll()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.session_log.is_empty() {
                            ui.label(egui::RichText::new("(no log yet)").weak());
                        } else {
                            let text = self.session_log.join("\n");
                            let mut text_ref: &str = text.as_str();
                            ui.add(
                                egui::TextEdit::multiline(&mut text_ref)
                                    .id_salt("ufl_session_log_text")
                                    .desired_width(ui.available_width())
                                    .frame(egui::Frame::NONE)
                                    .margin(egui::Margin::ZERO)
                                    .layouter(&mut |ui, buf, wrap_width| {
                                        layout_log_text(ui, buf.as_str(), wrap_width)
                                    }),
                            );
                        }
                    });
            });
    }

    fn open_settings(&mut self) {
        self.apply_editor_to_active();
        self.dialog = Some(DialogKind::Settings(SettingsDraft::from_prefs(&self.prefs)));
    }

    fn open_add_worker(&mut self) {
        self.apply_editor_to_active();
        self.dialog = Some(DialogKind::WorkerEdit(WorkerEditDraft::for_new(&self.prefs)));
    }

    fn apply_task_types_edit_ok(&mut self, draft: &TaskTypesEditDraft) {
        let pairs = match flamenco::parse_worker_task_types_plaintext(&draft.text) {
            Ok(p) => p,
            Err(e) => {
                // Should not reach here; Apply validates first and keeps the dialog open.
                self.set_status(format!("task_types edit failed: {e}"));
                return;
            }
        };
        let report = flamenco::apply_worker_task_types(&mut self.prefs.workers, &pairs);
        self.mark_prefs_dirty();
        self.autosave_prefs();
        self.sync_editor_from_active();
        let mut msg = format!("Updated {} worker task_types.", report.updated);
        if !report.skipped_unknown.is_empty() {
            msg.push_str(&format!(
                " Skipped unknown: {}.",
                report.skipped_unknown.join(", ")
            ));
        }
        self.set_status(msg);
    }

    fn apply_settings_ok(&mut self, mut draft: SettingsDraft) {
        self.prefs.verbose = draft.verbose;
        self.prefs.minimize_to_tray = draft.minimize_to_tray;
        self.prefs.global_settings = draft.into_global_settings();
        self.mark_prefs_dirty();
        self.autosave_prefs();
        if !self.prefs_dirty {
            self.set_status("Settings saved.");
        }
    }

    fn apply_worker_edit_ok(&mut self, draft: WorkerEditDraft) {
        let worker = draft.to_worker_config();
        let name = worker.name.clone();
        self.prefs.workers.push(worker);
        renumber_worker_ids(&mut self.prefs.workers);
        let idx = self.prefs.workers.len() - 1;
        let id = self.prefs.workers[idx].id;
        // Select without apply_editor_to_active so stale inline buffers do not overwrite the draft.
        self.selected.clear();
        self.selected.insert(idx);
        self.select_anchor = Some(idx);
        self.active = Some(idx);
        self.sync_editor_from_active();
        self.mark_prefs_dirty();
        self.autosave_prefs();
        if !self.prefs_dirty {
            self.set_status(format!("Added worker '{name}' (#{id})."));
        }
    }

    /// Important error: session log + modal. Never auto-expands the log panel (GigaMux).
    fn alert_error(&mut self, title: impl Into<String>, message: impl Into<String>) {
        let title = title.into();
        let message = message.into();
        self.session_log.push(format!("{title}\n{message}"));
        trim_log(&mut self.session_log);
        log_stderr("ERROR", &format!("{title}\n{message}"));
        self.pending_alert = Some(AlertPrompt { title, message });
    }

    /// Important-error modal (OK / Esc / Copy). Does not expand the log panel.
    fn ui_alert_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.pending_alert.clone() else {
            return;
        };
        let mut dismiss = false;
        egui::Window::new(&prompt.title)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.set_max_width(640.0);
                egui::ScrollArea::vertical()
                    .max_height(360.0)
                    .show(ui, |ui| {
                        let mut text_ref: &str = prompt.message.as_str();
                        ui.add(
                            egui::TextEdit::multiline(&mut text_ref)
                                .id_salt("ufl_alert_body")
                                .desired_width(f32::INFINITY)
                                .font(egui::TextStyle::Monospace)
                                .frame(egui::Frame::NONE),
                        );
                    });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() {
                        dismiss = true;
                    }
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(format!("{}\n{}", prompt.title, prompt.message));
                    }
                });
            });
        if dismiss || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.pending_alert = None;
        }
    }

    fn show_dialogs(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let mut action = DialogAction::Continue;
        // Settings → TaskTypesEdit keeps the settings draft until Apply/Cancel returns.
        let mut open_task_types_from_settings = false;
        match dialog {
            DialogKind::Settings(draft) => {
                let modal = egui::Modal::new(egui::Id::unique("ufl_settings")).show(ctx, |ui| {
                        ui.set_min_width(420.0);
                        ui.heading("Global Settings");
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut draft.tab, SettingsTab::Flamenco, "Flamenco");
                            ui.selectable_value(&mut draft.tab, SettingsTab::SheepIt, "SheepIt");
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
                                            draft.selected_task_type =
                                                Some(draft.flamenco_task_types.len() - 1);
                                            draft.flamenco_task_type_input.clear();
                                        }
                                    }
                                    if ui.button("Reset defaults").clicked() {
                                        draft.flamenco_task_types = default_flamenco_task_types();
                                        draft.selected_task_type = None;
                                    }
                                });
                                ui.add_space(4.0);
                                if ui
                                    .add_enabled(
                                        !self.prefs.workers.is_empty(),
                                        egui::Button::new("Edit worker task_types…"),
                                    )
                                    .on_hover_text(
                                        "Edit every worker's Flamenco task_types as plaintext (GigaMux Copy list format)",
                                    )
                                    .clicked()
                                {
                                    open_task_types_from_settings = true;
                                }
                                if !draft.flamenco_task_types.is_empty() {
                                    ui.label("Selected (Del / right-click Delete to remove):");
                                    let mut remove_idx: Option<usize> = None;
                                    ui.horizontal_wrapped(|ui| {
                                        for (i, ty) in draft.flamenco_task_types.iter().enumerate() {
                                            let selected = draft.selected_task_type == Some(i);
                                            let response = ui.selectable_label(selected, ty);
                                            if response.clicked() {
                                                draft.selected_task_type = Some(i);
                                            }
                                            response.context_menu(|ui| {
                                                if ui.button("Delete").clicked() {
                                                    remove_idx = Some(i);
                                                    ui.close();
                                                }
                                            });
                                        }
                                    });
                                    if let Some(i) = remove_idx {
                                        draft.selected_task_type = Some(i);
                                        draft.remove_selected_task_type();
                                    }
                                }
                                ui.add_space(10.0);
                                ui.separator();
                                ui.label("Windows drive maps (letter for Flamenco jobs; UNC for net use):");
                                ui.label(
                                    egui::RichText::new(
                                        "Applied on Start for every Flamenco worker. Empty list leaves session maps alone.",
                                    )
                                    .small()
                                    .weak(),
                                );
                                egui::ScrollArea::vertical()
                                    .id_salt("settings_drive_maps")
                                    .max_height(120.0)
                                    .show(ui, |ui| {
                                        if draft.network_drive_maps.is_empty() {
                                            ui.label(egui::RichText::new("(none)").weak());
                                        }
                                        let mut clicked = None;
                                        for (i, m) in draft.network_drive_maps.iter().enumerate() {
                                            // Selected map may have Unique checked before creds are committed into the row.
                                            let unique = if draft.selected_map == Some(i) {
                                                draft.map_unique_creds
                                            } else {
                                                m.has_unique_creds()
                                            };
                                            let label = if unique {
                                                format!("{}  →  {}  (unique creds)", m.drive, m.unc)
                                            } else {
                                                format!("{}  →  {}", m.drive, m.unc)
                                            };
                                            if ui
                                                .selectable_label(draft.selected_map == Some(i), label)
                                                .clicked()
                                            {
                                                clicked = Some(i);
                                            }
                                        }
                                        if let Some(i) = clicked {
                                            draft.commit_selected_map_creds();
                                            draft.selected_map = Some(i);
                                            draft.load_selected_map_creds();
                                        }
                                    });
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut draft.map_drive_input)
                                            .desired_width(48.0)
                                            .hint_text("F:"),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut draft.map_unc_input)
                                            .desired_width(200.0)
                                            .hint_text(r"\\server\share"),
                                    );
                                    if ui.button("Add map").clicked() {
                                        draft.try_add_drive_map();
                                    }
                                    if ui.button("Remove").clicked() {
                                        draft.commit_selected_map_creds();
                                        if let Some(i) = draft.selected_map.take() {
                                            if i < draft.network_drive_maps.len() {
                                                draft.network_drive_maps.remove(i);
                                            }
                                        }
                                        draft.load_selected_map_creds();
                                    }
                                    if ui
                                        .button("Import from this PC")
                                        .on_hover_text(
                                            "Replace list with currently mapped letter drives on this Windows session",
                                        )
                                        .clicked()
                                    {
                                        draft.import_local_drive_maps();
                                    }
                                });
                                if draft.selected_map.is_some() {
                                    ui.add_space(4.0);
                                    let mut unique = draft.map_unique_creds;
                                    if ui
                                        .checkbox(&mut unique, "Unique credentials")
                                        .on_hover_text(
                                            "Use a username/password for this share instead of the defaults",
                                        )
                                        .changed()
                                    {
                                        draft.map_unique_creds = unique;
                                        if !unique {
                                            draft.map_username_edit.clear();
                                            draft.map_password_edit.clear();
                                            draft.map_password_unchanged = None;
                                            draft.map_password_visible = false;
                                            if let Some(i) = draft.selected_map {
                                                if let Some(map) =
                                                    draft.network_drive_maps.get_mut(i)
                                                {
                                                    map.username.clear();
                                                    map.password.clear();
                                                }
                                            }
                                        }
                                    }
                                    if draft.map_unique_creds {
                                        ui.label("Username (empty = interactive session user):");
                                        ui.text_edit_singleline(&mut draft.map_username_edit);
                                        ui.label("Password:");
                                        ui.horizontal(|ui| {
                                            let saved = draft.map_password_unchanged.is_some()
                                                && draft.map_password_edit.is_empty();
                                            if saved {
                                                draft.map_password_visible = false;
                                            }
                                            let edit = egui::TextEdit::singleline(
                                                &mut draft.map_password_edit,
                                            )
                                            .password(!draft.map_password_visible)
                                            .desired_width(280.0);
                                            ui.add(edit);
                                            if saved {
                                                ui.label("Saved (encrypted)").on_hover_text(
                                                    "Leave blank to keep the current password, or type a new one to replace it",
                                                );
                                            } else {
                                                let tip = if draft.map_password_visible {
                                                    "Hide password"
                                                } else {
                                                    "Show password"
                                                };
                                                let label = if draft.map_password_visible {
                                                    "Hide"
                                                } else {
                                                    "Show"
                                                };
                                                if ui.button(label).on_hover_text(tip).clicked() {
                                                    draft.map_password_visible =
                                                        !draft.map_password_visible;
                                                }
                                            }
                                        });
                                    }
                                }
                                if !draft.map_import_status.is_empty() {
                                    ui.label(
                                        egui::RichText::new(&draft.map_import_status)
                                            .small()
                                            .weak(),
                                    );
                                }
                                ui.add_space(6.0);
                                ui.label("Default share username (empty = interactive session user):");
                                ui.text_edit_singleline(&mut draft.network_share_username);
                                ui.label("Default share password (reused by maps without unique credentials):");
                                ui.horizontal(|ui| {
                                    // Saved/encrypted password is not loaded into this field; Show only applies to a newly typed value.
                                    let saved = draft.share_password_unchanged.is_some()
                                        && draft.network_share_password.is_empty();
                                    if saved {
                                        draft.share_password_visible = false;
                                    }
                                    let edit = egui::TextEdit::singleline(
                                        &mut draft.network_share_password,
                                    )
                                    .password(!draft.share_password_visible)
                                    .desired_width(280.0);
                                    ui.add(edit);
                                    if saved {
                                        // Normal label (not TextEdit hint_text) so it stays readable on dark theme.
                                        ui.label("Saved (encrypted)").on_hover_text(
                                            "Leave blank to keep the current password, or type a new one to replace it",
                                        );
                                    } else {
                                        let tip = if draft.share_password_visible {
                                            "Hide password"
                                        } else {
                                            "Show password"
                                        };
                                        let label = if draft.share_password_visible {
                                            "Hide"
                                        } else {
                                            "Show"
                                        };
                                        if ui.button(label).on_hover_text(tip).clicked() {
                                            draft.share_password_visible =
                                                !draft.share_password_visible;
                                        }
                                    }
                                });
                            }
                        }
                        ui.add_space(10.0);
                        ui.separator();
                        ui.checkbox(&mut draft.verbose, "Verbose log (Ctrl+J)")
                            .on_hover_text(
                                "Keep progress chatter in the session log; outcomes and errors always log",
                            );
                        #[cfg(any(windows, target_os = "linux"))]
                        ui.checkbox(&mut draft.minimize_to_tray, "Minimize to system tray")
                            .on_hover_text(
                                "Minimizing hides UFL to the system tray; workers keep running. Click the tray icon to restore, right-click to quit.",
                            );
                        ui.checkbox(
                            &mut draft.workers_survive_ufl_death,
                            "Survive UFL death",
                        )
                        .on_hover_text(
                            "Start with ssh -t so workers can keep running after UFL exits. Manager may show error until the next Start. Off forces a PTY so workers die with UFL.",
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action = DialogAction::Cancel;
                            }
                            if ui.button("OK").clicked() {
                                action = DialogAction::Ok;
                            }
                        });
                    });
                // Del removes the selected global task-type chip (not workers behind the modal).
                let wants_text = ctx.egui_wants_keyboard_input();
                if !wants_text
                    && ctx.input(|i| i.key_pressed(egui::Key::Delete))
                    && draft.selected_task_type.is_some()
                {
                    draft.remove_selected_task_type();
                }
                if modal.should_close() && action == DialogAction::Continue {
                    action = DialogAction::Cancel;
                }
            }
            DialogKind::WorkerEdit(draft) => {
                let modal = egui::Modal::new(egui::Id::unique("ufl_worker_edit")).show(ctx, |ui| {
                    ui.set_min_width(480.0);
                    ui.set_max_height(520.0);
                    ui.heading("Add Worker");
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut draft.tab, WorkerEditTab::Basic, "Basic Info");
                        ui.selectable_value(&mut draft.tab, WorkerEditTab::SheepIt, "SheepIt");
                        ui.selectable_value(&mut draft.tab, WorkerEditTab::Flamenco, "Flamenco");
                    });
                    ui.separator();
                    text_scroll()
                        .id_salt("worker_edit_body")
                        .max_height(400.0)
                        .show(ui, |ui| match draft.tab {
                            WorkerEditTab::Basic => {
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
                                    ui.label(
                                        egui::RichText::new(
                                            "Windows drive maps and share credentials are configured in Settings.",
                                        )
                                        .small()
                                        .weak(),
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
            DialogKind::TaskTypesEdit(draft) => {
                let modal =
                    egui::Modal::new(egui::Id::unique("ufl_task_types_edit")).show(ctx, |ui| {
                        ui.set_min_width(480.0);
                        ui.heading("Edit task_types");
                        ui.label(
                            egui::RichText::new(
                                "Worker name, then comma-separated task_types (alternating lines). Paste a GigaMux Copy list or edit here.",
                            )
                            .small()
                            .weak(),
                        );
                        ui.add_space(6.0);
                        ui.add(
                            egui::TextEdit::multiline(&mut draft.text)
                                .desired_width(f32::INFINITY)
                                .desired_rows(18)
                                .font(egui::TextStyle::Monospace),
                        );
                        if !draft.error.is_empty() {
                            ui.colored_label(egui::Color32::from_rgb(200, 80, 80), &draft.error);
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                action = DialogAction::Cancel;
                            }
                            if ui.button("Apply").clicked() {
                                match flamenco::parse_worker_task_types_plaintext(&draft.text) {
                                    Ok(_) => {
                                        draft.error.clear();
                                        action = DialogAction::Ok;
                                    }
                                    Err(e) => {
                                        draft.error = e;
                                    }
                                }
                            }
                        });
                    });
                if modal.should_close() && action == DialogAction::Continue {
                    action = DialogAction::Cancel;
                }
            }
        }

        if open_task_types_from_settings {
            if let Some(DialogKind::Settings(settings)) = self.dialog.take() {
                self.apply_editor_to_active();
                self.dialog = Some(DialogKind::TaskTypesEdit(TaskTypesEditDraft {
                    text: flamenco::worker_task_types_plaintext(&self.prefs.workers),
                    error: String::new(),
                    return_to_settings: Some(settings),
                }));
            }
            return;
        }

        match action {
            DialogAction::Continue => {}
            DialogAction::Cancel => match self.dialog.take() {
                Some(DialogKind::TaskTypesEdit(draft)) => {
                    if let Some(settings) = draft.return_to_settings {
                        self.dialog = Some(DialogKind::Settings(settings));
                    }
                }
                _ => {
                    self.dialog = None;
                }
            },
            DialogAction::Ok => match self.dialog.take() {
                Some(DialogKind::Settings(draft)) => self.apply_settings_ok(draft),
                Some(DialogKind::WorkerEdit(draft)) => self.apply_worker_edit_ok(draft),
                Some(DialogKind::TaskTypesEdit(draft)) => {
                    let back = draft.return_to_settings.clone();
                    self.apply_task_types_edit_ok(&draft);
                    if let Some(settings) = back {
                        self.dialog = Some(DialogKind::Settings(settings));
                    }
                }
                None => {}
            },
        }
    }

    fn poll_jobs(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.job_rx.try_recv() {
            match ev {
                JobEvent::StartOk {
                    name,
                    mode,
                    kind,
                    session,
                } => {
                    // Prior session was already signed off on the Start worker thread.
                    let _ = self.sessions.insert((name.clone(), kind), session);
                    self.set_status(format!("Worker '{name}' ({mode}) started successfully."));
                }
                JobEvent::OperatorUp { name, mode, kind } => {
                    self.set_status(format!(
                        "Worker '{name}' ({mode} / {}) started successfully.",
                        kind.display_name()
                    ));
                }
                JobEvent::Retrying {
                    name,
                    attempt,
                    detail,
                } => {
                    // Retry chatter belongs in the log; do not modal-stall the farm.
                    self.set_status(format!("{detail} [{name} #{attempt}]"));
                }
                JobEvent::StopOk { name, mode, kind } => {
                    self.sessions.remove(&(name.clone(), kind));
                    self.set_status(format!("Worker '{name}' ({mode}) stopped (signed off)."));
                }
                JobEvent::DeployBinariesOk { name, detail } => {
                    self.set_status(format!("Deployed Flamenco binaries to '{name}': {detail}"));
                }
                JobEvent::DeployYamlOk { name } => {
                    self.set_status(format!("Deployed flamenco-worker.yaml to '{name}'."));
                }
                JobEvent::ReviveOk { name, session } => {
                    if let Some(session) = session {
                        let _ = self
                            .sessions
                            .insert((name.clone(), WorkerKind::Flamenco), session);
                    }
                    self.set_status(format!("Revived Flamenco worker '{name}'."));
                }
                JobEvent::Failed { action, name, detail } => {
                    let title = format!("Failed to {action} '{name}'");
                    // Status keeps a short line; full diagnostics go in the modal.
                    let short = detail.lines().next().unwrap_or(detail.as_str());
                    self.set_status(format!("{title}: {short}"));
                    self.alert_error(title, detail);
                }
                JobEvent::BatchFinished { summary } => {
                    self.job_busy = false;
                    if let Some(summary) = summary {
                        self.set_status(summary);
                    }
                }
            }
        }
        if self.job_busy || !self.operators.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    /// Selected workers in list order (stable batch order).
    fn selected_workers_ordered(&self) -> Vec<WorkerConfig> {
        let mut idxs: Vec<usize> = self.selected.iter().copied().collect();
        idxs.sort_unstable();
        idxs.into_iter()
            .filter_map(|i| self.prefs.workers.get(i).cloned())
            .collect()
    }

    fn worker_supports_mode(worker: &WorkerConfig, mode: OperationMode) -> bool {
        match mode {
            OperationMode::SheepIt => sheepit::is_sheepit_worker(worker),
            OperationMode::Flamenco => flamenco::is_flamenco_worker(worker),
        }
    }

    /// True when at least one selected worker can run Start/Stop for the current mode.
    fn selection_supports_mode(&self) -> bool {
        self.selected.iter().any(|&i| {
            self.prefs
                .workers
                .get(i)
                .is_some_and(|w| Self::worker_supports_mode(w, self.operation_mode))
        })
    }

    /// True when at least one selected worker has Flamenco configured.
    fn selection_has_flamenco(&self) -> bool {
        self.selected.iter().any(|&i| {
            self.prefs
                .workers
                .get(i)
                .is_some_and(flamenco::is_flamenco_worker)
        })
    }

    /// Filter selection into runnable targets; skip/log workers missing mode/Flamenco/SSH host.
    fn prepare_selected_targets(
        &mut self,
        op: BatchOp,
    ) -> Option<(Vec<WorkerConfig>, GlobalSettings, WorkerKind, String)> {
        if self.job_busy {
            self.set_status("A remote job is already running.");
            return None;
        }
        self.apply_editor_to_active();
        if self.selected.is_empty() {
            self.set_status(format!("Select a worker to {}.", op.done_verb().to_ascii_lowercase()));
            return None;
        }

        let mode = self.operation_mode;
        let mode_name = mode.display_name().to_string();
        let kind = mode.worker_kind();
        let global = self.prefs.global_settings.clone();
        let mut targets = Vec::new();
        let mut skipped = Vec::new();

        for worker in self.selected_workers_ordered() {
            if op.requires_flamenco() {
                if !flamenco::is_flamenco_worker(&worker) {
                    skipped.push(format!("'{}' (no Flamenco)", worker.name));
                    continue;
                }
            } else if !Self::worker_supports_mode(&worker, mode) {
                skipped.push(format!("'{}' (no {mode_name})", worker.name));
                continue;
            }
            if worker.ssh.host.trim().is_empty() {
                skipped.push(format!("'{}' (empty SSH host)", worker.name));
                continue;
            }
            targets.push(worker);
        }

        if !skipped.is_empty() {
            self.set_status_verbose(format!(
                "Skipping {}: {}.",
                skipped.len(),
                skipped.join(", ")
            ));
        }
        if targets.is_empty() {
            let need = if op.requires_flamenco() {
                "Flamenco".to_string()
            } else {
                mode_name
            };
            self.set_status(format!(
                "No selected workers are ready to {} ({need}).",
                op.done_verb().to_ascii_lowercase()
            ));
            return None;
        }
        Some((targets, global, kind, mode_name))
    }

    /// Spawn or reuse a desired-online farm operator for `worker`. Start is not a one-shot job.
    fn ensure_operator(
        &mut self,
        worker: WorkerConfig,
        global: GlobalSettings,
        kind: WorkerKind,
        mode_name: String,
    ) {
        let key = (worker.name.clone(), kind);
        if self
            .operators
            .get(&key)
            .is_some_and(|h| h.control.desired.load(Ordering::SeqCst))
        {
            return;
        }
        let prior_session = self.sessions.remove(&key);
        let control = Arc::new(OperatorControl {
            desired: AtomicBool::new(true),
            exiting: AtomicBool::new(false),
            revive: AtomicBool::new(false),
            revive_reply: std::sync::Mutex::new(None),
        });
        let tx = self.job_tx.clone();
        let control_thread = Arc::clone(&control);
        let join = thread::spawn(move || {
            run_operator(
                worker,
                global,
                kind,
                mode_name,
                prior_session,
                None,
                control_thread,
                tx,
            );
        });
        self.operators.insert(
            key,
            OperatorHandle {
                control,
                join: Some(join),
            },
        );
    }

    /// Run `op` sequentially on each eligible selected worker.
    fn run_selected_batch(&mut self, op: BatchOp) {
        let Some((workers, global, kind, mode_name)) = self.prepare_selected_targets(op) else {
            return;
        };
        if matches!(op, BatchOp::Start) {
            let count = workers.len();
            let names = workers
                .iter()
                .map(|w| format!("'{}'", w.name))
                .collect::<Vec<_>>()
                .join(", ");
            let plural = if count == 1 { "" } else { "s" };
            self.set_status_verbose(format!(
                "Starting {mode_name} on {count} worker{plural}: {names}..."
            ));
            for worker in workers {
                self.ensure_operator(worker, global.clone(), kind, mode_name.clone());
            }
            self.set_status(format!(
                "Keeping {count} {mode_name} worker{plural} online (retries until Stop)."
            ));
            return;
        }
        let count = workers.len();
        let tx = self.job_tx.clone();
        self.job_busy = true;
        let names = workers
            .iter()
            .map(|w| format!("'{}'", w.name))
            .collect::<Vec<_>>()
            .join(", ");
        let plural = if count == 1 { "" } else { "s" };
        let progress = match op {
            BatchOp::Start | BatchOp::Stop => {
                format!(
                    "{} {mode_name} on {count} worker{plural}: {names}...",
                    op.progress_verb()
                )
            }
            BatchOp::DeployBinaries => {
                format!("Deploying Flamenco binaries to {count} worker{plural}: {names}...")
            }
            BatchOp::DeployYaml => {
                format!("Deploying flamenco-worker.yaml to {count} worker{plural}: {names}...")
            }
            BatchOp::Revive => {
                format!("Reviving {count} Flamenco worker{plural}: {names}...")
            }
        };
        self.set_status_verbose(progress);

        // Hand live ssh -t sessions to the worker threads so they can PTY Ctrl+C signoff before kill.
        let session_kind = if matches!(op, BatchOp::Revive) {
            WorkerKind::Flamenco
        } else {
            kind
        };
        let take_prior = matches!(op, BatchOp::Stop | BatchOp::Revive);

        // One OS thread per worker so remotes run concurrently (SSH is the bottleneck).
        let remaining = Arc::new(AtomicUsize::new(count));
        let ok_count = Arc::new(AtomicUsize::new(0));
        let fail_count = Arc::new(AtomicUsize::new(0));
        for worker in workers {
            let key = (worker.name.clone(), session_kind);
            // Stop takes the farm operator so retries halt; Revive leaves it owned by the UI.
            let stop_handle = if matches!(op, BatchOp::Stop) {
                self.operators.remove(&key)
            } else {
                None
            };
            let revive_control = if matches!(op, BatchOp::Revive) {
                self.operators.get(&key).map(|h| Arc::clone(&h.control))
            } else {
                None
            };
            let prior_session = if take_prior && stop_handle.is_none() && revive_control.is_none() {
                self.sessions.remove(&key)
            } else {
                None
            };
            let tx = tx.clone();
            let global = global.clone();
            let mode_name = mode_name.clone();
            let remaining = Arc::clone(&remaining);
            let ok_count = Arc::clone(&ok_count);
            let fail_count = Arc::clone(&fail_count);
            thread::spawn(move || {
                let (ev, success) = if let Some(mut handle) = stop_handle {
                    // Stop cancels desired-online first so the farm operator cannot reconnect.
                    handle.control.desired.store(false, Ordering::SeqCst);
                    if let Some(join) = handle.join.take() {
                        let _ = join.join();
                    }
                    (
                        JobEvent::StopOk {
                            name: worker.name.clone(),
                            mode: mode_name.clone(),
                            kind,
                        },
                        true,
                    )
                } else if let Some(control) = revive_control {
                    let (reply_tx, reply_rx) = mpsc::channel();
                    if let Ok(mut slot) = control.revive_reply.lock() {
                        *slot = Some(reply_tx);
                    }
                    control.revive.store(true, Ordering::SeqCst);
                    match reply_rx.recv().unwrap_or_else(|_| {
                        Err("farm operator exited before Revive finished".into())
                    }) {
                        Ok(()) => (
                            JobEvent::ReviveOk {
                                name: worker.name.clone(),
                                session: None,
                            },
                            true,
                        ),
                        Err(detail) => (
                            JobEvent::Failed {
                                action: "revive".into(),
                                name: worker.name.clone(),
                                detail,
                            },
                            false,
                        ),
                    }
                } else {
                    execute_batch_op(op, &worker, &global, kind, &mode_name, prior_session)
                };
                if success {
                    ok_count.fetch_add(1, Ordering::Relaxed);
                } else {
                    fail_count.fetch_add(1, Ordering::Relaxed);
                }
                let _ = tx.send(ev);
                // Last finishing worker emits the batch summary and clears busy on the UI thread.
                if remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let ok = ok_count.load(Ordering::Relaxed);
                    let fail = fail_count.load(Ordering::Relaxed);
                    let summary = if count > 1 {
                        Some(if fail == 0 {
                            format!("{} finished: {ok} ok ({count} workers).", op.done_verb())
                        } else {
                            format!(
                                "{} finished: {ok} ok, {fail} failed ({count} workers).",
                                op.done_verb()
                            )
                        })
                    } else {
                        None
                    };
                    let _ = tx.send(JobEvent::BatchFinished { summary });
                }
            });
        }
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
            self.task_type_input.clear();
            self.gpu_edit.clear();
            return;
        };
        let Some(worker) = self.prefs.workers.get(idx) else {
            self.active = None;
            self.selected.remove(&idx);
            return;
        };
        self.task_type_input.clear();
        if let Some(s) = worker.worker_types.sheepit.as_ref() {
            self.gpu_edit = s.gpu.clone();
        } else {
            self.gpu_edit.clear();
        }
    }

    fn apply_editor_to_active(&mut self) {
        let Some(idx) = self.active else {
            return;
        };
        let Some(worker) = self.prefs.workers.get_mut(idx) else {
            return;
        };
        if worker.worker_types.sheepit.is_some() {
            let sheepit = sheepit::ensure_sheepit(worker);
            sheepit.gpu = self.gpu_edit.trim().to_string();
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
        renumber_worker_ids(&mut self.prefs.workers);
        self.selected.clear();
        self.select_anchor = None;
        self.active = None;
        self.task_type_input.clear();
        self.gpu_edit.clear();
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

    /// Swap the active worker with its neighbor (`delta` = -1 up / +1 down), then renumber ids.
    fn move_active_worker(&mut self, delta: isize) {
        let Some(idx) = self.active else {
            return;
        };
        let len = self.prefs.workers.len();
        if len < 2 {
            return;
        }
        let Some(new_idx) = idx.checked_add_signed(delta).filter(|&i| i < len) else {
            return;
        };
        self.apply_editor_to_active();
        self.prefs.workers.swap(idx, new_idx);
        renumber_worker_ids(&mut self.prefs.workers);
        self.selected.clear();
        self.selected.insert(new_idx);
        self.select_anchor = Some(new_idx);
        self.active = Some(new_idx);
        self.sync_editor_from_active();
        self.mark_prefs_dirty();
        self.autosave_prefs();
        self.set_status_verbose(format!(
            "Moved worker to #{}.",
            self.prefs.workers[new_idx].id
        ));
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

    /// Select every visible worker (Ctrl+A while hovering the left worker panel).
    fn select_all_workers(&mut self) {
        self.apply_editor_to_active();
        let visible = self.visible_indices();
        self.selected.clear();
        for &idx in &visible {
            self.selected.insert(idx);
        }
        if let Some(&first) = visible.first() {
            self.select_anchor = Some(first);
            self.active = Some(first);
        } else {
            self.select_anchor = None;
            self.active = None;
        }
        self.sync_editor_from_active();
    }

    /// Replace the selection set (marquee); keeps detail editor in sync.
    fn select_workers_set(&mut self, set: BTreeSet<usize>, anchor: Option<usize>) {
        if set == self.selected && anchor == self.select_anchor {
            return;
        }
        self.apply_editor_to_active();
        self.selected = set;
        self.select_anchor = anchor.or_else(|| self.selected.iter().next().copied());
        self.active = self
            .select_anchor
            .or_else(|| self.selected.iter().next().copied());
        self.sync_editor_from_active();
    }

    fn toggle_operation_mode(&mut self) {
        self.apply_editor_to_active();
        self.operation_mode = self.operation_mode.toggle();
        self.prefs.operation_mode = self.operation_mode;
        self.mark_prefs_dirty();
        self.autosave_prefs();
        self.set_status_verbose(format!("Operation mode: {}.", self.operation_mode.display_name()));
    }

    fn ui_worker_list(&mut self, ui: &mut egui::Ui) {
        ui.heading("Workers");
        let can_move_up = self.active.map(|i| i > 0).unwrap_or(false);
        let can_move_down = self
            .active
            .map(|i| i + 1 < self.prefs.workers.len())
            .unwrap_or(false);
        let mut toolbar_move: Option<isize> = None;
        ui.horizontal(|ui| {
            if ui.button("Add worker").clicked() {
                self.open_add_worker();
            }
            if ui
                .add_enabled(can_move_up, egui::Button::new("↑"))
                .on_hover_text("Move selected worker up (Alt+↑)")
                .clicked()
            {
                toolbar_move = Some(-1);
            }
            if ui
                .add_enabled(can_move_down, egui::Button::new("↓"))
                .on_hover_text("Move selected worker down (Alt+↓)")
                .clicked()
            {
                toolbar_move = Some(1);
            }
        });
        ui.label(
            egui::RichText::new(
                "↑/↓, PgUp/PgDn, Home/End navigate, Ctrl+A select all, click-drag box, Ctrl/Cmd+click toggle, Shift+click range, Del remove.",
            )
            .small()
            .weak(),
        );

        ui.add_space(6.0);
        let visible = self.visible_indices();
        // Defer row clicks until after marquee handling (drag wins over click); GigaMux.
        let mut pending_click: Option<(usize, egui::Modifiers)> = None;
        let mut secondary: Option<usize> = None;
        let mut context_delete = false;
        let mut context_move: Option<isize> = None;
        let mut row_rects: Vec<(usize, egui::Rect)> = Vec::new();

        // Wheel scrolls; primary-drag is marquee (ScrollSource drag defaults to touch-only).
        egui::ScrollArea::vertical()
            .id_salt("worker_list")
            .max_height(280.0)
            .show(ui, |ui| {
                if visible.is_empty() {
                    ui.label("No workers yet.");
                } else {
                    let last = visible.len().saturating_sub(1);
                    for (vis_i, &idx) in visible.iter().enumerate() {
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
                        row_rects.push((idx, response.rect));
                        // Keyboard nav asks once; snap only if the row is off-screen (GigaMux).
                        if self.scroll_sel_into_view && self.active == Some(idx) {
                            let clip = ui.clip_rect().y_range();
                            let row = response.rect;
                            if !(clip.contains(row.top()) && clip.contains(row.bottom())) {
                                response.scroll_to_me_animation(
                                    Some(egui::Align::Center),
                                    egui::style::ScrollAnimation::none(),
                                );
                            }
                            self.scroll_sel_into_view = false;
                        }
                        if response.clicked() {
                            pending_click =
                                Some((idx, response.ctx.input(|i| i.modifiers)));
                        }
                        if response.secondary_clicked() {
                            secondary = Some(idx);
                        }
                        response.context_menu(|ui| {
                            if ui
                                .add_enabled(vis_i > 0, egui::Button::new("Move up"))
                                .clicked()
                            {
                                context_move = Some(-1);
                                ui.close();
                            }
                            if ui
                                .add_enabled(vis_i < last, egui::Button::new("Move down"))
                                .clicked()
                            {
                                context_move = Some(1);
                                ui.close();
                            }
                            ui.separator();
                            if ui.button("Delete").clicked() {
                                context_delete = true;
                                ui.close();
                            }
                        });
                    }
                }

                // PgUp/PgDn step ≈ one viewport of rows (overlap by one), as in GigaMux.
                if let Some((_, row)) = row_rects.first() {
                    let row_h = (row.height() + ui.spacing().item_spacing.y).max(1.0);
                    let rows = (ui.clip_rect().height() / row_h).floor() as usize;
                    self.list_page_rows = rows.saturating_sub(1).max(1);
                }

                // Trailing blank absorbs presses for marquee / clear.
                let fill = ui.available_size().max(egui::vec2(1.0, 24.0));
                let blank = ui.allocate_response(fill, egui::Sense::click_and_drag());
                let list_rect = ui.min_rect().union(blank.rect);

                let (pressed, down, released, additive, pointer) = ui.ctx().input(|i| {
                    (
                        i.pointer.primary_pressed(),
                        i.pointer.primary_down(),
                        i.pointer.primary_released(),
                        i.modifiers.command,
                        i.pointer.interact_pos(),
                    )
                });

                // Begin marquee on primary press inside this list only.
                if pressed {
                    if let Some(pos) = pointer.filter(|p| list_rect.contains(*p)) {
                        let on_row = row_rects.iter().any(|(_, r)| r.contains(pos));
                        let baseline = if additive {
                            self.selected.clone()
                        } else {
                            BTreeSet::new()
                        };
                        self.box_select = Some(BoxSelect {
                            origin: pos,
                            current: pos,
                            additive,
                            baseline,
                            active: false,
                            started_on_row: on_row,
                        });
                    }
                }

                let mut marquee_consumed = false;
                if self.box_select.is_some() {
                    if down {
                        if let Some(pos) = pointer {
                            if let Some(box_sel) = self.box_select.as_mut() {
                                box_sel.current = pos;
                                if !box_sel.active
                                    && (box_sel.current - box_sel.origin).length()
                                        >= BOX_SELECT_SLOP
                                {
                                    box_sel.active = true;
                                }
                            }
                        }
                    }
                    let active = self.box_select.as_ref().is_some_and(|b| b.active);
                    if active {
                        marquee_consumed = true;
                        let (origin, current, additive, baseline) = {
                            let b = self.box_select.as_ref().unwrap();
                            (b.origin, b.current, b.additive, b.baseline.clone())
                        };
                        let rect =
                            egui::Rect::from_two_pos(origin, current).intersect(list_rect);
                        let fill_c = egui::Color32::from_rgba_unmultiplied(90, 160, 230, 45);
                        let stroke =
                            egui::Stroke::new(1.0, egui::Color32::from_rgb(90, 160, 230));
                        ui.painter().rect_filled(rect, 0.0, fill_c);
                        ui.painter().rect_stroke(
                            rect,
                            0.0,
                            stroke,
                            egui::StrokeKind::Outside,
                        );

                        let mut hits: BTreeSet<usize> = if additive {
                            baseline.clone()
                        } else {
                            BTreeSet::new()
                        };
                        for (idx, row) in &row_rects {
                            if rect.intersects(*row) {
                                hits.insert(*idx);
                            }
                        }
                        let anchor = baseline.iter().next().copied().or_else(|| {
                            row_rects
                                .iter()
                                .find(|(_, r)| rect.intersects(*r))
                                .map(|(i, _)| *i)
                        });
                        self.select_workers_set(hits, anchor);
                    }

                    if released {
                        if let Some(box_sel) = self.box_select.take() {
                            if box_sel.active {
                                marquee_consumed = true;
                            } else if !box_sel.started_on_row {
                                // Click empty space without dragging; clear (unless Ctrl).
                                if !box_sel.additive {
                                    self.apply_editor_to_active();
                                    self.selected.clear();
                                    self.select_anchor = None;
                                    self.active = None;
                                    self.sync_editor_from_active();
                                }
                                marquee_consumed = true;
                            }
                        }
                    }
                }

                if !marquee_consumed {
                    if let Some(idx) = secondary {
                        if !self.selected.contains(&idx) {
                            self.set_single_selection(idx);
                        } else {
                            self.active = Some(idx);
                            self.sync_editor_from_active();
                        }
                    }
                    if let Some((idx, modifiers)) = pending_click {
                        self.handle_worker_click(idx, modifiers);
                    }
                }
            });

        if let Some(delta) = toolbar_move.or(context_move) {
            self.move_active_worker(delta);
        }

        if context_delete {
            self.delete_selected_workers();
        }

        // Delete key: remove selection when not typing and no modal is open.
        let wants_text = ui.ctx().egui_wants_keyboard_input();
        let del_pressed = ui.input(|i| i.key_pressed(egui::Key::Delete));
        // A hidden window can replay the last shown frame's key presses.
        #[cfg(any(windows, target_os = "linux"))]
        let del_pressed = del_pressed && !self.tray.hidden();
        if del_pressed
            && !wants_text
            && self.dialog.is_none()
            && !self.selected.is_empty()
        {
            self.delete_selected_workers();
        }
    }

    fn ui_worker_detail(&mut self, ui: &mut egui::Ui) {
        ui.heading("Worker settings");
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
            ui.label(format!("Id: {}", worker.id));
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
                let mut has = self.prefs.workers[idx].worker_types.flamenco.is_some();
                if ui.checkbox(&mut has, "Enable Flamenco Worker").changed() {
                    if has {
                        flamenco::ensure_flamenco(&mut self.prefs.workers[idx]);
                    } else {
                        self.prefs.workers[idx].worker_types.flamenco = None;
                    }
                    self.mark_prefs_dirty();
                    self.sync_editor_from_active();
                }
                if self.prefs.workers[idx].worker_types.flamenco.is_some() {
                    {
                        let flamenco = flamenco::ensure_flamenco(&mut self.prefs.workers[idx]);
                        let mut touched = false;
                        ui.label("Install dir override (empty = Settings default):");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut flamenco.install_dir)
                                    .hint_text(DEFAULT_FLAMENCO_REMOTE_DIR),
                            )
                            .changed()
                        {
                            touched = true;
                        }
                        ui.label("Manager URL override (empty = Settings default):");
                        if ui.text_edit_singleline(&mut flamenco.manager_url).changed() {
                            touched = true;
                        }
                        ui.add_space(4.0);
                        ui.label("task_types:");
                        ui.horizontal_wrapped(|ui| {
                            for preset in TASK_TYPE_PRESETS {
                                let on = flamenco.task_types.iter().any(|t| t == preset);
                                if ui.selectable_label(on, *preset).clicked() {
                                    if let Some(i) =
                                        flamenco.task_types.iter().position(|t| t == preset)
                                    {
                                        flamenco.task_types.remove(i);
                                    } else {
                                        flamenco.task_types.push((*preset).to_string());
                                    }
                                    touched = true;
                                }
                            }
                        });
                        if !flamenco.task_types.is_empty() {
                            ui.label(format!("Selected: {}", flamenco.task_types.join(", ")));
                        }
                        if touched {
                            self.mark_prefs_dirty();
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.task_type_input)
                                .desired_width(160.0)
                                .hint_text("custom type"),
                        );
                        if ui.button("Add type").clicked() {
                            let t = self.task_type_input.trim().to_string();
                            if !t.is_empty() {
                                let flamenco =
                                    flamenco::ensure_flamenco(&mut self.prefs.workers[idx]);
                                if !flamenco.task_types.iter().any(|x| x == &t) {
                                    flamenco.task_types.push(t);
                                    self.task_type_input.clear();
                                    self.mark_prefs_dirty();
                                }
                            }
                        }
                    });
                    ui.label(
                        egui::RichText::new(
                            "Windows drive maps and share credentials are configured in Settings.",
                        )
                        .small()
                        .weak(),
                    );
                }
            }
            OperationMode::SheepIt => {
                let mut has = self.prefs.workers[idx].worker_types.sheepit.is_some();
                if ui.checkbox(&mut has, "Enable SheepIt Worker").changed() {
                    if has {
                        sheepit::ensure_sheepit(&mut self.prefs.workers[idx]);
                    } else {
                        self.prefs.workers[idx].worker_types.sheepit = None;
                    }
                    self.mark_prefs_dirty();
                    self.sync_editor_from_active();
                }
                if self.prefs.workers[idx].worker_types.sheepit.is_some() {
                    ui.label("GPU device id (SheepIt -gpu):");
                    let gpu_before = self.gpu_edit.clone();
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("gpu_preset_inline")
                            .selected_text(&self.gpu_edit)
                            .show_ui(ui, |ui| {
                                for preset in GPU_PRESETS {
                                    ui.selectable_value(
                                        &mut self.gpu_edit,
                                        (*preset).to_string(),
                                        *preset,
                                    );
                                }
                            });
                        ui.text_edit_singleline(&mut self.gpu_edit);
                    });
                    if self.gpu_edit != gpu_before {
                        self.mark_prefs_dirty();
                    }
                    ui.label(
                        egui::RichText::new(
                            "Username and Render Key are configured in Settings.",
                        )
                        .small()
                        .weak(),
                    );
                }
            }
        }
    }

    /// Fast teardown per live session: hang up the PTY ssh client so the remote worker dies with it. Skip Manager/cred signoff.
    ///
    /// Previously ran the full toolbar Stop, which left the window unresponsive until every signoff poll finished.
    /// Desired-online farm operators are cancelled first so a dying session cannot spawn a reconnect during exit.
    fn stop_session_workers_on_exit(&mut self) {
        // Mark exiting before clearing desired so operators take the fast teardown path.
        let operators: Vec<((String, WorkerKind), OperatorHandle)> =
            self.operators.drain().collect();
        if !operators.is_empty() {
            ufl_core::log::plain(format!(
                "exit: stopping {} farm-operated worker(s)...",
                operators.len()
            ));
            let mut joins = Vec::with_capacity(operators.len());
            for ((_name, _kind), mut handle) in operators {
                handle.control.exiting.store(true, Ordering::SeqCst);
                handle.control.desired.store(false, Ordering::SeqCst);
                if let Some(join) = handle.join.take() {
                    joins.push(join);
                }
            }
            for join in joins {
                let _ = join.join();
            }
        }
        if self.sessions.is_empty() {
            return;
        }
        let n = self.sessions.len();
        ufl_core::log::plain(format!("exit: stopping {n} leftover worker session(s)..."));
        let workers = self.prefs.workers.clone();
        let drained: Vec<((String, WorkerKind), WorkerSession)> =
            self.sessions.drain().collect();

        // Parallel per host; leftover Revive sessions use the same fast teardown as farm operators.
        let mut handles = Vec::with_capacity(drained.len());
        for ((name, kind), session) in drained {
            let worker = workers.iter().find(|w| w.name == name).cloned();
            handles.push(thread::spawn(move || {
                let Some(worker) = worker else {
                    ufl_core::log::plain(format!(
                        "exit: no prefs for '{name}'; hanging up local ssh only"
                    ));
                    let mut session = session;
                    let _ = session.hangup();
                    return;
                };
                match worker::teardown_worker_on_exit(&worker, kind, Some(session)) {
                    Ok(()) => ufl_core::log::plain(format!(
                        "exit: '{}' ({}) torn down",
                        worker.name,
                        kind.display_name()
                    )),
                    Err(e) => ufl_core::log::plain(format!(
                        "exit: '{}' teardown incomplete: {e}",
                        worker.name
                    )),
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    }
}

impl eframe::App for UflApp {
    /// Runs every frame and while the window is hidden, so jobs and tray actions keep flowing.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(err) = self.tray.tick(ctx, frame, self.prefs.minimize_to_tray) {
            self.prefs.minimize_to_tray = false;
            self.mark_prefs_dirty();
            self.autosave_prefs();
            self.set_status(err);
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = frame;
        self.poll_jobs(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // While hidden, egui input still holds the last shown frame's key presses.
        #[cfg(any(windows, target_os = "linux"))]
        let hidden = self.tray.hidden();
        #[cfg(not(any(windows, target_os = "linux")))]
        let hidden = false;
        if !hidden {
            self.handle_shortcuts(ui.ctx());
        }

        egui::Panel::top("ufl_top").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Unified Farm Launcher");
                ui.separator();
                if ui
                    .button("Settings")
                    .on_hover_text("Global SheepIt / Flamenco settings (Ctrl+,)")
                    .clicked()
                {
                    self.open_settings();
                }
                ui.add_enabled_ui(!self.job_busy, |ui| {
                    let mode_ops = self.selection_supports_mode();
                    ui.add_enabled_ui(mode_ops, |ui| {
                        if ui
                            .button("Start")
                            .on_hover_text("Start selected workers for current mode")
                            .clicked()
                        {
                            self.run_selected_batch(BatchOp::Start);
                        }
                        if ui
                            .button("Stop")
                            .on_hover_text("Stop selected workers for current mode")
                            .clicked()
                        {
                            self.run_selected_batch(BatchOp::Stop);
                        }
                    });
                    let flamenco_ops = self.selection_has_flamenco();
                    ui.add_enabled_ui(flamenco_ops, |ui| {
                        // Disabled until Settings has a usable control-side Flamenco install root.
                        let binary_source =
                            flamenco_deploy::ensure_binary_deploy_source(&self.prefs.global_settings);
                        ui.add_enabled_ui(binary_source.is_ok(), |ui| {
                            let tip = match &binary_source {
                                Ok(()) => {
                                    "Copy Flamenco exe + tools from install root to selected remotes"
                                        .to_string()
                                }
                                Err(e) => format!("Set Flamenco install root in Settings: {e}"),
                            };
                            if ui
                                .button("Deploy binaries")
                                .on_hover_text(tip)
                                .clicked()
                            {
                                self.run_selected_batch(BatchOp::DeployBinaries);
                            }
                        });
                        if ui
                            .button("Deploy YAML")
                            .on_hover_text(
                                "Write flamenco-worker.yaml on selected remotes (manager URL + task_types)",
                            )
                            .clicked()
                        {
                            self.run_selected_batch(BatchOp::DeployYaml);
                        }
                        if ui
                            .button("Revive")
                            .on_hover_text(
                                "Force-stop, redeploy YAML, and start Flamenco on selected workers",
                            )
                            .clicked()
                        {
                            self.run_selected_batch(BatchOp::Revive);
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
                    if ui
                        .checkbox(
                            &mut self.prefs.global_settings.workers_survive_ufl_death,
                            "Survive UFL death",
                        )
                        .on_hover_text(
                            "Start with ssh -t so workers can keep running after UFL exits. Manager may show error until the next Start. Off forces a PTY so workers die with UFL.",
                        )
                        .changed()
                    {
                        self.mark_prefs_dirty();
                    }
                });
            });
        });

        // Bottom edge first so the central panel gets remaining height (GigaMux stack order).
        self.ui_log_panel(ui);

        egui::Panel::left("ufl_workers")
            .default_size(260.0)
            .show(ui, |ui| {
                self.ui_worker_list(ui);
                // Whole left pane (heading/toolbar/list), not only the scroll rows.
                self.worker_panel_rect = Some(ui.max_rect());
            });

        egui::CentralPanel::default().show(ui, |ui| {
            text_scroll().show(ui, |ui| {
                self.ui_worker_detail(ui);
            });
        });

        self.show_dialogs(ui.ctx());
        self.ui_alert_prompt(ui.ctx());
        // Flush while not typing so mid-keystroke edits batch into one write.
        if self.prefs_dirty && !ui.ctx().egui_wants_keyboard_input() {
            self.autosave_prefs();
        }
    }

    fn on_exit(&mut self) {
        self.autosave_prefs();
        self.stop_session_workers_on_exit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_matches_legacy_start_all() {
        assert_eq!(operator_retry_delay(false), Duration::from_secs(5));
        assert_eq!(operator_retry_delay(true), Duration::from_secs(2));
    }

    #[test]
    fn stop_clears_desired_online_so_operator_cannot_reconnect() {
        // Toolbar Stop / app exit store desired=false before joining the farm operator thread.
        let control = OperatorControl {
            desired: AtomicBool::new(true),
            exiting: AtomicBool::new(false),
            revive: AtomicBool::new(false),
            revive_reply: std::sync::Mutex::new(None),
        };
        control.desired.store(false, Ordering::SeqCst);
        assert!(!control.desired.load(Ordering::SeqCst));
        // Toolbar Stop leaves exiting false so the operator still runs full stop_worker.
        assert!(!control.exiting.load(Ordering::SeqCst));
    }

    #[test]
    fn exit_marks_operator_exiting_before_clearing_desired() {
        // App close sets exiting so teardown skips Manager/cred signoff.
        let control = OperatorControl {
            desired: AtomicBool::new(true),
            exiting: AtomicBool::new(false),
            revive: AtomicBool::new(false),
            revive_reply: std::sync::Mutex::new(None),
        };
        control.exiting.store(true, Ordering::SeqCst);
        control.desired.store(false, Ordering::SeqCst);
        assert!(control.exiting.load(Ordering::SeqCst));
        assert!(!control.desired.load(Ordering::SeqCst));
    }
}
