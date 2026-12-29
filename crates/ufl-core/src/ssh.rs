//! OpenSSH CLI helpers (Avalonia `SshService` parity).
//!
//! Uses system `ssh` / `scp` with `ServerAliveInterval`; parses per-worker `ssh.args`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::prefs::WorkerConfig;
use crate::ps_templates;
pub use crate::ps_templates::encode_powershell_unicode_base64;

const SSH_STDIN_WRAPPER_PS1: &str = include_str!("../scripts/ssh_stdin_wrapper.ps1");
const SSH_SESSION_WRAPPER_PS1: &str = include_str!("../scripts/ssh_session_wrapper.ps1");
const LOCALAPPDATA_PATH_PS1: &str = include_str!("../scripts/localappdata_path.ps1");

/// Cap for short remote ssh commands/scripts so one wedged host cannot pin a batch overnight.
const SSH_CAPTURE_TIMEOUT: Duration = Duration::from_secs(90);
/// LAN SSH + remote PowerShell should print something almost immediately; silence means the session is wedged.
const SSH_SETUP_TIMEOUT: Duration = Duration::from_secs(8);
/// TCP connect on the farm LAN should succeed in well under a second; fail fast and let the farm operator retry.
const SSH_CONNECT_TIMEOUT_SECS: &str = "5";
/// SCP of worker binaries can take longer on a slow link; still must not wait forever.
const SCP_CAPTURE_TIMEOUT: Duration = Duration::from_secs(180);
/// Remote session wrapper prints this before reading the payload so early stdin is not lost on ConPTY.
const SESSION_WRAPPER_READY: &str = "UFL_SESSION_READY";
/// Payload prints this as soon as it starts; ssh staying up is not enough to call Start successful.
const PAYLOAD_READY: &str = "UFL_PAYLOAD_READY";
const SESSION_WRAPPER_WAIT: Duration = Duration::from_secs(15);
const PAYLOAD_READY_WAIT: Duration = Duration::from_secs(20);

/// Parsed SSH target from `WorkerConfig.ssh.host` + `ssh.args`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConnectionParts {
    pub host: String,
    pub options: Vec<String>,
    pub port: Option<u16>,
    pub request_pty: bool,
}

/// SSH / SCP failures.
#[derive(Debug)]
pub enum SshError {
    Io(std::io::Error),
    CommandFailed { exit_code: i32, detail: String },
    /// Non-interactive ssh/scp exceeded the wait cap; the child was killed.
    TimedOut { secs: u64 },
    /// SSH produced no output before the setup cap; the child was killed so Start can retry.
    SetupTimedOut { secs: u64 },
    EmptyLocalAppData { worker: String },
    /// Unix: no `$TERMINAL` / known emulator to host an interactive Attach session.
    NoTerminal,
}

impl std::fmt::Display for SshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "SSH I/O error: {e}"),
            Self::CommandFailed { exit_code, detail } => {
                write!(f, "SSH failed (exit {exit_code}): {detail}")
            }
            Self::TimedOut { secs } => {
                write!(f, "SSH timed out after {secs}s (child killed)")
            }
            Self::SetupTimedOut { secs } => {
                write!(
                    f,
                    "SSH produced no output in {secs}s (session wedged; child killed)"
                )
            }
            Self::EmptyLocalAppData { worker } => {
                write!(f, "Unable to read LocalAppData path on {worker}")
            }
            Self::NoTerminal => write!(
                f,
                "No terminal emulator found for Attach; set $TERMINAL or install x-terminal-emulator"
            ),
        }
    }
}

impl std::error::Error for SshError {}

impl From<std::io::Error> for SshError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

/// Remote worker OS (used to pick platform-matching Flamenco tools).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteOs {
    Windows,
    Linux,
}

impl RemoteOs {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
        }
    }
}

/// OpenSSH client with a small LocalAppData / OS cache per worker name.
#[derive(Debug, Default)]
pub struct SshClient {
    base_path_cache: Mutex<HashMap<String, PathBuf>>,
    os_cache: Mutex<HashMap<String, RemoteOs>>,
}

fn ssh_exe() -> &'static str {
    if cfg!(windows) {
        "ssh.exe"
    } else {
        "ssh"
    }
}

