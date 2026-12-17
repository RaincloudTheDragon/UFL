//! Remote worker start/stop via OpenSSH + scripts under `scripts/` (Avalonia parity).

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::Deserialize;

use crate::flamenco;
use crate::prefs::{GlobalSettings, WorkerConfig};
use crate::ps_templates;
use crate::sheepit;
use crate::ssh::{SshClient, SshError};

/// Long-running remote controller (deployed to UnifiedWorkers/controller.ps1).
const CONTROLLER_PS1: &str = include_str!("../scripts/remote_worker_controller.ps1");
const GET_WORKER_STATUS_PS1: &str = include_str!("../scripts/get_worker_status.ps1");
const GATHER_DIAGNOSTICS_PS1: &str = include_str!("../scripts/gather_diagnostics.ps1");
const START_ENSURE_PS1: &str = include_str!("../scripts/start_ensure.ps1");
const STOP_WORKER_PS1: &str = include_str!("../scripts/stop_worker.ps1");
/// Log-tail helper deployed as UnifiedWorkers/attach-helper.ps1.
const ATTACH_HELPER_PS1: &str = include_str!("../scripts/remote_worker_attach.ps1");

/// Worker backend type string used on the remote (`sheepit` / `flamenco`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Remote `worker-info.json` subset.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct WorkerStatus {
    pub status: Option<String>,
    pub worker_pid: Option<i64>,
    pub error_message: Option<String>,
}

/// Start/stop/deploy errors.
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

fn staging_temp_file(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("ufl-{prefix}-{nanos}.ps1"))
}

/// SCP a small helper script into remote UnifiedWorkers (avoids giant Base64-in-script deploys).
fn scp_helper_script(
    ssh: &SshClient,
    worker: &WorkerConfig,
    contents: &str,
    remote_name: &str,
) -> Result<(), WorkerError> {
    let remote_base = ssh.worker_base_path(worker)?;
    let remote_dir = remote_base.to_string_lossy().replace('/', "\\");
    let ensure = format!(
        "$ProgressPreference='SilentlyContinue'; New-Item -ItemType Directory -Path '{dir}' -Force | Out-Null; Write-Output 'ok'",
        dir = remote_dir.replace('\'', "''")
    );
    ssh.execute_remote_script(worker, &ensure, false)?;

    let local = staging_temp_file(remote_name);
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    fs::write(&local, contents)
        .map_err(|e| WorkerError::Payload(format!("stage {remote_name}: {e}")))?;
    let remote_path = format!(
        "{}\\{}",
        remote_dir.trim_end_matches(['\\', '/']),
        remote_name
    );
    let result = ssh.copy_file_to_remote(worker, &local, &remote_path);
    let _ = fs::remove_file(&local);
    result?;
    Ok(())
}

/// Deploy embedded controller.ps1 to remote `%LocalAppData%\UnifiedWorkers`.
pub fn deploy_controller(ssh: &SshClient, worker: &WorkerConfig) -> Result<(), WorkerError> {
    scp_helper_script(ssh, worker, CONTROLLER_PS1, "controller.ps1")
}

/// SCP controller only when absent or byte-length differs (keeps Start closer to one-shot legacy SSH).
fn deploy_controller_if_needed(ssh: &SshClient, worker: &WorkerConfig) -> Result<(), WorkerError> {
    let remote_base = ssh.worker_base_path(worker)?;
    let remote_path = format!(
        "{}\\controller.ps1",
        remote_base
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches(['\\', '/'])
    );
    let expected = CONTROLLER_PS1.len();
    let check = format!(
        "$p='{path}'; if (Test-Path -LiteralPath $p) {{ (Get-Item -LiteralPath $p).Length }} else {{ 'MISSING' }}",
        path = remote_path.replace('\'', "''")
    );
    let out = ssh.execute_remote_script(worker, &check, false).unwrap_or_default();
    let line = out
        .lines()
        .map(str::trim)
        .rev()
        .find(|l| !l.is_empty())
        .unwrap_or("MISSING");
    if line.parse::<usize>().ok() == Some(expected) {
        crate::log::worker(
            &worker.name,
            format!("start: controller up-to-date ({expected} bytes)"),
        );
        return Ok(());
    }
    crate::log::worker(
        &worker.name,
        format!("start: deploying controller ({line} -> {expected} bytes)"),
    );
    deploy_controller(ssh, worker)
}

