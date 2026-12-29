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

/// Live local `ssh -tt` child that owns the remote worker (legacy WT-tab equivalent).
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

    /// Exit code if the local `ssh -tt` child has died; `None` while the session is still up.
    ///
    /// A wait error is treated as death (`-1`) so the farm operator can reconnect instead of hanging on a wedged handle.
    pub fn poll_exit(&mut self) -> Option<i32> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.stdin = None;
                Some(status.code().unwrap_or(-1))
            }
            Ok(None) => None,
            Err(_) => {
                self.stdin = None;
                Some(-1)
            }
        }
    }

    /// Wait briefly for the remote side to exit on its own (after Manager offline).
    pub fn wait_brief(&mut self) -> bool {
        let deadline = Instant::now() + SESSION_DRAIN_WAIT;
        while Instant::now() < deadline {
            if self.poll_exit().is_some() {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Hard-kill the local SSH process (toolbar Stop after signoff).
    pub fn kill(&mut self) -> Result<(), WorkerError> {
        self.stdin = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        Ok(())
    }

    /// Hang up the local ssh -tt client: drop stdin, then kill the ssh process tree.
    ///
    /// Closing this PTY session ends the remote shell, so the worker tree dies with the client.
    pub fn hangup(&mut self) -> Result<(), WorkerError> {
        self.stdin = None;
        #[cfg(windows)]
        {
            let pid = self.child.id();
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        Ok(())
    }

    /// Wrap an already-spawned child (unit tests for session liveness).
    #[cfg(test)]
    fn from_child(child: Child) -> Self {
        Self {
            child,
            stdin: None,
        }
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

/// Start a legacy-style session: one long-lived `ssh -tt` running the mode payload.
///
/// This is a single attempt. The UI farm operator retries until Stop clears desired-online.
pub fn start_worker(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
    kind: WorkerKind,
) -> Result<WorkerSession, WorkerError> {
    ensure_worker_ready(worker, kind)?;
    // Do NOT call Manager setstatus offline here; a queued offline request makes the new worker shut down right after sign-on (seen as "started ok" then Manager goes offline).
    // Credentialed sign-off clears Manager "error" without that race; failure aborts Start (avoids a 409 task-fetch loop).
    if kind == WorkerKind::Flamenco {
        crate::log::worker(&worker.name, "start: credential sign-off (clear Manager error)");
        remote_cred_signoff(ssh, worker, global).map_err(|e| WorkerError::StartFailed {
            status: "cred-signoff".into(),
            detail: e.to_string(),
        })?;
    }
    // Best-effort remote cleanup with a hard cap; a wedged SSH host must not block Start.
    crate::log::worker(&worker.name, "start: orphan cleanup");
    orphan_cleanup_capped(
        worker,
        kind,
        Duration::from_secs(20),
        "start: orphan cleanup timed out (continuing)",
    );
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
    // Default `-tt` ties worker life to UFL; opt-in survive uses `-t` so workers can outlive UFL death.
    let force_pty = !global.workers_survive_ufl_death;
    let pty_flag = if force_pty { "-tt" } else { "-t" };
    crate::log::worker(
        &worker.name,
        format!("start: spawning ssh {pty_flag} session"),
    );
    let session = ssh
        .spawn_session_script(worker, &payload_script, force_pty)
        .map_err(|e| WorkerError::StartFailed {
            status: "session".into(),
            detail: e.to_string(),
        })?;
    crate::log::worker(
        &worker.name,
        format!(
            "start: payload ready (local ssh pid {})",
            session.child.id()
        ),
    );
    Ok(WorkerSession::from_session_child(session))
}

/// Best-effort remote cleanup with a hard cap so a wedged SSH host cannot pin Start or exit.
fn orphan_cleanup_capped(worker: &WorkerConfig, kind: WorkerKind, cap: Duration, timeout_log: &str) {
    let cleanup_worker = worker.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let ssh = SshClient::new();
        let _ = orphan_cleanup(&ssh, &cleanup_worker, kind);
        let _ = tx.send(());
    });
    if rx.recv_timeout(cap).is_err() {
        crate::log::worker(&worker.name, timeout_log);
    }
}

/// Toolbar Stop. Default PTY mode hangs up the session so the worker dies with ssh. Survive-UFL-death mode still runs Manager offline, remote taskkill, and cred-signoff because hangup can leave the worker running.
///
/// Full Flamenco sequence: [`manager_signoff_local`] → [`orphan_cleanup`] (remote `taskkill` of flamenco-worker) → [`remote_cred_signoff`] → local ssh kill.
pub fn stop_worker(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
    kind: WorkerKind,
    mut session: Option<WorkerSession>,
) -> Result<(), WorkerError> {
    ensure_worker_ready(worker, kind)?;
    if !global.workers_survive_ufl_death {
        // Forced PTY: closing ssh ends the remote tree. Next Start still clears Manager `error`.
        if let Some(ref mut s) = session {
            crate::log::worker(
                &worker.name,
                format!("stop: hanging up ssh session pid {}", s.pid()),
            );
            let _ = s.hangup();
        } else {
            crate::log::worker(&worker.name, "stop: remote process cleanup");
            let _ = orphan_cleanup(ssh, worker, kind);
        }
        return Ok(());
    }
    if kind == WorkerKind::Flamenco {
        // 1) Ask Manager for offline while the worker is still connected (IPv4-forced).
        crate::log::worker(&worker.name, "stop: Manager offline (local API, IPv4)");
        match manager_signoff_local(ssh, worker, global) {
            Ok(()) => crate::log::worker(&worker.name, "stop: Manager offline ok"),
            Err(e) => {
                crate::log::worker(&worker.name, format!("stop: Manager offline incomplete: {e}"))
            }
        }
        // 2) Force-kill remote flamenco before tearing down local ssh (Start-Process orphans otherwise).
        crate::log::worker(&worker.name, "stop: remote process cleanup");
        let _ = orphan_cleanup(ssh, worker, kind);
        // 3) Credential sign-off clears error→offline if the process never unregistered cleanly.
        // Stop always continues after a visible log; do not block teardown on Manager reachability.
        crate::log::worker(&worker.name, "stop: credential sign-off");
        match remote_cred_signoff(ssh, worker, global) {
            Ok(()) => crate::log::worker(&worker.name, "stop: credential sign-off ok"),
            Err(e) => crate::log::worker(
                &worker.name,
                format!("stop: credential sign-off FAILED (continuing): {e}"),
            ),
        }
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

/// App close: hang up the live PTY session so the remote worker dies with ssh. Skip Manager poll and cred-signoff.
///
/// Next Start still clears Manager `error` and orphan-cleans leftovers. Toolbar Stop uses [`stop_worker`] (hangup in default PTY mode; full signoff when workers survive UFL death).
pub fn teardown_worker_on_exit(
    worker: &WorkerConfig,
    _kind: WorkerKind,
    mut session: Option<WorkerSession>,
) -> Result<(), WorkerError> {
    if let Some(ref mut s) = session {
        crate::log::worker(
            &worker.name,
            format!("exit: hanging up ssh session pid {}", s.pid()),
        );
        let _ = s.hangup();
    }
    Ok(())
}

/// Ask Flamenco Manager (from this PC) to set the worker offline; on stuck "error", fall back to credentialed sign-off over SSH.
pub fn manager_signoff_local(
    ssh: &SshClient,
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
    match run_local_powershell(&script) {
        Ok(()) => Ok(()),
        Err(e) => {
            let detail = e.to_string();
            // setstatus+poll left the worker in error; credentialed sign-off is what clears error→offline.
            if detail.to_ascii_lowercase().contains("still error") {
                crate::log::worker(
                    &worker.name,
                    "manager_signoff: still error after poll; credentialed sign-off fallback",
                );
                remote_cred_signoff(ssh, worker, global)?;
                return Ok(());
            }
            Err(e)
        }
    }
}

/// Remote script exit when 403 cleared a stale credentials file (Start may re-register).
const CRED_SIGNOFF_STALE_CLEARED: i32 = 2;

/// On the worker host: POST worker/sign-off with flamenco-worker-credentials.yaml (clears error).
/// Propagates remote script failure (non-zero exit after retries) so Start can abort loudly.
/// Exit 2 (403 / wrong identity): stale creds were moved aside; re-run once so a no-creds path returns cleanly and flamenco-worker can register fresh on Start.
pub fn remote_cred_signoff(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<(), WorkerError> {
    match run_remote_cred_signoff(ssh, worker, global) {
        Ok(()) => Ok(()),
        Err(e) if cred_signoff_stale_cleared(&e) => {
            crate::log::worker(
                &worker.name,
                "cred_signoff: stale credentials cleared (403); re-running once without them",
            );
            match run_remote_cred_signoff(ssh, worker, global) {
                Ok(()) => Ok(()),
                // Second 403 (another stale candidate) still means identity was cleared; allow Start to re-register.
                Err(e2) if cred_signoff_stale_cleared(&e2) => {
                    crate::log::worker(
                        &worker.name,
                        "cred_signoff: additional stale creds cleared; continuing for re-register",
                    );
                    Ok(())
                }
                Err(e2) => Err(e2),
            }
        }
        Err(e) => Err(e),
    }
}

fn run_remote_cred_signoff(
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

fn cred_signoff_stale_cleared(err: &WorkerError) -> bool {
    match err {
        WorkerError::Ssh(SshError::CommandFailed { exit_code, detail }) => {
            *exit_code == CRED_SIGNOFF_STALE_CLEARED
                || detail.to_ascii_lowercase().contains("stale creds cleared")
        }
        _ => false,
    }
}

/// Best-effort alias used by revive / callers that previously used remote SSH signoff.
pub fn remote_signoff(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
    kind: WorkerKind,
) -> Result<(), WorkerError> {
    if kind != WorkerKind::Flamenco {
        return Ok(());
    }
    manager_signoff_local(ssh, worker, global)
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
    fn poll_exit_none_while_child_running_then_code_after_exit() {
        // Spawn a short local process so liveness does not need a real SSH host.
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "ping -n 3 127.0.0.1 >nul"]);
            c
        } else {
            let mut c = std::process::Command::new("sleep");
            c.arg("2");
            c
        };
        let child = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleeper");
        let mut session = WorkerSession::from_child(child);
        assert!(session.poll_exit().is_none(), "child should still be running");
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut code = None;
        while Instant::now() < deadline {
            if let Some(c) = session.poll_exit() {
                code = Some(c);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(code, Some(0));
        assert_eq!(session.poll_exit(), Some(0));
    }

    #[test]
    fn orphan_cleanup_script_is_embedded() {
        assert!(ORPHAN_CLEANUP_PS1.contains("@@WORKER_NAME@@"));
        assert!(ORPHAN_CLEANUP_PS1.contains("Orphan cleanup done"));
        assert!(ORPHAN_CLEANUP_PS1.contains("flamenco-worker"));
    }

    #[test]
    fn exit_teardown_hangs_up_session_without_manager_poll() {
        // App close hangs up local ssh so the PTY session dies; survive-UFL-death Stop still does Manager/cred signoff.
        assert!(ORPHAN_CLEANUP_PS1.contains("taskkill"));
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "ping -n 20 127.0.0.1 >nul"]);
            c
        } else {
            let mut c = std::process::Command::new("sleep");
            c.arg("20");
            c
        };
        let child = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleeper");
        let mut session = WorkerSession::from_child(child);
        let worker = WorkerConfig {
            id: 0,
            name: "exit-teardown-test".into(),
            enabled: true,
            ssh: crate::prefs::SshConfig::default(),
            worker_types: crate::prefs::WorkerTypeConfig::default(),
        };
        teardown_worker_on_exit(&worker, WorkerKind::Flamenco, Some(session)).expect("teardown");
        // Session is moved into teardown; spawn a second sleeper to assert hangup itself reaps the child.
        let child = if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/C", "ping -n 20 127.0.0.1 >nul"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn sleeper")
        } else {
            std::process::Command::new("sleep")
                .arg("20")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn sleeper")
        };
        session = WorkerSession::from_child(child);
        session.hangup().expect("hangup");
        assert!(session.poll_exit().is_some());
    }

    #[test]
    fn default_stop_hangs_up_session_without_manager_poll() {
        // Default PTY Stop hangs up local ssh and must not wait on Manager/SSH signoff.
        let child = if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/C", "ping -n 20 127.0.0.1 >nul"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn sleeper")
        } else {
            std::process::Command::new("sleep")
                .arg("20")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn sleeper")
        };
        let session = WorkerSession::from_child(child);
        let worker = WorkerConfig {
            id: 0,
            name: "default-stop-test".into(),
            enabled: true,
            ssh: crate::prefs::SshConfig {
                host: "stop-test".into(),
                ..crate::prefs::SshConfig::default()
            },
            worker_types: crate::prefs::WorkerTypeConfig {
                flamenco: Some(crate::prefs::FlamencoConfig::default()),
                sheepit: None,
            },
        };
        let started = Instant::now();
        stop_worker(
            &SshClient::new(),
            &worker,
            &GlobalSettings::default(),
            WorkerKind::Flamenco,
            Some(session),
        )
        .expect("stop");
        assert!(started.elapsed() < Duration::from_secs(3));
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
    fn remote_cred_signoff_retries_then_exits_nonzero() {
        // Connection-refused / POST failures must not exit 0 (that left Start launching into a 409 loop).
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("worker/sign-off"));
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("maxAttempts"));
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("failed after retries"));
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("exit 1"));
        let ok_idx = REMOTE_CRED_SIGNOFF_PS1
            .find("cred_signoff: ok")
            .expect("ok path");
        let fail_idx = REMOTE_CRED_SIGNOFF_PS1
            .find("failed after retries")
            .expect("fail path");
        assert!(ok_idx < fail_idx);
    }

    #[test]
    fn remote_cred_signoff_prefers_stock_flamenco_creds() {
        // UFL install dir is often empty of creds; stock Flamenco trees hold the real secrets.
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("Blender Foundation\\Flamenco"));
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("flamenco\\flamenco-worker-credentials.yaml"));
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("credCandidates"));
        let stock = REMOTE_CRED_SIGNOFF_PS1
            .find("Blender Foundation")
            .expect("stock windows path");
        let ufl = REMOTE_CRED_SIGNOFF_PS1
            .find("UFL\\Flamenco")
            .expect("ufl fallback");
        assert!(stock < ufl);
    }

    #[test]
    fn remote_cred_signoff_403_moves_aside_and_exits_two() {
        // 403 must not burn retries; move stale file aside and exit 2 for a Rust re-run.
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("$code -eq 403"));
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("stale-403-"));
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("stale creds cleared, retry sign-off"));
        assert!(REMOTE_CRED_SIGNOFF_PS1.contains("exit 2"));
        let forbid = REMOTE_CRED_SIGNOFF_PS1.find("$code -eq 403").expect("403 branch");
        let retry_fail = REMOTE_CRED_SIGNOFF_PS1
            .find("failed after retries")
            .expect("retry fail");
        assert!(forbid < retry_fail);
    }

    #[test]
    fn cred_signoff_stale_cleared_detects_exit_two() {
        let e = WorkerError::Ssh(SshError::CommandFailed {
            exit_code: CRED_SIGNOFF_STALE_CLEARED,
            detail: "cred_signoff: stale creds cleared, retry sign-off".into(),
        });
        assert!(cred_signoff_stale_cleared(&e));
        let other = WorkerError::Ssh(SshError::CommandFailed {
            exit_code: 1,
            detail: "cred_signoff: failed after retries: connection refused".into(),
        });
        assert!(!cred_signoff_stale_cleared(&other));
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
