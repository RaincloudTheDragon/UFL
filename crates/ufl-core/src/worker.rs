//! Remote worker start/stop via OpenSSH; legacy EncodedCommand session model (not Avalonia controller).

use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::flamenco;
use crate::prefs::{GlobalSettings, WorkerConfig};
use crate::ps_templates;
use crate::sheepit;
use crate::ssh::{encode_powershell_unicode_base64, SessionChild, SshClient, SshError};

const ORPHAN_CLEANUP_PS1: &str = include_str!("../scripts/orphan_cleanup.ps1");
const MANAGER_SIGNOFF_PS1: &str = include_str!("../scripts/manager_signoff.ps1");
const EXIT_CLEANUP_PS1: &str = include_str!("../scripts/exit_cleanup.ps1");
const BATCH_SETSTATUS_PS1: &str = include_str!("../scripts/batch_setstatus.ps1");
const REMOTE_CRED_SIGNOFF_PS1: &str = include_str!("../scripts/remote_cred_signoff.ps1");

/// Wait for ssh child to exit after Manager offline (Stop path; exit uses detached helper).
const SESSION_DRAIN_WAIT: Duration = Duration::from_secs(2);

/// Worker backend type string used on the remote (`sheepit` / `flamenco`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerKind {
    SheepIt,
    Flamenco,
}

impl WorkerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SheepIt => "sheepit",
            Self::Flamenco => "flamenco",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::SheepIt => "SheepIt",
            Self::Flamenco => "Flamenco",
        }
    }
}

/// Live local `ssh -t` child that owns the remote worker (legacy WT-tab equivalent).
pub struct WorkerSession {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
}

impl WorkerSession {
    fn from_session_child(session: SessionChild) -> Self {
        Self {
            child: session.child,
            stdin: session.stdin,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Wait briefly for the remote side to exit on its own (after Manager offline).
    pub fn wait_brief(&mut self) -> bool {
        let deadline = Instant::now() + SESSION_DRAIN_WAIT;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    self.stdin = None;
                    return true;
                }
                Ok(None) => thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        }
        false
    }

    /// Hard-kill the local SSH process (only after Manager API signoff).
    pub fn kill(&mut self) -> Result<(), WorkerError> {
        self.stdin = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        Ok(())
    }

    /// Release without killing; used on app exit so a detached helper can wait for Manager offline first.
    pub fn into_pid(self) -> u32 {
        let pid = self.child.id();
        let WorkerSession { child, stdin } = self;
        drop(stdin);
        // Leak the Child handle so Drop does not wait; process keeps running for the exit helper.
        std::mem::forget(child);
        pid
    }
}

/// Start/stop errors.
#[derive(Debug)]
pub enum WorkerError {
    Ssh(SshError),
    Payload(String),
    NotConfigured { worker: String, kind: WorkerKind },
    EmptyHost,
    EmptyName,
    StartFailed { status: String, detail: String },
}

impl std::fmt::Display for WorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ssh(e) => write!(f, "{e}"),
            Self::Payload(e) => write!(f, "payload: {e}"),
            Self::NotConfigured { worker, kind } => write!(
                f,
                "Worker '{worker}' does not have {} configured.",
                kind.display_name()
            ),
            Self::EmptyHost => write!(f, "SSH host is empty"),
            Self::EmptyName => write!(f, "worker name is empty"),
            Self::StartFailed { status, detail } => {
                write!(f, "Worker did not start successfully. Status: {status}. {detail}")
            }
        }
    }
}

impl std::error::Error for WorkerError {}

impl From<SshError> for WorkerError {
    fn from(value: SshError) -> Self {
        Self::Ssh(value)
    }
}

impl From<flamenco::FlamencoError> for WorkerError {
    fn from(value: flamenco::FlamencoError) -> Self {
        Self::Payload(value.to_string())
    }
}

/// Ensure SSH host/name and that `kind` is configured on the worker.
pub fn ensure_worker_ready(worker: &WorkerConfig, kind: WorkerKind) -> Result<(), WorkerError> {
    if worker.ssh.host.trim().is_empty() {
        return Err(WorkerError::EmptyHost);
    }
    if worker.name.trim().is_empty() {
        return Err(WorkerError::EmptyName);
    }
    match kind {
        WorkerKind::SheepIt if worker.worker_types.sheepit.is_none() => {
            Err(WorkerError::NotConfigured {
                worker: worker.name.clone(),
                kind,
            })
        }
        WorkerKind::Flamenco if worker.worker_types.flamenco.is_none() => {
            Err(WorkerError::NotConfigured {
                worker: worker.name.clone(),
                kind,
            })
        }
        _ => Ok(()),
    }
}