/// Deploy embedded attach-helper.ps1 to remote `%LocalAppData%\UnifiedWorkers`.
pub fn deploy_attach_helper(ssh: &SshClient, worker: &WorkerConfig) -> Result<(), WorkerError> {
    scp_helper_script(ssh, worker, ATTACH_HELPER_PS1, "attach-helper.ps1")
}

/// Deploy attach helper and open an interactive SSH log session (Avalonia `AttachToWorkerAsync`).
pub fn attach_worker(
    ssh: &SshClient,
    worker: &WorkerConfig,
    kind: WorkerKind,
) -> Result<(), WorkerError> {
    ensure_worker_ready(worker, kind)?;
    deploy_attach_helper(ssh, worker)?;

    let remote_base = ssh.worker_base_path(worker)?;
    // Remote is Windows; keep backslashes for PowerShell -Command quoting.
    let remote_helper = format!(
        "{}\\attach-helper.ps1",
        remote_base.to_string_lossy().trim_end_matches(['\\', '/']).replace('/', "\\")
    );
    let escaped_helper = remote_helper.replace('\'', "''");
    // Match Avalonia: -Command "& '…\attach-helper.ps1' -WorkerName "…" -WorkerType "…""
    let remote_cmd = format!(
        "powershell.exe -NoLogo -NoProfile -NoExit -ExecutionPolicy Bypass -Command \"& '{escaped_helper}' -WorkerName \"{}\" -WorkerType \"{}\"\"",
        worker.name,
        kind.as_str()
    );
    ssh.start_interactive_ssh(worker, &remote_cmd)?;
    Ok(())
}

fn get_worker_status(
    ssh: &SshClient,
    worker: &WorkerConfig,
    kind: WorkerKind,
) -> Result<Option<WorkerStatus>, WorkerError> {
    let script = ps_templates::fill(
        GET_WORKER_STATUS_PS1,
        &[
            ("WORKER_TYPE", kind.as_str()),
            ("WORKER_NAME", &worker.name),
        ],
    );
    let output = match ssh.execute_remote_script(worker, &script, false) {
        Ok(o) => o,
        Err(_) => return Ok(None),
    };
    if output.trim().is_empty() {
        return Ok(None);
    }
    let json_text = extract_json_object(&output);
    let Some(json_text) = json_text else {
        return Ok(None);
    };
    match serde_json::from_str::<WorkerStatus>(&json_text) {
        Ok(s) => Ok(Some(s)),
        Err(_) => Ok(None),
    }
}

fn extract_json_object(output: &str) -> Option<String> {
    if let Some(line) = output.lines().map(str::trim).find(|l| l.starts_with('{')) {
        return Some(line.to_string());
    }
    let start = output.find('{')?;
    let end = output.rfind('}')?;
    if end > start {
        Some(output[start..=end].to_string())
    } else {
        None
    }
}

fn gather_diagnostics(ssh: &SshClient, worker: &WorkerConfig, kind: WorkerKind) -> String {
    let script = ps_templates::fill(
        GATHER_DIAGNOSTICS_PS1,
        &[
            ("WORKER_TYPE", kind.as_str()),
            ("WORKER_NAME", &worker.name),
        ],
    );
    match ssh.execute_remote_script(worker, &script, false) {
        Ok(o) => o.trim().to_string(),
        Err(e) => format!("Unable to gather diagnostics: {e}"),
    }
}

