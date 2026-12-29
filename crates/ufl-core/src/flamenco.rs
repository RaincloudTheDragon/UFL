//! Flamenco worker payload generation and YAML helpers.
//!
//! Builds a Windows PowerShell script that applies global letter↔UNC `net use` maps,
//! cds to the resolved remote install dir, and runs the worker executable.
//! Per-worker YAML (`task_types`) is owned by UFL until Flamenco Worker API lands.

use std::net::ToSocketAddrs;

use crate::prefs::{FlamencoConfig, GlobalSettings, NetworkDriveMap, WorkerConfig};
use crate::ssh::RemoteOs;

/// Default worker binary name when prefs leave `flamenco_worker_exe` empty (Windows).
pub const DEFAULT_WORKER_EXE: &str = "flamenco-worker.exe";

/// Default Linux worker binary when prefs leave `flamenco_worker_exe` empty.
pub const DEFAULT_WORKER_EXE_LINUX: &str = "flamenco-worker";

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
    /// Resolve path/exe/maps/manager/types from prefs (Windows exe default).
    pub fn from_prefs(
        worker: &WorkerConfig,
        global: &GlobalSettings,
    ) -> Result<Self, FlamencoError> {
        Self::from_prefs_with_os(worker, global, RemoteOs::Windows)
    }

    /// Like [`Self::from_prefs`], but pick the worker binary name for `os`.
    pub fn from_prefs_with_os(
        worker: &WorkerConfig,
        global: &GlobalSettings,
        os: RemoteOs,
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
        let worker_exe = resolve_exe_for_os(global, os);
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

/// Worker binary basename for the remote OS (empty prefs → platform default; strip `.exe` on Linux).
pub fn resolve_exe_for_os(global: &GlobalSettings, os: RemoteOs) -> String {
    let configured = global.flamenco_worker_exe.trim();
    match os {
        RemoteOs::Windows => {
            if configured.is_empty() {
                DEFAULT_WORKER_EXE.to_string()
            } else {
                configured.to_string()
            }
        }
        RemoteOs::Linux => {
            if configured.is_empty() {
                DEFAULT_WORKER_EXE_LINUX.to_string()
            } else if configured.len() >= 4
                && configured.as_bytes()[configured.len() - 4..].eq_ignore_ascii_case(b".exe")
            {
                configured[..configured.len() - 4].to_string()
            } else {
                configured.to_string()
            }
        }
    }
}

fn resolve_manager_url(flamenco: &FlamencoConfig, global: &GlobalSettings) -> String {
    let override_url = flamenco.manager_url.trim();
    let raw = if !override_url.is_empty() {
        override_url.trim_end_matches('/').to_string()
    } else {
        global
            .flamenco_manager_url
            .trim()
            .trim_end_matches('/')
            .to_string()
    };
    // Bake an IPv4 literal into deployed YAML / sign-off so workers that cannot resolve the Manager hostname still reach it.
    manager_url_prefer_ipv4(&raw)
}

/// Rewrite `http(s)://hostname:port` to an IPv4 literal resolved on the control PC.
///
/// Worker hosts often resolve Manager hostnames to loopback or Tailscale addresses that do not serve :8080. (I've never gotten UPnP working with Flamenco, also hostnames often don't resolve at all on LAN unless the host is explicitly listed in the system's hosts file.)
/// Leaving an already-literal IPv4 (or unresolvable host) unchanged.
pub fn manager_url_prefer_ipv4(raw: &str) -> String {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return String::new();
    }
    let (scheme, rest) = if let Some(r) = raw.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        ("http", r)
    } else {
        return raw.to_string();
    };
    // Split host[:port][/path…]; Manager URLs are normally host:port with no path.
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return raw.to_string();
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (authority, None),
    };
    // Already an IPv4 literal; keep as-is.
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return raw.to_string();
    }
    let port_num: u16 = port.and_then(|p| p.parse().ok()).unwrap_or(80);
    let Ok(mut addrs) = (host, port_num).to_socket_addrs() else {
        return raw.to_string();
    };
    let Some(v4) = addrs.find(|a| a.is_ipv4()) else {
        return raw.to_string();
    };
    let ip = v4.ip();
    match port {
        Some(p) => format!("{scheme}://{ip}:{p}{path}"),
        None => format!("{scheme}://{ip}{path}"),
    }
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

