//! Flamenco worker payload generation and YAML helpers.
//!
//! Builds a Windows PowerShell script that applies global letter↔UNC `net use` maps,
//! cds to the resolved remote install dir, and runs the worker executable.
//! Per-worker YAML (`task_types`) is owned by UFL until Flamenco Worker API lands.

use crate::prefs::{FlamencoConfig, GlobalSettings, NetworkDriveMap, WorkerConfig};

/// Default worker binary name when prefs leave `flamenco_worker_exe` empty.
pub const DEFAULT_WORKER_EXE: &str = "flamenco-worker.exe";

/// Default remote install/cwd when neither worker nor global path is set.
///
/// Expanded on the worker to `%LocalAppData%\UFL\Flamenco` (no UAC; same product root as prefs).
pub const DEFAULT_FLAMENCO_REMOTE_DIR: &str = r"%LOCALAPPDATA%\UFL\Flamenco";

/// If `path` is under `%LOCALAPPDATA%\…`, return the relative tail (e.g. `UFL\Flamenco`).
pub fn localappdata_relative(path: &str) -> Option<&str> {
    let p = path.trim();
    for prefix in ["%LOCALAPPDATA%\\", "%LOCALAPPDATA%/", "%LocalAppData%\\", "%LocalAppData%/"] {
        if let Some(rest) = p.strip_prefix(prefix) {
            let rest = rest.trim_start_matches(['\\', '/']);
            if !rest.is_empty() {
                return Some(rest);
            }
        }
    }
    None
}

/// Common capability task types (stock Flamenco + GigaMux); custom values still allowed in UI.
pub const TASK_TYPE_PRESETS: &[&str] = &[
    "blender",
    "file-management",
    "misc",
    "video-encoding",
    "ffmpeg",
    "nvenc",
    "nvenc-turing",
    "nvenc-ampere",
    "nvenc-ada",
    "qsv",
    "vmaf",
    "cpu",
];

/// Why a Flamenco payload / YAML cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlamencoError {
    NotConfigured,
    MissingWorkerPath,
    MissingWorkerName,
    MissingManagerUrl,
    MissingTaskTypes,
    MissingInstallRoot,
    LocalExeMissing { path: String },
}

impl std::fmt::Display for FlamencoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => write!(f, "worker has no Flamenco configuration"),
            Self::MissingWorkerPath => {
                write!(f, "Flamenco remote install path is empty")
            }
            Self::MissingWorkerName => write!(f, "worker name is empty"),
            Self::MissingManagerUrl => write!(f, "Flamenco manager URL is empty"),
            Self::MissingTaskTypes => {
                write!(f, "Flamenco task_types is empty; edit the worker before deploying YAML")
            }
            Self::MissingInstallRoot => {
                write!(f, "flamencoInstallRoot is empty (control-side Flamenco distribution)")
            }
            Self::LocalExeMissing { path } => {
                write!(f, "Flamenco worker exe not found under install root: {path}")
            }
        }
    }
}

impl std::error::Error for FlamencoError {}

/// Resolved Flamenco settings for payload generation and deploy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlamencoResolved {
    /// Remote install/cwd on the worker host.
    pub worker_path: String,
    pub worker_exe: String,
    /// Global Windows drive maps (empty = leave session maps untouched).
    pub network_drive_maps: Vec<NetworkDriveMap>,
    pub network_share_username: String,
    pub network_share_password: String,
    pub manager_url: String,
    pub task_types: Vec<String>,
}

impl FlamencoResolved {
    /// Resolve path/exe/maps/manager/types from prefs.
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
        let worker_path = resolve_remote_dir(flamenco, global);
        if worker_path.is_empty() {
            return Err(FlamencoError::MissingWorkerPath);
        }
        let worker_exe = resolve_exe(global);
        let manager_url = resolve_manager_url(flamenco, global);
        Ok(Self {
            worker_path,
            worker_exe,
            network_drive_maps: resolve_drive_maps(global),
            network_share_username: global.network_share_username.trim().to_string(),
            network_share_password: global.network_share_password.clone(),
            manager_url,
            task_types: resolve_task_types(flamenco, global),
        })
    }
}