/// Start remote worker under the controller for `kind` (Avalonia `StartWorkerAsync`).
pub fn start_worker(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
    kind: WorkerKind,
) -> Result<(), WorkerError> {
    ensure_worker_ready(worker, kind)?;
    // Redeploy controller only when missing/size differs (legacy start is one SSH; avoid extra SCP).
    crate::log::worker(&worker.name, "start: ensuring controller");
    deploy_controller_if_needed(ssh, worker)?;

    let payload_script = build_mode_payload(worker, global, kind)?;
    // Avalonia: UTF-16LE bytes then Base64 for payload.b64.
    let payload_utf16: Vec<u8> = payload_script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let payload_base64 = base64::engine::general_purpose::STANDARD.encode(payload_utf16);

    let remote_base = ssh.worker_base_path(worker)?;
    let state_dir = remote_base
        .join(kind.as_str())
        .join(&worker.name)
        .join("state");
    let payload_b64_path = state_dir.join("payload.b64");
    let payload_b64_str = payload_b64_path.to_string_lossy().replace('/', "\\");

    // One SSH: write payload.b64 + ensure/start controller (legacy is a single remote invocation).
    crate::log::worker(&worker.name, "start: payload + ensure");
    let ensure_body = ps_templates::fill(
        START_ENSURE_PS1,
        &[
            ("WORKER_NAME", &worker.name),
            ("WORKER_TYPE", kind.as_str()),
            ("PAYLOAD_B64_PATH", &payload_b64_str),
        ],
    );
    // Separate SSH calls: combining payload + ensure mangled PS quoting; also keeps progress clear.
    crate::log::worker(&worker.name, "start: writing payload.b64");
    let write_payload = format!(
        "$ProgressPreference='SilentlyContinue'; $ErrorActionPreference='Stop'; \
         $dir = Split-Path -Parent '{path}'; \
         New-Item -ItemType Directory -Path $dir -Force | Out-Null; \
         [IO.File]::WriteAllText('{path}', '{b64}', [Text.Encoding]::UTF8); \
         Write-Output 'payload.b64 ready'",
        path = payload_b64_str.replace('\'', "''"),
        b64 = payload_base64.replace('\'', "''"),
    );
    if let Err(e) = ssh.execute_remote_script(worker, &write_payload, false) {
        return Err(WorkerError::Payload(format!("write payload.b64: {e}")));
    }

    crate::log::worker(&worker.name, "start: ensure/launch");
    let ensure_output = match ssh.execute_remote_script(worker, &ensure_body, false) {
        Ok(o) => {
            crate::log::worker(
                &worker.name,
                format!(
                    "start: ensure done: {}",
                    o.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .last()
                        .unwrap_or("(ok)")
                ),
            );
            o
        }
        Err(e) => format!("EnsureScript execution error: {e}"),
    };

    crate::log::worker(&worker.name, "start: waiting for running status");
    thread::sleep(Duration::from_millis(500));

    let mut status: Option<WorkerStatus> = None;
    for i in 0..5 {
        status = get_worker_status(ssh, worker, kind)?;
        let label = status
            .as_ref()
            .and_then(|s| s.status.as_deref())
            .unwrap_or("?");
        let pid = status.as_ref().and_then(|s| s.worker_pid).unwrap_or(0);
        crate::log::worker(
            &worker.name,
            format!("start: poll {}/5 status={label} pid={pid}", i + 1),
        );
        if status_is_running(status.as_ref()) {
            break;
        }
        if i < 4 {
            thread::sleep(Duration::from_millis(400));
        }
    }

    let ok = status_is_running(status.as_ref());

    if !ok {
        let diagnostics = gather_diagnostics(ssh, worker, kind);
        let error_message = status
            .as_ref()
            .and_then(|s| s.error_message.clone())
            .unwrap_or_else(|| "Worker failed to start. Check logs for details.".into());
        let status_text = status
            .as_ref()
            .and_then(|s| s.status.clone())
            .unwrap_or_else(|| "unknown".into());
        let ensure_info = if ensure_output.trim().is_empty() {
            String::new()
        } else {
            format!("\n\n=== EnsureScript Output ===\n{ensure_output}")
        };
        return Err(WorkerError::StartFailed {
            status: status_text,
            detail: format!("{error_message}\n\n{diagnostics}{ensure_info}"),
        });
    }

    Ok(())
}