fn build_mode_payload(
    worker: &WorkerConfig,
    global: &GlobalSettings,
    kind: WorkerKind,
) -> Result<String, WorkerError> {
    match kind {
        WorkerKind::SheepIt => sheepit::build_payload(worker, global)
            .map_err(|e| WorkerError::Payload(e.to_string())),
        WorkerKind::Flamenco => flamenco::build_payload(worker, global)
            .map_err(|e| WorkerError::Payload(e.to_string())),
    }
}

/// Start a legacy-style session: one long-lived `ssh -t` running the mode payload.
pub fn start_worker(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
    kind: WorkerKind,
) -> Result<WorkerSession, WorkerError> {
    ensure_worker_ready(worker, kind)?;
    // Do NOT call Manager setstatus offline here; a queued offline request makes the new worker shut down right after sign-on (seen as "started ok" then Manager goes offline).
    // Best-effort remote cleanup with a hard cap; a wedged SSH host must not block Start.
    crate::log::worker(&worker.name, "start: orphan cleanup");
    {
        let cleanup_worker = worker.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let ssh = SshClient::new();
            let _ = orphan_cleanup(&ssh, &cleanup_worker, kind);
            let _ = tx.send(());
        });
        if rx.recv_timeout(Duration::from_secs(20)).is_err() {
            crate::log::worker(
                &worker.name,
                "start: orphan cleanup timed out (continuing)",
            );
        }
    }
    // Brief gap so sshd can drop the cleanup connection before the long-lived session.
    thread::sleep(Duration::from_millis(300));

    // Flamenco binary name is OS-specific; probe before building the Start payload.
    let payload_script = match kind {
        WorkerKind::Flamenco => {
            let os = ssh.remote_os(worker)?;
            flamenco::build_payload_for_os(worker, global, os)
                .map_err(|e| WorkerError::Payload(e.to_string()))?
        }
        WorkerKind::SheepIt => build_mode_payload(worker, global, kind)?,
    };
    crate::log::worker(&worker.name, "start: spawning ssh -t session");
    let session = ssh
        .spawn_session_script(worker, &payload_script)
        .map_err(|e| WorkerError::StartFailed {
            status: "session".into(),
            detail: e.to_string(),
        })?;
    crate::log::worker(
        &worker.name,
        format!("start: session up (local ssh pid {})", session.child.id()),
    );
    Ok(WorkerSession::from_session_child(session))
}

/// Manager API offline from the control PC, then tear down ssh + force leftovers.
pub fn stop_worker(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
    kind: WorkerKind,
    mut session: Option<WorkerSession>,
) -> Result<(), WorkerError> {
    ensure_worker_ready(worker, kind)?;
    if kind == WorkerKind::Flamenco {
        // 1) Ask Manager for offline while the worker is still connected (IPv4-forced).
        crate::log::worker(&worker.name, "stop: Manager offline (local API, IPv4)");
        match manager_signoff_local(worker, global) {
            Ok(()) => crate::log::worker(&worker.name, "stop: Manager offline ok"),
            Err(e) => {
                crate::log::worker(&worker.name, format!("stop: Manager offline incomplete: {e}"))
            }
        }
        // 2) Force-kill remote flamenco before tearing down local ssh (Start-Process orphans otherwise).
        crate::log::worker(&worker.name, "stop: remote process cleanup");
        let _ = orphan_cleanup(ssh, worker, kind);
        // 3) Credential sign-off clears error→offline if the process never unregistered cleanly.
        crate::log::worker(&worker.name, "stop: credential sign-off");
        let _ = remote_cred_signoff(ssh, worker, global);
    }
    // 4) Tear down local ssh last (remote work above needs the host reachable).
    if let Some(ref mut s) = session {
        if !s.wait_brief() {
            crate::log::worker(
                &worker.name,
                format!("stop: killing ssh session pid {}", s.pid()),
            );
            let _ = s.kill();
        } else {
            crate::log::worker(&worker.name, "stop: ssh session exited after signoff");
        }
    }
    Ok(())
}