/// Build the remote PowerShell payload for a Flamenco worker (no network I/O; Windows exe default).
pub fn build_payload(
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<String, FlamencoError> {
    build_payload_for_os(worker, global, RemoteOs::Windows)
}

/// Like [`build_payload`], using the worker binary name for `os`.
pub fn build_payload_for_os(
    worker: &WorkerConfig,
    global: &GlobalSettings,
    os: RemoteOs,
) -> Result<String, FlamencoError> {
    let mut resolved = FlamencoResolved::from_prefs_with_os(worker, global, os)?;
    // `net use` / cmd.exe drive maps are Windows-only; on Linux they delay/fail Start.
    if os == RemoteOs::Linux {
        resolved.network_drive_maps.clear();
    }
    Ok(render_payload(&resolved))
}

/// PowerShell expression that evaluates to the remote install directory.
///
/// Uses `GetFolderPath('LocalApplicationData')`; `$env:LOCALAPPDATA` is empty on Linux pwsh.
fn ps_worker_path_expr(path: &str) -> String {
    if let Some(rel) = localappdata_relative(path) {
        let rel_lit = ps_single_quoted(rel);
        format!(
            "(Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) {rel_lit})"
        )
    } else {
        ps_single_quoted(path)
    }
}

const FLAMENCO_PAYLOAD_PS1: &str = include_str!("../scripts/flamenco_payload.ps1");

fn render_payload(resolved: &FlamencoResolved) -> String {
    let maps_ps = ps_drive_maps_array(&resolved.network_drive_maps);
    let share_user = ps_single_quoted(&resolved.network_share_username);
    let share_pass = ps_single_quoted(&resolved.network_share_password);
    let worker_path_expr = ps_worker_path_expr(&resolved.worker_path);
    let exe = resolved.worker_exe.replace('\'', "''");
    let exe_literal = ps_single_quoted(&resolved.worker_exe);

    crate::ps_templates::fill(
        FLAMENCO_PAYLOAD_PS1,
        &[
            ("DRIVE_MAPS", &maps_ps),
            ("SHARE_USER", &share_user),
            ("SHARE_PASS", &share_pass),
            ("WORKER_PATH_EXPR", &worker_path_expr),
            ("WORKER_EXE_LITERAL", &exe_literal),
            ("WORKER_EXE", &exe),
        ],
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

/// Result of applying a plaintext worker `task_types` blob to prefs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApplyTaskTypesReport {
    /// Workers whose Flamenco `task_types` were replaced.
    pub updated: usize,
    /// Paste names that did not match any worker (case-insensitive).
    pub skipped_unknown: Vec<String>,
}

/// GigaMux-compatible clipboard dump: worker name, then comma-separated `task_types`, alternating lines.
///
/// Prefs list order. Workers without Flamenco still emit a name + empty types line.
pub fn worker_task_types_plaintext(workers: &[WorkerConfig]) -> String {
    let mut lines = Vec::with_capacity(workers.len() * 2);
    for w in workers {
        lines.push(w.name.clone());
        let types = w
            .worker_types
            .flamenco
            .as_ref()
            .map(|f| f.task_types.join(", "))
            .unwrap_or_default();
        lines.push(types);
    }
    lines.join("\n")
}

/// Parse alternating name / comma-separated types lines.
///
/// Blank lines between pairs are skipped. An empty types line (worker with no types) is kept as an empty vec. Odd leftover name with no types line returns `Err`.
pub fn parse_worker_task_types_plaintext(text: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    // Prefer split over lines(): a trailing empty types line (last worker, no types) must survive.
    let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let name = lines[i].trim();
        i += 1;
        if name.is_empty() {
            // Blank separator between pairs (or a trailing newline after the last types line).
            continue;
        }
        if i >= lines.len() {
            return Err(format!(
                "worker '{name}' is missing a task_types line (odd leftover name)"
            ));
        }
        let types_line = lines[i];
        i += 1;
        let mut types = Vec::new();
        for part in types_line.split(',') {
            let t = part.trim();
            if t.is_empty() {
                continue;
            }
            if !types.iter().any(|x: &String| x == t) {
                types.push(t.to_string());
            }
        }
        out.push((name.to_string(), types));
    }
    Ok(out)
}

/// Replace Flamenco `task_types` for workers matched by name (ASCII case-insensitive).
///
/// Ensures Flamenco is enabled on each updated worker. Unknown names are reported, not created.
pub fn apply_worker_task_types(
    workers: &mut [WorkerConfig],
    pairs: &[(String, Vec<String>)],
) -> ApplyTaskTypesReport {
    let mut report = ApplyTaskTypesReport::default();
    for (name, types) in pairs {
        let key = name.to_ascii_lowercase();
        let Some(worker) = workers
            .iter_mut()
            .find(|w| w.name.to_ascii_lowercase() == key)
        else {
            report.skipped_unknown.push(name.clone());
            continue;
        };
        let flamenco = ensure_flamenco(worker);
        flamenco.task_types = types.clone();
        report.updated += 1;
    }
    report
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
        assert!(script.contains("UFL_PAYLOAD_READY"));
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
        assert!(script.contains("GetFolderPath('LocalApplicationData')"));
        assert!(!script.contains("$env:LOCALAPPDATA"));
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
    fn linux_payload_skips_drive_maps() {
        let script =
            build_payload_for_os(&sample_worker(), &sample_global(), RemoteOs::Linux).expect("ok");
        assert!(script.contains("Leaving existing network drive maps intact"));
        assert!(!script.contains("Drive = 'F:'"));
        assert!(script.contains("flamenco-worker"));
        assert!(!script.contains("flamenco-worker.exe"));
        assert!(script.contains("chmod +x"));
    }

    #[test]
    fn resolve_exe_strips_exe_for_linux() {
        let mut global = sample_global();
        assert_eq!(
            resolve_exe_for_os(&global, RemoteOs::Windows),
            DEFAULT_WORKER_EXE
        );
        assert_eq!(
            resolve_exe_for_os(&global, RemoteOs::Linux),
            DEFAULT_WORKER_EXE_LINUX
        );
        global.flamenco_worker_exe = "flamenco-worker.exe".into();
        assert_eq!(
            resolve_exe_for_os(&global, RemoteOs::Linux),
            "flamenco-worker"
        );
        global.flamenco_worker_exe = "custom-worker".into();
        assert_eq!(
            resolve_exe_for_os(&global, RemoteOs::Linux),
            "custom-worker"
        );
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
    fn manager_url_prefer_ipv4_keeps_literal_and_rewrites_host() {
        assert_eq!(
            manager_url_prefer_ipv4("http://10.0.0.1:8080/"),
            "http://10.0.0.1:8080"
        );
        // Resolvable hostnames become an IPv4 literal when DNS returns one; otherwise unchanged.
        let got = manager_url_prefer_ipv4("http://localhost:8080/");
        assert!(
            got.starts_with("http://127.") || got == "http://localhost:8080",
            "unexpected rewrite: {got}"
        );
        // Unresolvable hostnames stay unchanged (unit-test environments without that DNS).
        let kept = manager_url_prefer_ipv4("http://ufl-no-such-manager-host.invalid:8080");
        assert_eq!(kept, "http://ufl-no-such-manager-host.invalid:8080");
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

    #[test]
    fn task_types_plaintext_round_trip() {
        let mut a = sample_worker();
        a.name = "worker-one".into();
        a.worker_types.flamenco.as_mut().unwrap().task_types =
            vec!["misc".into(), "cpu".into(), "nvenc".into()];
        let mut b = sample_worker();
        b.id = 2;
        b.name = "worker-two".into();
        b.worker_types.flamenco = None;
        let text = worker_task_types_plaintext(&[a.clone(), b.clone()]);
        assert_eq!(text, "worker-one\nmisc, cpu, nvenc\nworker-two\n");
        let pairs = parse_worker_task_types_plaintext(&text).expect("parse");
        assert_eq!(
            pairs,
            vec![
                (
                    "worker-one".into(),
                    vec!["misc".into(), "cpu".into(), "nvenc".into()]
                ),
                ("worker-two".into(), vec![]),
            ]
        );
    }

    #[test]
    fn parse_skips_pair_blanks_and_dedupes_types() {
        let pairs = parse_worker_task_types_plaintext(
            "worker-a\nmisc, cpu, misc, , nvenc\n\nworker-b\ncpu\n",
        )
        .expect("parse");
        assert_eq!(
            pairs,
            vec![
                (
                    "worker-a".into(),
                    vec!["misc".into(), "cpu".into(), "nvenc".into()]
                ),
                ("worker-b".into(), vec!["cpu".into()]),
            ]
        );
    }

    #[test]
    fn parse_odd_leftover_name_errors() {
        // No trailing newline → no types line at all (unlike `name\n` which is name + empty types).
        let err = parse_worker_task_types_plaintext("only-name").unwrap_err();
        assert!(err.contains("missing a task_types line"));
    }

    #[test]
    fn apply_task_types_case_insensitive_and_skips_unknown() {
        let mut workers = vec![sample_worker()];
        workers[0].name = "Worker-One".into();
        workers[0].worker_types.flamenco = None;
        let pairs = vec![
            (
                "worker-one".into(),
                vec!["misc".into(), "nvenc-ada".into()],
            ),
            ("missing-worker".into(), vec!["cpu".into()]),
        ];
        let report = apply_worker_task_types(&mut workers, &pairs);
        assert_eq!(report.updated, 1);
        assert_eq!(report.skipped_unknown, vec!["missing-worker".to_string()]);
        let f = workers[0].worker_types.flamenco.as_ref().expect("enabled");
        assert_eq!(f.task_types, vec!["misc".to_string(), "nvenc-ada".to_string()]);
    }
}