fn scp_exe() -> &'static str {
    if cfg!(windows) {
        "scp.exe"
    } else {
        "scp"
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Options that take a following argument (Avalonia list).
fn options_with_args() -> HashSet<&'static str> {
    HashSet::from([
        "-i", "-o", "-c", "-D", "-E", "-F", "-I", "-J", "-L", "-l", "-m", "-O", "-Q", "-R", "-S",
        "-W", "-w",
    ])
}

impl SshClient {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse free-form OpenSSH args; `default_host` is `worker.ssh.host`.
    pub fn parse_connection_parts(raw_args: &str, default_host: &str) -> SshConnectionParts {
        let mut parts = SshConnectionParts {
            host: default_host.to_string(),
            options: Vec::new(),
            port: None,
            request_pty: false,
        };
        if raw_args.trim().is_empty() {
            return parts;
        }

        let tokens: Vec<&str> = raw_args.split_whitespace().collect();
        let with_args = options_with_args();
        let mut target_host: Option<String> = None;
        let mut i = 0;
        while i < tokens.len() {
            let token = tokens[i];
            if token == "-t" || token == "-tt" {
                parts.request_pty = true;
                i += 1;
                continue;
            }
            if token == "-p" && i + 1 < tokens.len() {
                if let Ok(p) = tokens[i + 1].parse::<u16>() {
                    parts.port = Some(p);
                    i += 2;
                    continue;
                }
            }
            if token.starts_with('-') {
                parts.options.push(token.to_string());
                if with_args.contains(token) && i + 1 < tokens.len() {
                    parts.options.push(tokens[i + 1].to_string());
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if target_host.is_none() {
                target_host = Some(token.to_string());
                i += 1;
                continue;
            }
            parts.options.push(token.to_string());
            i += 1;
        }

        if let Some(h) = target_host {
            parts.host = h;
        }
        parts
    }

    /// Build `ssh` argv (without remote command).
    pub fn build_ssh_args(parts: &SshConnectionParts, interactive: bool) -> Vec<String> {
        let mut args = vec![
            "-o".into(),
            format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_SECS}"),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ServerAliveInterval=15".into(),
            "-o".into(),
            "ServerAliveCountMax=3".into(),
        ];
        if interactive && parts.request_pty {
            args.push("-t".into());
        } else if !interactive {
            args.push("-T".into());
        }
        args.extend(parts.options.clone());
        if let Some(port) = parts.port {
            args.push("-p".into());
            args.push(port.to_string());
        }
        args.push(parts.host.clone());
        args
    }

    /// Session argv. `force_pty` emits `-tt` so a PTY is allocated even though UFL pipes ssh stdin (a single `-t` is RequestTTY yes and skips PTY without a local TTY). When false, keep `-t` so workers can survive UFL death.
    pub fn session_ssh_args(parts: &SshConnectionParts, force_pty: bool) -> Vec<String> {
        let mut parts = parts.clone();
        parts.request_pty = true;
        let mut args = Self::build_ssh_args(&parts, true);
        if force_pty {
            if let Some(flag) = args.iter_mut().find(|a| a.as_str() == "-t") {
                *flag = "-tt".into();
            }
        }
        args
    }

    /// Build `scp` option argv (without local/remote paths).
    pub fn build_scp_args(parts: &SshConnectionParts) -> Vec<String> {
        let mut args = vec![
            "-o".into(),
            format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_SECS}"),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ServerAliveInterval=15".into(),
            "-o".into(),
            "ServerAliveCountMax=3".into(),
        ];
        args.extend(parts.options.clone());
        if let Some(port) = parts.port {
            args.push("-P".into());
            args.push(port.to_string());
        }
        args
    }

    fn parts_for(worker: &WorkerConfig) -> SshConnectionParts {
        // Prefer configured port when args omit -p.
        let mut parts = Self::parse_connection_parts(&worker.ssh.args, &worker.ssh.host);
        if parts.port.is_none() && worker.ssh.port != 0 {
            parts.port = Some(worker.ssh.port);
        }
        parts
    }

    /// Run a remote command string (last ssh argv).
    pub fn execute_remote_command(
        &self,
        worker: &WorkerConfig,
        command: &str,
        interactive: bool,
    ) -> Result<String, SshError> {
        let parts = Self::parts_for(worker);
        let mut args = Self::build_ssh_args(&parts, interactive);
        args.push(command.to_string());
        run_capture(
            ssh_exe(),
            &args,
            None,
            interactive,
            SSH_CAPTURE_TIMEOUT,
            Some(SSH_SETUP_TIMEOUT),
        )
    }