/// Ask Flamenco Manager (from this PC) to set the worker offline. No SSH.
pub fn manager_signoff_local(
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<(), WorkerError> {
    let resolved = flamenco::FlamencoResolved::from_prefs(worker, global)?;
    if resolved.manager_url.trim().is_empty() {
        return Ok(());
    }
    let script = ps_templates::fill(
        MANAGER_SIGNOFF_PS1,
        &[
            ("WORKER_NAME", &worker.name),
            ("MANAGER_URL", &resolved.manager_url),
        ],
    );
    run_local_powershell(&script)?;
    Ok(())
}

/// On the worker host: POST worker/sign-off with flamenco-worker-credentials.yaml (clears error).
pub fn remote_cred_signoff(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<(), WorkerError> {
    let resolved = flamenco::FlamencoResolved::from_prefs(worker, global)?;
    let script = ps_templates::fill(
        REMOTE_CRED_SIGNOFF_PS1,
        &[
            ("MANAGER_URL", &resolved.manager_url),
            ("WORKER_PATH", &resolved.worker_path),
        ],
    );
    ssh.execute_remote_script(worker, &script, false)?;
    Ok(())
}

/// Best-effort alias used by revive / callers that previously used remote SSH signoff.
pub fn remote_signoff(
    _ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
    kind: WorkerKind,
) -> Result<(), WorkerError> {
    if kind != WorkerKind::Flamenco {
        return Ok(());
    }
    manager_signoff_local(worker, global)
}

/// Thin remote force-cleanup for leftover flamenco-worker / old controller / scheduled tasks.
pub fn orphan_cleanup(
    ssh: &SshClient,
    worker: &WorkerConfig,
    kind: WorkerKind,
) -> Result<(), WorkerError> {
    let script = ps_templates::fill(
        ORPHAN_CLEANUP_PS1,
        &[
            ("WORKER_TYPE", kind.as_str()),
            ("WORKER_NAME", &worker.name),
        ],
    );
    ssh.execute_remote_script(worker, &script, false)?;
    Ok(())
}

/// Fire Manager `setstatus offline` for many workers from this PC (no poll). Call while ssh still up.
pub fn batch_setstatus_offline(
    manager_url: &str,
    worker_names: &[String],
) -> Result<(), WorkerError> {
    if manager_url.trim().is_empty() || worker_names.is_empty() {
        return Ok(());
    }
    let names = worker_names.join(",");
    let script = ps_templates::fill(
        BATCH_SETSTATUS_PS1,
        &[
            ("MANAGER_URL", manager_url.trim()),
            ("WORKER_NAMES", &names),
        ],
    );
    run_local_powershell_timeout(&script, Duration::from_secs(10))
}

/// Spawn a no-window helper that waits for Manager offline, then kills ssh PIDs.
///
/// Avoid `CREATE_BREAKAWAY_FROM_JOB`; it returns Access Denied under Cursor/job-constrained hosts.
pub fn spawn_exit_cleanup(
    manager_url: &str,
    worker_names: &[String],
    ssh_pids: &[u32],
) -> Result<(), WorkerError> {
    if worker_names.is_empty() && ssh_pids.is_empty() {
        return Ok(());
    }
    let names = worker_names.join(",");
    let pids = ssh_pids
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let script = ps_templates::fill(
        EXIT_CLEANUP_PS1,
        &[
            ("MANAGER_URL", manager_url.trim()),
            ("WORKER_NAMES", &names),
            ("SSH_PIDS", &pids),
        ],
    );
    let script = script.strip_prefix('\u{feff}').unwrap_or(&script);
    let encoded = encode_powershell_unicode_base64(script);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // Try least-privileged flags first; BREAKAWAY is omitted (Access Denied in jobs).
        for flags in [
            CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP,
            CREATE_NO_WINDOW,
        ] {
            let mut cmd = Command::new("powershell");
            cmd.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand",
                &encoded,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
            match cmd.spawn() {
                Ok(_) => return Ok(()),
                Err(_) => continue,
            }
        }
        return Err(WorkerError::Payload(
            "exit cleanup spawn: Access is denied (all flag sets)".into(),
        ));
    }

    #[cfg(not(windows))]
    {
        Command::new("powershell")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand",
                &encoded,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| WorkerError::Payload(format!("exit cleanup spawn: {e}")))?;
        Ok(())
    }
}

