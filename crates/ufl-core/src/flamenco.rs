//! Flamenco worker payload generation (local only; SSH deploy comes later).
//!
//! Builds a Windows PowerShell script that clears configured `net use` mappings,
//! cds to the configured worker install dir, and runs the worker executable.

use crate::prefs::{FlamencoConfig, GlobalSettings, WorkerConfig};

/// Default worker binary name when prefs leave `flamenco_worker_exe` empty.
pub const DEFAULT_WORKER_EXE: &str = "flamenco-worker.exe";

/// Why a Flamenco payload cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlamencoError {
    NotConfigured,
    MissingWorkerPath,
    MissingWorkerName,
}

impl std::fmt::Display for FlamencoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => write!(f, "worker has no Flamenco configuration"),
            Self::MissingWorkerPath => {
                write!(f, "global flamencoWorkerPath is empty")
            }
            Self::MissingWorkerName => write!(f, "worker name is empty"),
        }
    }
}

impl std::error::Error for FlamencoError {}

/// Resolved Flamenco install settings used for payload generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlamencoResolved {
    pub worker_path: String,
    pub worker_exe: String,
    pub network_drives: Vec<String>,
    pub network_paths: Vec<String>,
}

impl FlamencoResolved {
    /// Resolve path/exe/drives from prefs; errors if Flamenco is missing or path empty.
    pub fn from_prefs(
        worker: &WorkerConfig,
        global: &GlobalSettings,
    ) -> Result<Self, FlamencoError> {
        let Some(flamenco) = worker.worker_types.flamenco.as_ref() else {
            return Err(FlamencoError::NotConfigured);
        };
        if worker.name.trim().is_empty() {
            return Err(FlamencoError::MissingWorkerName);
        }
        let worker_path = global.flamenco_worker_path.trim();
        if worker_path.is_empty() {
            return Err(FlamencoError::MissingWorkerPath);
        }
        let worker_exe = {
            let exe = global.flamenco_worker_exe.trim();
            if exe.is_empty() {
                DEFAULT_WORKER_EXE.to_string()
            } else {
                exe.to_string()
            }
        };
        Ok(Self {
            worker_path: worker_path.to_string(),
            worker_exe,
            network_drives: non_empty_lines(&flamenco.network_drives),
            network_paths: non_empty_lines(&flamenco.network_paths),
        })
    }
}