    /// Pipe a PowerShell script to the remote host via stdin.
    ///
    /// Avoids `powershell -Command -`, which silently stops at multiline `{` blocks over SSH.
    /// Instead an EncodedCommand wrapper writes stdin to a temp `.ps1` and runs it with `&`.
    pub fn execute_remote_script(
        &self,
        worker: &WorkerConfig,
        script: &str,
        interactive: bool,
    ) -> Result<String, SshError> {
        let parts = Self::parts_for(worker);
        let mut args = Self::build_ssh_args(&parts, interactive);
        // Wrapper must stay small (EncodedCommand / argv limits). Script body rides on stdin.
        // UTF-8 *without* BOM; a BOM makes `& $p` treat ﻿# as a command name and fail.
        let wrapper = ps_templates::minify_for_encoded_command(SSH_STDIN_WRAPPER_PS1);
        let encoded = encode_powershell_unicode_base64(&wrapper);
        args.push(format!(
            "powershell -NoLogo -NoProfile -NonInteractive -OutputFormat Text -ExecutionPolicy Bypass -EncodedCommand {encoded}"
        ));
        // Editors sometimes save scripts with a UTF-8 BOM; strip so remote `& $p` stays valid.
        let script = script.strip_prefix('\u{feff}').unwrap_or(script);
        run_capture(
            ssh_exe(),
            &args,
            Some(script),
            interactive,
            SSH_CAPTURE_TIMEOUT,
            Some(SSH_SETUP_TIMEOUT),
        )
    }

    /// Detect remote OS (`uname -s`, with a Windows fallback). Cached per worker name.
    pub fn remote_os(&self, worker: &WorkerConfig) -> Result<RemoteOs, SshError> {
        if let Ok(cache) = self.os_cache.lock() {
            if let Some(os) = cache.get(&worker.name) {
                return Ok(*os);
            }
        }

        let os = match self.execute_remote_command(worker, "uname -s", false) {
            Ok(out) => match parse_uname_os(out.trim()) {
                Some(os) => os,
                None => self.probe_windows_os(worker)?,
            },
            Err(_) => self.probe_windows_os(worker)?,
        };

        if let Ok(mut cache) = self.os_cache.lock() {
            cache.insert(worker.name.clone(), os);
        }
        Ok(os)
    }

    fn probe_windows_os(&self, worker: &WorkerConfig) -> Result<RemoteOs, SshError> {
        // Windows OpenSSH usually has no uname; confirm via env before assuming.
        let out = self.execute_remote_command(
            worker,
            "powershell -NoLogo -NoProfile -NonInteractive -Command \"$env:OS\"",
            false,
        )?;
        if out.to_ascii_lowercase().contains("windows") {
            Ok(RemoteOs::Windows)
        } else {
            Err(SshError::CommandFailed {
                exit_code: 1,
                detail: format!(
                    "could not determine OS for {}: uname failed and OS env was {:?}",
                    worker.name,
                    out.trim()
                ),
            })
        }
    }

    /// Resolve `%LocalAppData%\UnifiedWorkers` on the remote host (cached by worker name).
    pub fn worker_base_path(&self, worker: &WorkerConfig) -> Result<PathBuf, SshError> {
        if let Ok(cache) = self.base_path_cache.lock() {
            if let Some(p) = cache.get(&worker.name) {
                return Ok(p.clone());
            }
        }

        let script_block = ps_templates::minify_for_encoded_command(LOCALAPPDATA_PATH_PS1);
        let encoded = encode_powershell_unicode_base64(&script_block);
        let remote_cmd = format!(
            "powershell -NoLogo -NoProfile -NonInteractive -OutputFormat Text -ExecutionPolicy Bypass -EncodedCommand {encoded}"
        );
        let output = self.execute_remote_command(worker, &remote_cmd, false)?;
        let base = output
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .last()
            .unwrap_or("")
            .to_string();
        if base.is_empty() {
            return Err(SshError::EmptyLocalAppData {
                worker: worker.name.clone(),
            });
        }
        let final_path = Path::new(&base).join("UnifiedWorkers");
        if let Ok(mut cache) = self.base_path_cache.lock() {
            cache.insert(worker.name.clone(), final_path.clone());
        }
        Ok(final_path)
    }

