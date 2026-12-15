//! Remote worker start/stop via OpenSSH + scripts under `scripts/` (Avalonia parity).

use std::thread;
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;

use crate::flamenco;
use crate::prefs::{GlobalSettings, WorkerConfig};
use crate::ps_templates;
use crate::sheepit;
use crate::ssh::{encode_powershell_unicode_base64, SshClient, SshError};

/// Long-running remote controller (deployed to UnifiedWorkers/controller.ps1).
const CONTROLLER_PS1: &str = include_str!("../scripts/remote_worker_controller.ps1");
const DEPLOY_CONTROLLER_PS1: &str = include_str!("../scripts/deploy_controller.ps1");
const GET_WORKER_STATUS_PS1: &str = include_str!("../scripts/get_worker_status.ps1");
const GATHER_DIAGNOSTICS_PS1: &str = include_str!("../scripts/gather_diagnostics.ps1");
const START_ENSURE_PS1: &str = include_str!("../scripts/start_ensure.ps1");
const STOP_WORKER_PS1: &str = include_str!("../scripts/stop_worker.ps1");
/// Log-tail helper deployed as UnifiedWorkers/attach-helper.ps1.
const ATTACH_HELPER_PS1: &str = include_str!("../scripts/remote_worker_attach.ps1");
const DEPLOY_ATTACH_HELPER_PS1: &str = include_str!("../scripts/deploy_attach_helper.ps1");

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

/// Deploy embedded controller.ps1 to remote `%LocalAppData%\UnifiedWorkers`.
pub fn deploy_controller(ssh: &SshClient, worker: &WorkerConfig) -> Result<(), WorkerError> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(CONTROLLER_PS1.as_bytes());
    let script = ps_templates::fill(DEPLOY_CONTROLLER_PS1, &[("CONTROLLER_BASE64", &b64)]);
    ssh.execute_remote_script(worker, &script, false)?;
    Ok(())
}

/// Deploy embedded attach-helper.ps1 to remote `%LocalAppData%\UnifiedWorkers`.
pub fn deploy_attach_helper(ssh: &SshClient, worker: &WorkerConfig) -> Result<(), WorkerError> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(ATTACH_HELPER_PS1.as_bytes());
    let script = ps_templates::fill(DEPLOY_ATTACH_HELPER_PS1, &[("ATTACH_HELPER_BASE64", &b64)]);
    ssh.execute_remote_script(worker, &script, false)?;
    Ok(())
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
    deploy_controller(ssh, worker)?;

    let payload_script = build_mode_payload(worker, global, kind)?;
    // Avalonia: UTF-16LE bytes then Base64 for payload.b64
    let payload_utf16: Vec<u8> = payload_script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let payload_base64 = base64::engine::general_purpose::STANDARD.encode(payload_utf16);

    let json_params = serde_json::json!({
        "WorkerName": worker.name,
        "WorkerType": kind.as_str(),
        "PayloadBase64": payload_base64,
    });
    let json_params_b64 = encode_powershell_unicode_base64(&json_params.to_string());
    let ensure_script = ps_templates::fill(
        START_ENSURE_PS1,
        &[("JSON_PARAMS_B64", &json_params_b64)],
    );

    let ensure_output = match ssh.execute_remote_script(worker, &ensure_script, false) {
        Ok(o) => o,
        Err(e) => format!("EnsureScript execution error: {e}"),
    };

    thread::sleep(Duration::from_secs(3));

    let mut status: Option<WorkerStatus> = None;
    for i in 0..3 {
        status = get_worker_status(ssh, worker, kind)?;
        if let Some(ref s) = status {
            let st = s.status.as_deref().unwrap_or("");
            if st == "running" || st == "launching" {
                break;
            }
        }
        if i < 2 {
            thread::sleep(Duration::from_secs(1));
        }
    }

    let ok = status
        .as_ref()
        .and_then(|s| s.status.as_deref())
        .map(|s| s == "running" || s == "launching")
        .unwrap_or(false);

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

/// Stop remote worker by writing `quit` to `commands.txt` (Avalonia `StopWorkerAsync`).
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
    // Match Avalonia: EncodedCommand for the stop one-liner path.
    let encoded = encode_powershell_unicode_base64(&script);
    let remote = format!(
        "powershell -NoLogo -NoProfile -NonInteractive -OutputFormat Text -ExecutionPolicy Bypass -EncodedCommand {encoded}"
    );
    ssh.execute_remote_command(worker, &remote, false)?;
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
    fn helper_scripts_have_placeholders() {
        assert!(DEPLOY_CONTROLLER_PS1.contains("@@CONTROLLER_BASE64@@"));
        assert!(GET_WORKER_STATUS_PS1.contains("@@WORKER_TYPE@@"));
        assert!(GATHER_DIAGNOSTICS_PS1.contains("@@WORKER_NAME@@"));
        assert!(START_ENSURE_PS1.contains("@@JSON_PARAMS_B64@@"));
        assert!(STOP_WORKER_PS1.contains("@@WORKER_NAME@@"));
        assert!(DEPLOY_ATTACH_HELPER_PS1.contains("@@ATTACH_HELPER_BASE64@@"));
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