fn non_empty_lines(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Escape a value for embedding inside a PowerShell single-quoted string.
fn ps_single_quoted(value: &str) -> String {
    let escaped = value.replace('\'', "''").replace('\\', "\\\\");
    format!("'{escaped}'")
}

fn ps_string_array(items: &[String]) -> String {
    if items.is_empty() {
        return "@()".to_string();
    }
    let inner = items
        .iter()
        .map(|s| ps_single_quoted(s))
        .collect::<Vec<_>>()
        .join(", ");
    format!("@({inner})")
}

/// Build the remote PowerShell payload for a Flamenco worker (no network I/O).
pub fn build_payload(
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<String, FlamencoError> {
    let resolved = FlamencoResolved::from_prefs(worker, global)?;
    Ok(render_payload(&resolved))
}

fn render_payload(resolved: &FlamencoResolved) -> String {
    let drives = ps_string_array(&resolved.network_drives);
    let paths = ps_string_array(&resolved.network_paths);
    let worker_path = ps_single_quoted(&resolved.worker_path);
    // Strip surrounding quotes for the Test-Path / Start-Process relative name.
    let exe = resolved.worker_exe.replace('\'', "''");
    let exe_literal = ps_single_quoted(&resolved.worker_exe);

    format!(
        r#"
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'

# Write startup message to stderr so a future controller can capture it
[Console]::Error.WriteLine('[FLAMENCO] Payload script starting...')

try {{
    Write-Host "Setting up network connections..." -ForegroundColor Cyan

    $drives = {drives}
    $networkPaths = {paths}

    # Disconnect existing mappings for the configured drives/UNC paths
    Write-Host "Disconnecting existing network connections..." -ForegroundColor Yellow
    foreach ($path in $networkPaths) {{ net use $path /delete /y 2>$null }}
    foreach ($drive in $drives) {{ net use $drive /delete /y 2>$null }}
    Write-Host "All network connections cleared." -ForegroundColor Green

    # Remount with credentials is prefs-driven later; clear-only matches Avalonia UFL for now
    Write-Host "Establishing network connections..." -ForegroundColor Cyan

    Write-Host "Starting Flamenco worker..." -ForegroundColor Cyan
    Set-Location {worker_path}
    if (Test-Path {exe_literal}) {{
        Write-Host "Running {exe}..." -ForegroundColor Green
        $workerProcess = Start-Process -FilePath (Join-Path (Get-Location) {exe_literal}) -NoNewWindow -PassThru -Wait
        $exitCode = $workerProcess.ExitCode
        Write-Host "Flamenco worker process has terminated with exit code: $exitCode" -ForegroundColor Yellow
        exit $exitCode
    }} else {{
        Write-Host "Error: {exe} not found in $($PWD.Path)" -ForegroundColor Red
        [Console]::Error.WriteLine("Error: {exe} not found in $($PWD.Path)")
        exit 1
    }}
}}
catch {{
    $errorMsg = ('Error: {{0}}' -f $_.Exception.Message)
    $stackMsg = ('Stack trace: {{0}}' -f $_.ScriptStackTrace)
    Write-Host $errorMsg -ForegroundColor Red
    Write-Host $stackMsg -ForegroundColor DarkRed
    [Console]::Error.WriteLine($errorMsg)
    [Console]::Error.WriteLine($stackMsg)
    exit 1
}}
"#
    )
}

/// True when the worker has a Flamenco type block (even if incomplete).
pub fn is_flamenco_worker(worker: &WorkerConfig) -> bool {
    worker.worker_types.flamenco.is_some()
}

/// Workers that include Flamenco configuration.
pub fn flamenco_workers(workers: &[WorkerConfig]) -> Vec<&WorkerConfig> {
    workers.iter().filter(|w| is_flamenco_worker(w)).collect()
}

/// Attach an empty Flamenco block (drives/paths left for the user).
pub fn ensure_flamenco(worker: &mut WorkerConfig) -> &mut FlamencoConfig {
    if worker.worker_types.flamenco.is_none() {
        worker.worker_types.flamenco = Some(FlamencoConfig::default());
    }
    worker
        .worker_types
        .flamenco
        .as_mut()
        .expect("flamenco just inserted")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::{SshConfig, WorkerTypeConfig};

    fn sample_worker() -> WorkerConfig {
        WorkerConfig {
            id: 1,
            name: "box-a".into(),
            enabled: true,
            ssh: SshConfig::default(),
            worker_types: WorkerTypeConfig {
                sheepit: None,
                flamenco: Some(FlamencoConfig {
                    network_drives: vec!["Z:".into(), "".into()],
                    network_paths: vec![r"\\fileserver\share".into()],
                }),
            },
        }
    }

    fn sample_global() -> GlobalSettings {
        GlobalSettings {
            flamenco_worker_path: r"C:\Flamenco".into(),
            flamenco_worker_exe: String::new(),
            ..GlobalSettings::default()
        }
    }

    #[test]
    fn payload_includes_drives_path_and_default_exe() {
        let script = build_payload(&sample_worker(), &sample_global()).expect("payload");
        assert!(script.contains("$drives = @('Z:')"));
        assert!(script.contains("flamenco-worker.exe"));
        assert!(script.contains("Set-Location"));
        assert!(script.contains("C:\\\\Flamenco") || script.contains(r"C:\\Flamenco"));
        assert!(script.contains("[FLAMENCO] Payload script starting"));
        assert!(!script.contains("192.168."));
    }

    #[test]
    fn missing_path_errors() {
        let mut global = sample_global();
        global.flamenco_worker_path.clear();
        assert_eq!(
            build_payload(&sample_worker(), &global),
            Err(FlamencoError::MissingWorkerPath)
        );
    }

    #[test]
    fn not_flamenco_errors() {
        let mut worker = sample_worker();
        worker.worker_types.flamenco = None;
        assert_eq!(
            build_payload(&worker, &sample_global()),
            Err(FlamencoError::NotConfigured)
        );
    }

    #[test]
    fn custom_exe_name() {
        let mut global = sample_global();
        global.flamenco_worker_exe = "flamenco-worker".into();
        let script = build_payload(&sample_worker(), &global).expect("payload");
        assert!(script.contains("flamenco-worker"));
        assert!(!script.contains("flamenco-worker.exe"));
    }
}