    /// Copy a local file to `host:remote_path` via scp.
    ///
    /// Parent directories must already exist. Never embed `"` in the remote argv — `Command::args`
    /// already passes one argument, and Windows OpenSSH turns `host:"C:/…"` into `""C:/…""`.
    pub fn copy_file_to_remote(
        &self,
        worker: &WorkerConfig,
        local_path: &Path,
        remote_path: &str,
    ) -> Result<(), SshError> {
        let parts = Self::parts_for(worker);
        let mut args = Self::build_scp_args(&parts);
        args.push(local_path.display().to_string());
        let mut posix = remote_path.replace('\\', "/");
        // Windows OpenSSH often wants /C:/Users/... for absolute drive paths.
        if posix.len() >= 2 && posix.as_bytes()[1] == b':' && !posix.starts_with('/') {
            posix.insert(0, '/');
        }
        // Single argv (spaces OK); do not add shell-style quotes.
        args.push(format!("{}:{}", parts.host, posix));
        run_capture(scp_exe(), &args, None, false, SCP_CAPTURE_TIMEOUT, None)?;
        Ok(())
    }

    /// Open an interactive SSH session running `remote_command` (Avalonia Attach).
    ///
    /// Forces a PTY (`-t`) so remote PowerShell can interact. Does not wait for exit.
    pub fn start_interactive_ssh(
        &self,
        worker: &WorkerConfig,
        remote_command: &str,
    ) -> Result<(), SshError> {
        let mut parts = Self::parts_for(worker);
        // Attach always needs a TTY even if ssh.args omitted -t.
        parts.request_pty = true;
        let mut args = Self::build_ssh_args(&parts, true);
        args.push(remote_command.to_string());
        spawn_interactive_ssh(ssh_exe(), &args)
    }

    /// Legacy-style long-lived worker session: `ssh -tt` (or `-t` when workers may survive UFL death) + PowerShell running `script`.
    ///
    /// Does not wait. `force_pty` uses `-tt` so client death drops the session job and the worker exits. Keeps stdin open so callers can send Ctrl+C (`0x03`) for Flamenco signoff (same as typing Ctrl+C in a WT tab). Uses a sentinel-ended stdin upload so large payloads never hit argv limits and stdin is not closed after the script starts.
    pub fn spawn_session_script(
        &self,
        worker: &WorkerConfig,
        script: &str,
        force_pty: bool,
    ) -> Result<SessionChild, SshError> {
        let mut parts = Self::parts_for(worker);
        parts.request_pty = true;
        let mut args = Self::session_ssh_args(&parts, force_pty);
        // Read lines until sentinel (not ReadToEnd) so the SSH stdin pipe stays open for Ctrl+C.
        let wrapper = ps_templates::minify_for_encoded_command(SSH_SESSION_WRAPPER_PS1);
        let encoded = encode_powershell_unicode_base64(&wrapper);
        // Interactive session (not -NonInteractive): ConPTY so remote Ctrl+C reaches Flamenco.
        args.push(format!(
            "powershell -NoLogo -NoProfile -ExecutionPolicy Bypass -EncodedCommand {encoded}"
        ));
        let script = script.strip_prefix('\u{feff}').unwrap_or(script);
        spawn_session_ssh(ssh_exe(), &args, script)
    }
}

/// Local `ssh -tt` child with stdin held open for PTY Ctrl+C signoff.
pub struct SessionChild {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
}

/// Drain a session pipe and report handshake markers; keep reading so a full buffer cannot stall ssh.
fn drain_session_pipe(pipe: Option<impl Read + Send + 'static>, markers: mpsc::Sender<String>) {
    thread::spawn(move || {
        let Some(pipe) = pipe else {
            return;
        };
        let mut reader = BufReader::new(pipe);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if line.contains(SESSION_WRAPPER_READY) {
                        let _ = markers.send(SESSION_WRAPPER_READY.to_string());
                    }
                    if line.contains(PAYLOAD_READY) {
                        let _ = markers.send(PAYLOAD_READY.to_string());
                    }
                }
                Err(_) => break,
            }
        }
    });
}