/// Remote cwd: per-worker `install_dir`, else global path, else LocalAppData\UFL\Flamenco.
pub fn resolve_remote_dir(flamenco: &FlamencoConfig, global: &GlobalSettings) -> String {
    let override_dir = flamenco.install_dir.trim();
    if !override_dir.is_empty() {
        return override_dir.to_string();
    }
    let global_dir = global.flamenco_worker_path.trim();
    if !global_dir.is_empty() {
        return global_dir.to_string();
    }
    DEFAULT_FLAMENCO_REMOTE_DIR.to_string()
}

fn resolve_exe(global: &GlobalSettings) -> String {
    let exe = global.flamenco_worker_exe.trim();
    if exe.is_empty() {
        DEFAULT_WORKER_EXE.to_string()
    } else {
        exe.to_string()
    }
}

fn resolve_manager_url(flamenco: &FlamencoConfig, global: &GlobalSettings) -> String {
    let override_url = flamenco.manager_url.trim();
    if !override_url.is_empty() {
        return override_url.trim_end_matches('/').to_string();
    }
    global
        .flamenco_manager_url
        .trim()
        .trim_end_matches('/')
        .to_string()
}

/// Per-worker `task_types` when non-empty; otherwise global defaults.
fn resolve_task_types(flamenco: &FlamencoConfig, global: &GlobalSettings) -> Vec<String> {
    let worker_types = non_empty_lines(&flamenco.task_types);
    if !worker_types.is_empty() {
        return worker_types;
    }
    non_empty_lines(&global.flamenco_task_types)
}

/// Keep maps that have both a drive letter and a UNC path.
fn resolve_drive_maps(global: &GlobalSettings) -> Vec<NetworkDriveMap> {
    global
        .network_drive_maps
        .iter()
        .filter_map(|m| {
            let drive = normalize_drive_letter(&m.drive)?;
            let unc = m.unc.trim();
            if unc.is_empty() {
                return None;
            }
            Some(NetworkDriveMap {
                drive,
                unc: unc.to_string(),
                username: m.username.clone(),
                password: m.password.clone(),
            })
        })
        .collect()
}

/// Normalize `f` / `F:` / `F:\` → `F:`.
fn normalize_drive_letter(raw: &str) -> Option<String> {
    let s = raw.trim().trim_end_matches(['\\', '/']);
    if s.is_empty() {
        return None;
    }
    let letters: String = s.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    if letters.len() != 1 {
        return None;
    }
    let ch = letters.chars().next()?.to_ascii_uppercase();
    Some(format!("{ch}:"))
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
    // PowerShell single-quoted strings only escape ''; backslashes are literal.
    let escaped = value.replace('\'', "''");
    format!("'{escaped}'")
}