/// True when status script reports running (may be payload host and/or flamenco-worker.exe).
fn status_is_running(status: Option<&WorkerStatus>) -> bool {
    status
        .map(|s| s.status.as_deref() == Some("running"))
        .unwrap_or(false)
}

/// Stop remote worker like closing a legacy launcher tab: Ctrl+C shared console + quit (no long wait).
pub fn stop_worker(
    ssh: &SshClient,
    worker: &WorkerConfig,
    kind: WorkerKind,
) -> Result<(), WorkerError> {
    ensure_worker_ready(worker, kind)?;
    let script = ps_templates::fill(
        STOP_WORKER_PS1,
        &[
            ("WORKER_TYPE", kind.as_str()),
            ("WORKER_NAME", &worker.name),
        ],
    );
    // Prefer stdin/temp-file runner; stop script is no longer a tiny EncodedCommand one-liner.
    ssh.execute_remote_script(worker, &script, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_script_is_embedded() {
        assert!(CONTROLLER_PS1.contains("param("));
        assert!(CONTROLLER_PS1.contains("WorkerName"));
        assert!(CONTROLLER_PS1.contains("commands.txt"));
    }

    #[test]
    fn ensure_breaks_away_from_ssh_job() {
        // schtasks /IT lands in the console session; Register-ScheduledTask from SSH often never runs.
        assert!(START_ENSURE_PS1.contains("schtasks /Create"));
        assert!(START_ENSURE_PS1.contains("/IT"));
        assert!(START_ENSURE_PS1.contains("wscript.exe"));
        assert!(START_ENSURE_PS1.contains("start-controller.vbs"));
        assert!(START_ENSURE_PS1.contains("Win32_Process"));
        assert!(START_ENSURE_PS1.contains("Invoke-CimMethod"));
        assert!(START_ENSURE_PS1.contains("falling back to WMI"));
        assert!(!START_ENSURE_PS1.contains("run-controller.cmd"));
        assert!(!START_ENSURE_PS1.contains("Register-ScheduledTask"));
    }

    #[test]
    fn helper_scripts_have_placeholders() {
        assert!(CONTROLLER_PS1.contains("param("));
        assert!(GET_WORKER_STATUS_PS1.contains("@@WORKER_TYPE@@"));
        assert!(GATHER_DIAGNOSTICS_PS1.contains("@@WORKER_NAME@@"));
        assert!(START_ENSURE_PS1.contains("@@WORKER_NAME@@"));
        assert!(START_ENSURE_PS1.contains("@@WORKER_TYPE@@"));
        assert!(START_ENSURE_PS1.contains("@@PAYLOAD_B64_PATH@@"));
        assert!(STOP_WORKER_PS1.contains("@@WORKER_NAME@@"));
        assert!(ATTACH_HELPER_PS1.contains("param("));
    }

    #[test]
    fn attach_helper_script_is_embedded() {
        assert!(ATTACH_HELPER_PS1.contains("param("));
        assert!(ATTACH_HELPER_PS1.contains("WorkerName"));
        assert!(ATTACH_HELPER_PS1.contains("WorkerType"));
        assert!(ATTACH_HELPER_PS1.contains("Attach session"));
    }

    #[test]
    fn extract_json_from_noisy_output() {
        let out = "warn\n{\"Status\":\"running\",\"WorkerPid\":1}\n";
        let j = extract_json_object(out).expect("json");
        let st: WorkerStatus = serde_json::from_str(&j).expect("parse");
        assert_eq!(st.status.as_deref(), Some("running"));
    }

    #[test]
    fn kind_strings() {
        assert_eq!(WorkerKind::SheepIt.as_str(), "sheepit");
        assert_eq!(WorkerKind::Flamenco.as_str(), "flamenco");
    }
}