/// Wait until `want` appears on the session pipes, or the ssh child dies / the cap expires.
fn wait_for_session_marker(
    child: &mut Child,
    rx: &mpsc::Receiver<String>,
    want: &str,
    timeout: Duration,
    saw_payload: &mut bool,
) -> Result<(), SshError> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(SshError::CommandFailed {
                exit_code: status.code().unwrap_or(-1),
                detail: "SSH worker session exited immediately (remote script failed to stay up)"
                    .into(),
            });
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SshError::CommandFailed {
                exit_code: -1,
                detail: format!("SSH session produced no {want} in {}s", timeout.as_secs()),
            });
        }
        match rx.recv_timeout(Duration::from_millis(50).min(left)) {
            Ok(got) if got == want => return Ok(()),
            Ok(got) if got == PAYLOAD_READY => *saw_payload = true,
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(SshError::CommandFailed {
                    exit_code: -1,
                    detail: "SSH session output closed before payload ready".into(),
                });
            }
        }
    }
}

/// Spawn ssh without waiting; handshake, upload script via stdin + sentinel; keep stdin open.
///
/// Always `CREATE_NO_WINDOW` on Windows; no artist-visible console. App exit hangs up by closing this ssh -tt child so the remote PTY drops.
fn spawn_session_ssh(exe: &str, args: &[String], stdin_text: &str) -> Result<SessionChild, SshError> {
    // Windows ConPTY ReadLine wants CRLF; bare LF can make the wrapper mis-parse or exit early on some hosts.
    let body = stdin_text.replace("\r\n", "\n").replace('\r', "\n");
    let mut upload = body.replace('\n', "\r\n");
    if !upload.ends_with("\r\n") {
        upload.push_str("\r\n");
    }
    upload.push_str("__UFL_SCRIPT_END__\r\n");

    // One retry: some hosts drop the first ssh -tt right after a prior cleanup session.
    let mut last_err = SshError::CommandFailed {
        exit_code: -1,
        detail: "SSH worker session exited immediately (remote script failed to stay up)".into(),
    };
    for attempt in 1..=2 {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .current_dir(home_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn()?;
        let mut stdin = child.stdin.take().ok_or_else(|| SshError::CommandFailed {
            exit_code: -1,
            detail: "SSH session stdin not available".into(),
        })?;
        let (tx, rx) = mpsc::channel();
        drain_session_pipe(child.stdout.take(), tx.clone());
        drain_session_pipe(child.stderr.take(), tx);
        let mut saw_payload = false;
        // Do not upload until the wrapper is reading; ConPTY can drop stdin that arrives too early.
        if let Err(e) = wait_for_session_marker(
            &mut child,
            &rx,
            SESSION_WRAPPER_READY,
            SESSION_WRAPPER_WAIT,
            &mut saw_payload,
        ) {
            last_err = e;
            let _ = child.kill();
            let _ = child.wait();
            if attempt == 1 {
                thread::sleep(Duration::from_millis(500));
                continue;
            }
            return Err(last_err);
        }
        if let Err(e) = stdin.write_all(upload.as_bytes()).and_then(|_| stdin.flush()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.into());
        }
        if !saw_payload {
            if let Err(e) = wait_for_session_marker(
                &mut child,
                &rx,
                PAYLOAD_READY,
                PAYLOAD_READY_WAIT,
                &mut saw_payload,
            ) {
                last_err = e;
                let _ = child.kill();
                let _ = child.wait();
                if attempt == 1 {
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
                return Err(last_err);
            }
        }
        match child.try_wait()? {
            Some(status) => {
                last_err = SshError::CommandFailed {
                    exit_code: status.code().unwrap_or(-1),
                    detail: "SSH worker session exited immediately (remote script failed to stay up)"
                        .into(),
                };
                if attempt == 1 {
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
                return Err(last_err);
            }
            None => {
                return Ok(SessionChild {
                    child,
                    stdin: Some(stdin),
                });
            }
        }
    }
    Err(last_err)
}

fn spawn_interactive_ssh(exe: &str, args: &[String]) -> Result<(), SshError> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .current_dir(home_dir())
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .creation_flags(CREATE_NEW_CONSOLE);
        cmd.spawn()?;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        // Prefer $TERMINAL -e ssh ..., then common emulators; never block the GUI.
        let ssh_cmdline = {
            let mut parts = vec![shell_quote(exe)];
            for a in args {
                parts.push(shell_quote(a));
            }
            parts.join(" ")
        };

        if let Ok(term) = std::env::var("TERMINAL") {
            if !term.trim().is_empty() {
                let mut cmd = Command::new(term.trim());
                cmd.arg("-e").arg("sh").arg("-c").arg(&ssh_cmdline);
                cmd.current_dir(home_dir());
                match cmd.spawn() {
                    Ok(_) => return Ok(()),
                    Err(_) => { /* try fallbacks */ }
                }
            }
        }

        for candidate in [
            "x-terminal-emulator",
            "kitty",
            "alacritty",
            "wezterm",
            "ghostty",
            "konsole",
            "gnome-terminal",
        ] {
            let mut cmd = Command::new(candidate);
            // gnome-terminal wants --; others usually accept -e.
            if candidate == "gnome-terminal" {
                cmd.arg("--").arg("sh").arg("-c").arg(&ssh_cmdline);
            } else if candidate == "wezterm" {
                cmd.arg("start").arg("--").arg("sh").arg("-c").arg(&ssh_cmdline);
            } else {
                cmd.arg("-e").arg("sh").arg("-c").arg(&ssh_cmdline);
            }
            cmd.current_dir(home_dir());
            if cmd.spawn().is_ok() {
                return Ok(());
            }
        }

        Err(SshError::NoTerminal)
    }
}