/// Build the remote PowerShell payload for a Flamenco worker (no network I/O).
pub fn build_payload(
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<String, FlamencoError> {
    let resolved = FlamencoResolved::from_prefs(worker, global)?;
    Ok(render_payload(&resolved))
}

/// PowerShell expression that evaluates to the remote install directory.
fn ps_worker_path_expr(path: &str) -> String {
    if let Some(rel) = localappdata_relative(path) {
        let rel_lit = ps_single_quoted(rel);
        format!("(Join-Path $env:LOCALAPPDATA {rel_lit})")
    } else {
        ps_single_quoted(path)
    }
}

fn render_payload(resolved: &FlamencoResolved) -> String {
    let maps_ps = ps_drive_maps_array(&resolved.network_drive_maps);
    let share_user = ps_single_quoted(&resolved.network_share_username);
    let share_pass = ps_single_quoted(&resolved.network_share_password);
    let worker_path_expr = ps_worker_path_expr(&resolved.worker_path);
    let exe = resolved.worker_exe.replace('\'', "''");
    let exe_literal = ps_single_quoted(&resolved.worker_exe);

    format!(
        r#"
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

# Controller holds worker.log open; AppendAllText(FileShare.Read) fails; use ReadWrite share.
$uflLog = Join-Path (Join-Path (Split-Path -Parent $PSScriptRoot) 'logs') 'worker.log'
function Write-UflLog([string]$Message) {{
    $line = '[FLAMENCO {{0}}] {{1}}' -f (Get-Date).ToUniversalTime().ToString('u'), $Message
    try {{
        $fs = [IO.FileStream]::new($uflLog, [IO.FileMode]::Append, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite)
        $sw = [IO.StreamWriter]::new($fs, [Text.UTF8Encoding]::new($false))
        $sw.WriteLine($line)
        $sw.Dispose()
    }} catch {{}}
    Write-Host $line
}}

Write-UflLog 'Payload script starting...'
try {{
    $driveMaps = {maps_ps}
    $shareUser = {share_user}
    $sharePass = {share_pass}
    # Empty maps: leave the interactive session's letter drives alone (Flamenco jobs need them).
    if ($driveMaps.Count -eq 0) {{
        Write-UflLog 'Leaving existing network drive maps intact (no global drive maps configured).'
    }} else {{
        # Soft-fail + 5s cap: bad creds otherwise block ~15s+ each and Start feels hung.
        function Invoke-NetUseTimed([string]$ArgsLine, [int]$TimeoutMs = 5000) {{
            $outFile = Join-Path $env:TEMP ('ufl-netuse-' + [guid]::NewGuid().ToString() + '.txt')
            $errFile = Join-Path $env:TEMP ('ufl-netuse-err-' + [guid]::NewGuid().ToString() + '.txt')
            $p = Start-Process -FilePath "$env:SystemRoot\System32\cmd.exe" -ArgumentList @('/c', $ArgsLine) -NoNewWindow -PassThru -RedirectStandardOutput $outFile -RedirectStandardError $errFile
            if (-not $p.WaitForExit($TimeoutMs)) {{
                try {{ $p.Kill() }} catch {{}}
                Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
                return [pscustomobject]@{{ Code = 1460; Output = 'net use timed out' }}
            }}
            $text = ((Get-Content -LiteralPath $outFile -Raw -EA SilentlyContinue) + (Get-Content -LiteralPath $errFile -Raw -EA SilentlyContinue)).Trim()
            Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
            return [pscustomobject]@{{ Code = [int]$p.ExitCode; Output = $text }}
        }}
        Write-UflLog ('Applying {{0}} global drive map(s)...' -f $driveMaps.Count)
        foreach ($map in $driveMaps) {{
            $drive = [string]$map.Drive
            $unc = [string]$map.Unc
            # Never delete-then-remap when the letter already works; that causes 1219 and leaves F: dead.
            if (Test-Path -LiteralPath "$drive\") {{
                Write-UflLog ("Drive $drive already available; leaving interactive/session map as-is.")
                continue
            }}
            Write-UflLog ("Mapping $drive -> $unc")
            # Empty per-map User/Pass reuse the global share credentials.
            $mapUser = if ([string]::IsNullOrWhiteSpace([string]$map.User)) {{ $shareUser }} else {{ [string]$map.User }}
            $mapPass = if ([string]::IsNullOrWhiteSpace([string]$map.Pass)) {{ $sharePass }} else {{ [string]$map.Pass }}
            if ([string]::IsNullOrWhiteSpace($mapUser)) {{
                $mapResult = Invoke-NetUseTimed ("net use `"$drive`" `"$unc`" /persistent:no")
            }} else {{
                $mapResult = Invoke-NetUseTimed ("net use `"$drive`" `"$unc`" /persistent:no /user:`"$mapUser`" `"$mapPass`"")
                # 1219 = same server already connected under another user; retry with session creds.
                if ($mapResult.Code -ne 0 -and ("$($mapResult.Output)" -match '1219')) {{
                    Write-UflLog ("net use /user hit 1219 for $drive; retrying without explicit credentials.")
                    $mapResult = Invoke-NetUseTimed ("net use `"$drive`" `"$unc`" /persistent:no")
                }}
            }}
            if ($mapResult.Code -ne 0) {{
                if (Test-Path -LiteralPath "$drive\") {{
                    Write-UflLog ("Warn: net use failed for $drive ($($mapResult.Code)); letter still reachable, continuing. $($mapResult.Output)")
                }} else {{
                    Write-UflLog ("Warn: net use failed for $drive ($($mapResult.Code)); continuing without it. $($mapResult.Output)")
                }}
                continue
            }}
            Write-UflLog ("Mapped $drive -> $unc")
        }}
    }}

    $workerPath = {worker_path_expr}
    New-Item -ItemType Directory -Path $workerPath -Force | Out-Null
    Set-Location $workerPath
    $exePath = Join-Path $workerPath {exe_literal}
    if (-not (Test-Path -LiteralPath $exePath)) {{
        Write-UflLog ("Error: {exe} not found in $workerPath")
        exit 1
    }}
    Write-UflLog ("Starting {exe} in $workerPath")
    # Start-Process -NoNewWindow -Wait: stable under ssh -t (plain `&` exited immediately on some hosts).
    # Orphans on hard ssh kill are handled by Stop: remote taskkill + cred sign-off before local ssh teardown.
    $workerProcess = Start-Process -FilePath $exePath -WorkingDirectory $workerPath -NoNewWindow -PassThru -Wait
    $exitCode = $workerProcess.ExitCode
    Write-UflLog ("Flamenco worker exited with code $exitCode")
    exit $exitCode
}}
catch {{
    Write-UflLog ('Error: {{0}}' -f $_.Exception.Message)
    Write-UflLog ('Stack: {{0}}' -f $_.ScriptStackTrace)
    exit 1
}}
"#
    )
}

