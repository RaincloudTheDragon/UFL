//! Remote worker start/stop via OpenSSH + embedded controller (Avalonia parity).

use std::thread;
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;

use crate::flamenco;
use crate::prefs::{GlobalSettings, WorkerConfig};
use crate::sheepit;
use crate::ssh::{encode_powershell_unicode_base64, SshClient, SshError};

/// Embedded Avalonia `remote_worker_controller.ps1`.
const CONTROLLER_PS1: &str = include_str!("../scripts/remote_worker_controller.ps1");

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

fn ps_escape_single(s: &str) -> String {
    s.replace('\'', "''")
}

fn ensure_worker_ready(worker: &WorkerConfig, kind: WorkerKind) -> Result<(), WorkerError> {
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
    let bytes = CONTROLLER_PS1.as_bytes();
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    let script = format!(
        r#"
$ProgressPreference = 'SilentlyContinue'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
New-Item -ItemType Directory -Path $dataRoot -Force | Out-Null
$controllerPath = Join-Path $dataRoot 'controller.ps1'
[IO.File]::WriteAllBytes($controllerPath, [Convert]::FromBase64String('{b64}'))
"#
    );
    ssh.execute_remote_script(worker, &script, false)?;
    Ok(())
}

fn get_worker_status(
    ssh: &SshClient,
    worker: &WorkerConfig,
    kind: WorkerKind,
) -> Result<Option<WorkerStatus>, WorkerError> {
    let worker_type = kind.as_str();
    let name = ps_escape_single(&worker.name);
    let script = format!(
        r#"
$ProgressPreference = 'SilentlyContinue'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot '{worker_type}') '{name}'
$metaPath = Join-Path $instanceRoot 'state\worker-info.json'
if (Test-Path $metaPath) {{
    try {{
        $meta = Get-Content $metaPath -Raw | ConvertFrom-Json
        $meta | ConvertTo-Json -Depth 5 -Compress
    }} catch {{
        Write-Error "Error reading metadata: $($_.Exception.Message)"
    }}
}} else {{
    Write-Error "Metadata file not found at $metaPath"
}}
"#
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

fn gather_diagnostics(
    ssh: &SshClient,
    worker: &WorkerConfig,
    kind: WorkerKind,
) -> String {
    let worker_type = kind.as_str();
    let name = ps_escape_single(&worker.name);
    let script = format!(
        r#"
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Continue'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot '{worker_type}') '{name}'
$metaPath = Join-Path $instanceRoot 'state\worker-info.json'
$logPath = Join-Path $instanceRoot 'logs\worker.log'
$controllerPath = Join-Path $dataRoot 'controller.ps1'
Write-Host "=== Diagnostics ==="
Write-Host "Metadata file exists: $((Test-Path $metaPath))"
Write-Host "Log file exists: $((Test-Path $logPath))"
Write-Host "Controller script exists: $((Test-Path $controllerPath))"
if (Test-Path $metaPath) {{
    try {{
        $meta = Get-Content $metaPath -Raw | ConvertFrom-Json
        Write-Host "Metadata Status: $($meta.Status)"
        Write-Host "Controller PID: $($meta.ControllerPid)"
        Write-Host "Worker PID: $($meta.WorkerPid)"
        if ($meta.ErrorMessage) {{ Write-Host "Error Message: $($meta.ErrorMessage)" }}
    }} catch {{
        Write-Host "Error reading metadata: $($_.Exception.Message)"
    }}
}}
Write-Host "=== Recent Log Entries (last 30 lines) ==="
if (Test-Path $logPath) {{
    $logContent = Get-Content $logPath -ErrorAction SilentlyContinue
    if ($null -ne $logContent -and $logContent.Count -gt 0) {{
        $logLines = if ($logContent.Count -gt 30) {{ $logContent[-30..-1] }} else {{ $logContent }}
        foreach ($line in $logLines) {{ Write-Host $line }}
    }} else {{
        Write-Host "Log empty or unreadable"
    }}
}} else {{
    Write-Host "Log file does not exist yet at: $logPath"
}}
"#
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

    let worker_name = &worker.name;
    let worker_type = kind.as_str();
    // Pack params as JSON then UTF-16LE base64 (Avalonia) to avoid argv length issues.
    let json_params = serde_json::json!({
        "WorkerName": worker_name,
        "WorkerType": worker_type,
        "PayloadBase64": payload_base64,
    });
    let json_params_b64 = encode_powershell_unicode_base64(&json_params.to_string());

    let ensure_script = format!(
        r#"
$ProgressPreference = 'SilentlyContinue'
$params = ConvertFrom-Json ([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{json_params_b64}')))
$workerName = $params.WorkerName
$workerType = $params.WorkerType
$payloadBase64 = $params.PayloadBase64
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $workerType) $workerName
$logsRoot = Join-Path $instanceRoot 'logs'
$stateRoot = Join-Path $instanceRoot 'state'
New-Item -ItemType Directory -Path $logsRoot -Force | Out-Null
New-Item -ItemType Directory -Path $stateRoot -Force | Out-Null
$logPath = Join-Path $logsRoot 'worker.log'
$commandPath = Join-Path $stateRoot 'commands.txt'
$payloadPath = Join-Path $stateRoot 'payload.ps1'
$payloadBase64Path = Join-Path $stateRoot 'payload.b64'
if (-not (Test-Path $logPath)) {{ New-Item -Path $logPath -ItemType File -Force | Out-Null }}
if (-not (Test-Path $commandPath)) {{ New-Item -Path $commandPath -ItemType File -Force | Out-Null }}
[IO.File]::WriteAllText($payloadBase64Path, $payloadBase64, [System.Text.Encoding]::UTF8)
$metaPath = Join-Path $instanceRoot 'state\worker-info.json'
$controllerPath = Join-Path $dataRoot 'controller.ps1'

if (-not (Test-Path $controllerPath)) {{
    throw "Controller missing at $controllerPath"
}}

$shouldStart = $true
if (Test-Path $metaPath) {{
    try {{
        $meta = Get-Content $metaPath -Raw | ConvertFrom-Json
        if ($meta.Status -eq 'running' -and $meta.WorkerPid) {{
            if (Get-Process -Id $meta.WorkerPid -ErrorAction SilentlyContinue) {{
                Write-Host "Worker $workerName already running (PID $($meta.WorkerPid))."
                $shouldStart = $false
            }}
        }}
    }} catch {{
        Write-Host "Failed to read metadata. Controller will restart worker." -ForegroundColor Yellow
    }}
}}

if ($shouldStart) {{
    $initialMeta = [pscustomobject]@{{
        WorkerName    = $workerName
        WorkerType    = $workerType
        Status        = 'launching'
        ControllerPid = $null
        WorkerPid     = $null
        Restarts      = 0
        LastExitCode  = $null
        LogPath       = $logPath
        CommandPath   = $commandPath
        PayloadPath   = $payloadPath
        UpdatedAtUtc  = (Get-Date).ToUniversalTime()
    }} | ConvertTo-Json -Depth 5
    $initialMeta | Set-Content -Path $metaPath -Encoding UTF8

    $pwsh = Get-Command pwsh -ErrorAction SilentlyContinue
    if ($pwsh) {{
        $psExe = $pwsh.Source
    }}
    else {{
        $psExe = (Get-Command powershell -ErrorAction Stop).Source
    }}

    $controllerArgs = @(
        '-NoLogo','-NoProfile','-ExecutionPolicy','Bypass',
        '-File',"$controllerPath",
        '-WorkerName',"$workerName",
        '-WorkerType',"$workerType",
        '-PayloadBase64Path',"$payloadBase64Path"
    )

    Write-Host "Attempting to start controller with: $psExe" -ForegroundColor Cyan
    try {{
        $controllerProcess = Start-Process -FilePath $psExe -ArgumentList $controllerArgs -WindowStyle Hidden -PassThru -ErrorAction Stop
        if ($controllerProcess) {{
            $controllerPid = $controllerProcess.Id
            Start-Sleep -Milliseconds 500
            $stillRunning = Get-Process -Id $controllerPid -ErrorAction SilentlyContinue
            if (-not $stillRunning) {{
                throw "Controller process (PID: $controllerPid) exited immediately after start"
            }}
            $updatedMeta = [pscustomobject]@{{
                WorkerName    = $workerName
                WorkerType    = $workerType
                Status        = 'launching'
                ControllerPid = $controllerPid
                WorkerPid     = $null
                Restarts      = 0
                LastExitCode  = $null
                LogPath       = $logPath
                CommandPath   = $commandPath
                PayloadPath   = $payloadPath
                UpdatedAtUtc  = (Get-Date).ToUniversalTime()
            }} | ConvertTo-Json -Depth 5
            $updatedMeta | Set-Content -Path $metaPath -Encoding UTF8
            Start-Sleep -Milliseconds 200
            Write-Host "Worker $workerName started under controller (PID: $controllerPid)." -ForegroundColor Green
        }} else {{
            throw "Start-Process returned null - controller failed to start"
        }}
    }} catch {{
        $errorMsg = $_.Exception.Message
        $errorMeta = [pscustomobject]@{{
            WorkerName    = $workerName
            WorkerType    = $workerType
            Status        = 'error'
            ControllerPid = $null
            WorkerPid     = $null
            Restarts      = 0
            LastExitCode  = 1
            LogPath       = $logPath
            CommandPath   = $commandPath
            PayloadPath   = $payloadPath
            UpdatedAtUtc  = (Get-Date).ToUniversalTime()
            ErrorMessage  = "Controller startup failed: $errorMsg"
        }} | ConvertTo-Json -Depth 5
        $errorMeta | Set-Content -Path $metaPath -Encoding UTF8
        throw
    }}
}}
"#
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
    let name = ps_escape_single(&worker.name);
    let worker_type = kind.as_str();
    let script = format!(
        r#"
$ProgressPreference = 'SilentlyContinue'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot '{worker_type}') '{name}'
$commandPath = Join-Path $instanceRoot 'state\commands.txt'
[IO.File]::WriteAllText($commandPath, 'quit', [System.Text.Encoding]::UTF8)
Write-Host "Quit command sent to worker {name}."
"#
    );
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