#[cfg(not(windows))]
fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:@=".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn parse_uname_os(uname: &str) -> Option<RemoteOs> {
    let s = uname.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if s.contains("linux") {
        return Some(RemoteOs::Linux);
    }
    // Git/MSYS uname on Windows: MINGW64_NT-10.0, MSYS_NT-…, CYGWIN_NT-…
    if s.contains("mingw") || s.contains("msys") || s.contains("cygwin") || s.contains("windows") {
        return Some(RemoteOs::Windows);
    }
    None
}

fn run_capture(
    exe: &str,
    args: &[String],
    stdin_text: Option<&str>,
    interactive: bool,
    timeout: Duration,
    setup_timeout: Option<Duration>,
) -> Result<String, SshError> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .current_dir(home_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_text.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    if !interactive {
        // Best-effort hide on Windows is handled by CREATE_NO_WINDOW when available.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    }

    let mut child = cmd.spawn()?;
    // Drain pipes / write stdin off-thread so a full buffer cannot deadlock the wait loop.
    let stdin_join = stdin_text.map(|text| {
        let data = text.as_bytes().to_vec();
        let stdin = child.stdin.take();
        thread::spawn(move || {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(&data);
            }
        })
    });
    let saw_output = Arc::new(AtomicBool::new(false));
    let stdout_join = {
        let stdout = child.stdout.take();
        let saw = Arc::clone(&saw_output);
        thread::spawn(move || read_pipe(stdout, saw))
    };
    let stderr_join = {
        let stderr = child.stderr.take();
        let saw = Arc::clone(&saw_output);
        thread::spawn(move || read_pipe(stderr, saw))
    };

    let status = if interactive {
        child.wait()?
    } else {
        wait_child_timeout(&mut child, timeout, setup_timeout, &saw_output)?
    };
    if let Some(h) = stdin_join {
        let _ = h.join();
    }
    let stdout_raw = stdout_join.join().unwrap_or_default();
    let stderr_raw = stderr_join.join().unwrap_or_default();
    // Normalize both streams so UI modals / status never see PS7 ANSI or CLIXML blobs.
    let stdout = normalize_captured_stream(&String::from_utf8_lossy(&stdout_raw));
    let stderr = normalize_captured_stream(&String::from_utf8_lossy(&stderr_raw));
    if !status.success() && !interactive {
        let detail = if stderr.trim().is_empty() {
            stdout
        } else if stdout.trim().is_empty() {
            stderr
        } else {
            format!("{stdout}\n\n=== STDERR ===\n{stderr}")
        };
        return Err(SshError::CommandFailed {
            exit_code: status.code().unwrap_or(-1),
            detail,
        });
    }
    let mut result = stdout;
    if !stderr.trim().is_empty() && !interactive {
        if result.trim().is_empty() {
            result = stderr;
        } else {
            result = format!("{result}\n\n=== STDERR ===\n{stderr}");
        }
    }
    Ok(result)
}

fn read_pipe(pipe: Option<impl Read>, saw_output: Arc<AtomicBool>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        let mut tmp = [0u8; 4096];
        loop {
            match pipe.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    saw_output.store(true, Ordering::SeqCst);
                    buf.extend_from_slice(&tmp[..n]);
                }
                Err(_) => break,
            }
        }
    }
    buf
}