/// PowerShell array of `@{ Drive = 'F:'; Unc = '\\server\share'; User = ''; Pass = '' }` hashtables.
fn ps_drive_maps_array(maps: &[NetworkDriveMap]) -> String {
    if maps.is_empty() {
        return "@()".to_string();
    }
    let inner = maps
        .iter()
        .map(|m| {
            format!(
                "@{{ Drive = {}; Unc = {}; User = {}; Pass = {} }}",
                ps_single_quoted(&m.drive),
                ps_single_quoted(&m.unc),
                ps_single_quoted(&m.username),
                ps_single_quoted(&m.password)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("@({inner})")
}

/// Body of per-worker `flamenco-worker.yaml` (GigaMux export parity).
pub fn render_worker_yaml(manager_url: &str, task_types: &[String]) -> Result<String, FlamencoError> {
    let url = manager_url.trim().trim_end_matches('/');
    if url.is_empty() {
        return Err(FlamencoError::MissingManagerUrl);
    }
    let types: Vec<&str> = task_types
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect();
    if types.is_empty() {
        return Err(FlamencoError::MissingTaskTypes);
    }
    let mut s = String::from(
        "# UFL-generated Flamenco Worker config.\n\
         # Written to flamenco-worker.yaml in this worker's install directory.\n\
         # Do not share one cwd/yaml across multiple workers.\n\n",
    );
    s.push_str("manager_url: ");
    s.push_str(url);
    s.push('\n');
    s.push_str("task_types:\n");
    for t in types {
        s.push_str("  - ");
        s.push_str(t);
        s.push('\n');
    }
    s.push_str("restart_exit_code: 47\n");
    Ok(s)
}

/// Render YAML from resolved worker prefs.
pub fn render_worker_yaml_from_prefs(
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<String, FlamencoError> {
    let resolved = FlamencoResolved::from_prefs(worker, global)?;
    render_worker_yaml(&resolved.manager_url, &resolved.task_types)
}

/// True when the worker has a Flamenco type block (even if incomplete).
pub fn is_flamenco_worker(worker: &WorkerConfig) -> bool {
    worker.worker_types.flamenco.is_some()
}

/// Workers that include Flamenco configuration.
pub fn flamenco_workers(workers: &[WorkerConfig]) -> Vec<&WorkerConfig> {
    workers.iter().filter(|w| is_flamenco_worker(w)).collect()
}

/// Attach an empty Flamenco block (install/manager/types left for the user / globals).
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
                    install_dir: String::new(),
                    manager_url: String::new(),
                    task_types: vec!["misc".into(), "cpu".into()],
                }),
            },
        }
    }

    fn sample_global() -> GlobalSettings {
        GlobalSettings {
            flamenco_worker_path: r"C:\Flamenco".into(),
            flamenco_worker_exe: String::new(),
            flamenco_manager_url: "http://manager:8080/".into(),
            network_drive_maps: vec![NetworkDriveMap {
                drive: "F:".into(),
                unc: r"\\fileserver\share".into(),
                ..Default::default()
            }],
            network_share_username: "farm".into(),
            network_share_password: "secret".into(),
            ..GlobalSettings::default()
        }
    }

    #[test]
    fn payload_includes_drive_maps_path_and_default_exe() {
        let script = build_payload(&sample_worker(), &sample_global()).expect("payload");
        assert!(script.contains("Drive = 'F:'"));
        assert!(script.contains(r"\\fileserver\share") || script.contains("\\\\fileserver\\share"));
        assert!(script.contains("User = ''"));
        assert!(script.contains("Pass = ''"));
        assert!(script.contains("$mapUser"));
        assert!(script.contains("$mapPass"));
        assert!(script.contains("/user:"));
        assert!(script.contains("flamenco-worker.exe"));
        assert!(script.contains("Set-Location"));
        assert!(script.contains(r"C:\Flamenco") || script.contains("C:\\Flamenco"));
        assert!(script.contains("Payload script starting"));
        assert!(script.contains("Write-UflLog"));
        assert!(script.contains("FileShare]::ReadWrite"));
        assert!(script.contains("Warn: net use failed"));
        assert!(script.contains("continuing without it"));
        assert!(script.contains("already available"));
        assert!(script.contains("Invoke-NetUseTimed"));
        assert!(script.contains("net use timed out"));
        assert!(script.contains("1219"));
        assert!(script.contains("Start-Process -FilePath $exePath"));
        assert!(script.contains("-NoNewWindow"));
        assert!(!script.contains("Error: net use failed"));
        assert!(!script.contains("192.168."));
    }

    #[test]
    fn payload_embeds_per_map_creds_when_set() {
        let mut global = sample_global();
        global.network_drive_maps[0].username = "map-user".into();
        global.network_drive_maps[0].password = "map-secret".into();
        let script = build_payload(&sample_worker(), &global).expect("payload");
        assert!(script.contains("User = 'map-user'"));
        assert!(script.contains("Pass = 'map-secret'"));
        assert!(script.contains("$mapUser"));
        assert!(script.contains("$mapPass"));
    }

    #[test]
    fn empty_maps_leave_session_intact() {
        let mut global = sample_global();
        global.network_drive_maps.clear();
        let script = build_payload(&sample_worker(), &global).expect("payload");
        assert!(script.contains("Leaving existing network drive maps intact"));
        assert!(script.contains("$driveMaps = @()"));
        assert!(!script.contains("Drive = 'F:'"));
    }

    #[test]
    fn empty_global_path_falls_back_to_localappdata_ufl() {
        let mut global = sample_global();
        global.flamenco_worker_path.clear();
        let resolved = FlamencoResolved::from_prefs(&sample_worker(), &global).expect("ok");
        assert_eq!(resolved.worker_path, DEFAULT_FLAMENCO_REMOTE_DIR);
        assert_eq!(
            localappdata_relative(&resolved.worker_path),
            Some(r"UFL\Flamenco")
        );
        let script = build_payload(&sample_worker(), &global).expect("payload");
        assert!(script.contains("$env:LOCALAPPDATA"));
        assert!(
            script.contains("UFL\\Flamenco")
                || script.contains(r"UFL\Flamenco")
                || script.contains("UFL")
        );
        // Single-quoted PS path must not double every backslash (would become UFL\\Flamenco).
        assert!(!script.contains(r"'UFL\\Flamenco'"));
    }

    #[test]
    fn worker_install_dir_overrides_global() {
        let mut worker = sample_worker();
        let f = worker.worker_types.flamenco.as_mut().unwrap();
        f.install_dir = r"D:\LocalFlamenco".into();
        let resolved = FlamencoResolved::from_prefs(&worker, &sample_global()).expect("ok");
        assert_eq!(resolved.worker_path, r"D:\LocalFlamenco");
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

    #[test]
    fn yaml_renderer_matches_shape() {
        let yaml = render_worker_yaml("http://manager:8080/", &["misc".into(), "nvenc".into()])
            .expect("yaml");
        assert!(yaml.contains("manager_url: http://manager:8080\n"));
        assert!(yaml.contains("task_types:\n  - misc\n  - nvenc\n"));
        assert!(yaml.contains("restart_exit_code: 47\n"));
    }

    #[test]
    fn yaml_requires_manager_and_types() {
        assert_eq!(
            render_worker_yaml("", &["misc".into()]),
            Err(FlamencoError::MissingManagerUrl)
        );
        assert_eq!(
            render_worker_yaml("http://m", &[]),
            Err(FlamencoError::MissingTaskTypes)
        );
    }

    #[test]
    fn empty_worker_task_types_use_global_defaults() {
        let mut worker = sample_worker();
        worker.worker_types.flamenco.as_mut().unwrap().task_types.clear();
        let resolved = FlamencoResolved::from_prefs(&worker, &sample_global()).expect("ok");
        assert_eq!(
            resolved.task_types,
            crate::prefs::default_flamenco_task_types()
        );
    }
}