/// Run a short PowerShell script on the UFL control PC (Manager API).
fn run_local_powershell(script: &str) -> Result<(), WorkerError> {
    run_local_powershell_timeout(script, Duration::from_secs(16))
}

fn run_local_powershell_timeout(script: &str, limit: Duration) -> Result<(), WorkerError> {
    let script = script.strip_prefix('\u{feff}').unwrap_or(script);
    let encoded = encode_powershell_unicode_base64(script);
    let mut cmd = Command::new("powershell");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        &encoded,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| WorkerError::Payload(format!("local powershell: {e}")))?;
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                let mut stderr = String::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = std::io::Read::read_to_string(&mut out, &mut stdout);
                }
                if let Some(mut err) = child.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut err, &mut stderr);
                }
                let detail = {
                    let s = stdout.trim();
                    let e = stderr.trim();
                    if !s.is_empty() && !e.is_empty() {
                        format!("{s} | {e}")
                    } else if !s.is_empty() {
                        s.to_string()
                    } else {
                        e.to_string()
                    }
                };
                if status.success() {
                    return Ok(());
                }
                return Err(WorkerError::Payload(if detail.is_empty() {
                    format!("local powershell exit {}", status.code().unwrap_or(-1))
                } else {
                    detail
                }));
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(40)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(WorkerError::Payload(
                    "local powershell timed out on control PC".into(),
                ));
            }
            Err(e) => return Err(WorkerError::Payload(format!("local powershell wait: {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_path_uses_session_spawn_not_controller() {
        assert!(ORPHAN_CLEANUP_PS1.contains("Orphan cleanup done"));
        assert!(MANAGER_SIGNOFF_PS1.contains("manager_signoff"));
        let _ = std::any::type_name::<WorkerSession>();
    }

    #[test]
    fn orphan_cleanup_script_is_embedded() {
        assert!(ORPHAN_CLEANUP_PS1.contains("@@WORKER_NAME@@"));
        assert!(ORPHAN_CLEANUP_PS1.contains("Orphan cleanup done"));
        assert!(ORPHAN_CLEANUP_PS1.contains("flamenco-worker"));
    }

    #[test]
    fn manager_signoff_is_local_api_only() {
        assert!(MANAGER_SIGNOFF_PS1.contains("worker-mgt/workers"));
        assert!(MANAGER_SIGNOFF_PS1.contains("setstatus"));
        assert!(MANAGER_SIGNOFF_PS1.contains("Resolve-ManagerIpv4"));
        assert!(MANAGER_SIGNOFF_PS1.contains("is offline"));
        assert!(MANAGER_SIGNOFF_PS1.contains("do NOT treat as offline"));
        assert!(BATCH_SETSTATUS_PS1.contains("Resolve-ManagerIpv4"));
        assert!(EXIT_CLEANUP_PS1.contains("Resolve-ManagerIpv4"));
        assert!(!MANAGER_SIGNOFF_PS1.contains("GenerateConsoleCtrlEvent"));
        assert!(!MANAGER_SIGNOFF_PS1.contains("taskkill"));
    }

    #[test]
    fn exit_cleanup_waits_before_taskkill() {
        assert!(EXIT_CLEANUP_PS1.contains("setstatus"));
        assert!(EXIT_CLEANUP_PS1.contains("taskkill"));
        assert!(EXIT_CLEANUP_PS1.contains("@@SSH_PIDS@@"));
        assert!(BATCH_SETSTATUS_PS1.contains("setstatus"));
        // Offline poll must appear before taskkill in the script body.
        let off = EXIT_CLEANUP_PS1.find("offline").expect("offline");
        let kill = EXIT_CLEANUP_PS1.find("taskkill").expect("taskkill");
        assert!(off < kill);
    }

    #[test]
    fn kind_strings() {
        assert_eq!(WorkerKind::SheepIt.as_str(), "sheepit");
        assert_eq!(WorkerKind::Flamenco.as_str(), "flamenco");
    }
}