/// Poll `try_wait` until exit or `timeout`; kill the child so a wedged ssh cannot hang Start.
///
/// When `setup_timeout` is set, silence past that cap is treated as a wedged connect/setup rather than a slow script.
fn wait_child_timeout(
    child: &mut Child,
    timeout: Duration,
    setup_timeout: Option<Duration>,
    saw_output: &AtomicBool,
) -> Result<ExitStatus, SshError> {
    let start = Instant::now();
    let deadline = start + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if let Some(setup) = setup_timeout {
            if !saw_output.load(Ordering::SeqCst) && start.elapsed() >= setup {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SshError::SetupTimedOut {
                    secs: setup.as_secs(),
                });
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SshError::TimedOut {
                secs: timeout.as_secs(),
            });
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Strip ANSI + CLIXML so captured SSH text is safe for egui modals and status lines.
fn normalize_captured_stream(s: &str) -> String {
    strip_powershell_clixml(&strip_ansi_escapes(s))
}

/// Remove CSI / OSC ANSI sequences (PowerShell 7 colors stderr with SGR).
fn strip_ansi_escapes(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                // CSI: ESC [ … final-byte in @-~
                b'[' => {
                    i += 1;
                    while i < bytes.len() {
                        let b = bytes[i];
                        i += 1;
                        if (0x40..=0x7e).contains(&b) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] … BEL or ESC \
                b']' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                // Other single-char escapes (e.g. ESC c); skip one byte.
                _ => i += 1,
            }
            continue;
        }
        // Copy one UTF-8 scalar without splitting multi-byte sequences.
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Drop PowerShell CLIXML progress blobs from stderr (they break "last line" parsers).
fn strip_powershell_clixml(s: &str) -> String {
    let mut out = String::new();
    let mut in_clixml = false;
    for line in s.lines() {
        let t = line.trim();
        if t.starts_with("#< CLIXML") || t.starts_with("#<CLIXML") {
            in_clixml = true;
            continue;
        }
        if in_clixml {
            if t.ends_with("</Objs>") || t.is_empty() && out.ends_with("</Objs>") {
                in_clixml = false;
            }
            // CLIXML is typically one long line; leave mode after any Objs close.
            if t.contains("</Objs>") {
                in_clixml = false;
            }
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn parse_host_port_and_identity() {
        let parts = SshClient::parse_connection_parts("-i ~/.ssh/id_ed25519 -p 2222 box", "fallback");
        assert_eq!(parts.host, "box");
        assert_eq!(parts.port, Some(2222));
        assert_eq!(
            parts.options,
            vec!["-i".to_string(), "~/.ssh/id_ed25519".to_string()]
        );
    }

    #[test]
    fn parse_jump_and_default_host() {
        let parts = SshClient::parse_connection_parts("-J jump@gw", "worker.local");
        assert_eq!(parts.host, "worker.local");
        assert_eq!(parts.options, vec!["-J".to_string(), "jump@gw".to_string()]);
    }

    #[test]
    fn build_ssh_args_noninteractive() {
        let parts = SshConnectionParts {
            host: "h".into(),
            options: vec!["-i".into(), "key".into()],
            port: Some(22),
            request_pty: false,
        };
        let args = SshClient::build_ssh_args(&parts, false);
        assert!(args.contains(&"-T".to_string()));
        assert!(args.windows(2).any(|w| w[0] == "-p" && w[1] == "22"));
        assert!(args.iter().any(|a| a == "ConnectTimeout=5"));
        assert!(args.iter().any(|a| a == "BatchMode=yes"));
        assert_eq!(args.last().map(String::as_str), Some("h"));
    }

    #[test]
    fn build_ssh_args_interactive_pty() {
        let parts = SshConnectionParts {
            host: "h".into(),
            options: vec![],
            port: None,
            request_pty: true,
        };
        let args = SshClient::build_ssh_args(&parts, true);
        assert!(args.contains(&"-t".to_string()));
        assert!(!args.contains(&"-tt".to_string()));
        assert!(!args.contains(&"-T".to_string()));
    }

    #[test]
    fn session_ssh_args_force_pty_without_local_tty() {
        // Piped session stdin is not a TTY; -tt is RequestTTY force so disconnect still kills the remote tree.
        let parts = SshConnectionParts {
            host: "h".into(),
            options: vec![],
            port: None,
            request_pty: true,
        };
        let args = SshClient::session_ssh_args(&parts, true);
        assert!(args.contains(&"-tt".to_string()));
        assert!(!args.contains(&"-t".to_string()));
        assert!(!args.contains(&"-T".to_string()));
    }

    #[test]
    fn session_ssh_args_survive_ufl_death_keeps_single_t() {
        // Opt-in survive mode keeps `-t` so piped stdin does not force a PTY and workers can outlive UFL.
        let parts = SshConnectionParts {
            host: "h".into(),
            options: vec![],
            port: None,
            request_pty: true,
        };
        let args = SshClient::session_ssh_args(&parts, false);
        assert!(args.contains(&"-t".to_string()));
        assert!(!args.contains(&"-tt".to_string()));
        assert!(!args.contains(&"-T".to_string()));
    }

    #[test]
    fn session_wrapper_announces_ready_before_reading_stdin() {
        // Upload waits for this marker so ConPTY cannot drop the payload before ReadLine starts.
        let ready = SSH_SESSION_WRAPPER_PS1
            .find(SESSION_WRAPPER_READY)
            .expect("session ready marker");
        let read = SSH_SESSION_WRAPPER_PS1
            .find("ReadLine")
            .expect("stdin read");
        assert!(ready < read);
    }

    #[test]
    fn unicode_base64_roundtrip_prefix() {
        let b64 = encode_powershell_unicode_base64("Write-Host 'hi'");
        assert!(!b64.is_empty());
        // Decoded must be even-length UTF-16LE
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .expect("b64");
        assert_eq!(raw.len() % 2, 0);
    }

    #[test]
    fn parse_uname_linux_and_mingw() {
        assert_eq!(parse_uname_os("Linux"), Some(RemoteOs::Linux));
        assert_eq!(
            parse_uname_os("MINGW64_NT-10.0-19045"),
            Some(RemoteOs::Windows)
        );
        assert_eq!(parse_uname_os("Darwin"), None);
    }

    #[test]
    fn scp_remote_target_has_no_embedded_quotes() {
        // Regression: host:"/C:/Program Files/…" became ""/C:/…"" under Windows scp.
        let posix = "/C:/Program Files/Blender Foundation/Flamenco/flamenco-worker.exe";
        let remote = format!("{}:{}", "worker-host", posix);
        assert!(!remote.contains('"'), "{remote}");
        assert!(remote.contains("Program Files"));
    }

    #[test]
    fn strip_clixml_keeps_real_stderr() {
        let raw = "real error\n#< CLIXML\n<Objs>progress</Objs>\nmore";
        let cleaned = strip_powershell_clixml(raw);
        assert!(cleaned.contains("real error"));
        assert!(cleaned.contains("more"));
        assert!(!cleaned.contains("CLIXML"));
        assert!(!cleaned.contains("progress"));
    }

    #[test]
    fn capture_timeout_kills_hung_child() {
        let start = Instant::now();
        #[cfg(windows)]
        let err = run_capture(
            "powershell",
            &[
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 30".into(),
            ],
            None,
            false,
            Duration::from_secs(1),
            None,
        )
        .unwrap_err();
        #[cfg(not(windows))]
        let err = run_capture(
            "sleep",
            &["30".into()],
            None,
            false,
            Duration::from_secs(1),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, SshError::TimedOut { secs: 1 }));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn setup_timeout_kills_silent_child() {
        // A wedged SSH setup prints nothing; do not sit on the long capture cap.
        let start = Instant::now();
        #[cfg(windows)]
        let err = run_capture(
            "powershell",
            &[
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 30".into(),
            ],
            None,
            false,
            Duration::from_secs(20),
            Some(Duration::from_secs(1)),
        )
        .unwrap_err();
        #[cfg(not(windows))]
        let err = run_capture(
            "sleep",
            &["30".into()],
            None,
            false,
            Duration::from_secs(20),
            Some(Duration::from_secs(1)),
        )
        .unwrap_err();
        assert!(matches!(err, SshError::SetupTimedOut { secs: 1 }));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn strip_ansi_removes_ps7_sgr() {
        let raw = "\x1b[31;1mGet-Item:\x1b[0m Cannot find path '/home/worker/.local/share/UFL/Flamenco/flamenco-worker.yaml'";
        let cleaned = strip_ansi_escapes(raw);
        assert_eq!(
            cleaned,
            "Get-Item: Cannot find path '/home/worker/.local/share/UFL/Flamenco/flamenco-worker.yaml'"
        );
        assert!(!cleaned.contains('\u{1b}'));
        let normalized = normalize_captured_stream(raw);
        assert_eq!(normalized, cleaned);
    }
}
