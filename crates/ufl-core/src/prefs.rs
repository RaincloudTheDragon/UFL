//! AppData prefs (workers + global settings).
//!
//! Windows layout: `%AppData%\UFL\config\prefs.json` and `%AppData%\UFL\logs\`.
//! Linux uses the same `UFL` project name via `directories`.

use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

/// Root prefs document (Avalonia `workers.json` shape, camelCase).
pub type Prefs = ConfigRoot;

/// Last SheepIt / Flamenco operation mode (persisted; Flamenco is default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OperationMode {
    #[default]
    Flamenco,
    SheepIt,
}

impl OperationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flamenco => "flamenco",
            Self::SheepIt => "sheepit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigRoot {
    #[serde(default)]
    pub workers: Vec<WorkerConfig>,
    #[serde(default)]
    pub global_settings: GlobalSettings,
    /// Last toolbar operation mode; restored on next launch.
    #[serde(default)]
    pub operation_mode: OperationMode,
    /// When true, progress / chatter lines are kept in the Ctrl+J session log.
    #[serde(default)]
    pub verbose: bool,
    /// Minimizing the main window hides it to the system tray (Windows / Linux). Default on.
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
}

impl Default for ConfigRoot {
    fn default() -> Self {
        Self {
            workers: Vec::new(),
            global_settings: GlobalSettings::default(),
            operation_mode: OperationMode::Flamenco,
            verbose: false,
            minimize_to_tray: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerConfig {
    pub id: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub ssh: SshConfig,
    #[serde(default)]
    pub worker_types: WorkerTypeConfig,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshConfig {
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    /// Extra OpenSSH client args (for example `-i` / `-J`); empty until configured.
    #[serde(default)]
    pub args: String,
}

fn default_ssh_port() -> u16 {
    22
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: default_ssh_port(),
            args: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerTypeConfig {
    #[serde(default)]
    pub sheepit: Option<SheepItConfig>,
    #[serde(default)]
    pub flamenco: Option<FlamencoConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SheepItConfig {
    /// Device id for SheepIt `-gpu`; empty means unset (user picks).
    #[serde(default)]
    pub gpu: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlamencoConfig {
    /// Optional remote install/cwd override; empty uses global `flamenco_worker_path`.
    #[serde(default)]
    pub install_dir: String,
    /// Optional Manager URL override; empty uses global `flamenco_manager_url`.
    #[serde(default)]
    pub manager_url: String,
    /// Capability task types for `flamenco-worker.yaml` (misc, nvenc, cpu, …).
    #[serde(default)]
    pub task_types: Vec<String>,
}

/// Windows letter drive ↔ UNC share pair (Flamenco jobs need letters; `net use` needs UNC).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkDriveMap {
    /// Drive letter including colon (e.g. `F:`).
    #[serde(default)]
    pub drive: String,
    /// UNC share path (e.g. `\\server\share`).
    #[serde(default)]
    pub unc: String,
    /// Optional per-map username; empty reuses [`GlobalSettings::network_share_username`].
    /// Sealed to disk as `ufl1:…` via [`crate::secret`]; plaintext in memory.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    /// Optional per-map password; empty reuses [`GlobalSettings::network_share_password`].
    /// Sealed to disk as `ufl1:…` via [`crate::secret`]; plaintext in memory.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
}

impl NetworkDriveMap {
    /// True when this map overrides the default share username and/or password.
    pub fn has_unique_creds(&self) -> bool {
        !self.username.is_empty() || !self.password.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalSettings {
    /// Public SheepIt client download URLs (product defaults, not private infra).
    #[serde(default = "default_sheepit_jar_urls")]
    pub sheepit_jar_urls: Vec<String>,
    #[serde(default)]
    pub sheep_it_username: String,
    #[serde(default)]
    pub sheep_it_render_key: String,
    /// Default remote Flamenco install/cwd (Program Files path unless overridden per worker).
    #[serde(default)]
    pub flamenco_worker_path: String,
    /// Worker executable file name; empty means [`crate::flamenco::DEFAULT_WORKER_EXE`].
    #[serde(default)]
    pub flamenco_worker_exe: String,
    /// Local Flamenco distribution on the UFL control PC (source for binary deploy).
    #[serde(default)]
    pub flamenco_install_root: String,
    /// Default Flamenco Manager URL written into worker YAML.
    #[serde(default)]
    pub flamenco_manager_url: String,
    /// Default worker `task_types` when a worker leaves its list empty.
    #[serde(default = "default_flamenco_task_types")]
    pub flamenco_task_types: Vec<String>,
    /// Global Windows drive maps applied by the Flamenco Start payload.
    #[serde(default)]
    pub network_drive_maps: Vec<NetworkDriveMap>,
    /// Share username for `net use /user:` (empty = map as the interactive session user).
    /// Sealed to disk as `ufl1:…` via [`crate::secret`]; plaintext in memory.
    #[serde(default)]
    pub network_share_username: String,
    /// Share password for `net use`. Sealed to disk as `ufl1:…`; plaintext in memory.
    #[serde(default)]
    pub network_share_password: String,
    /// When true, Start uses `ssh -t` so workers can keep running after UFL death (Manager may show error until the next Start). Default false forces `-tt` so workers die with UFL.
    #[serde(default, alias = "workersSurviveOperatorDeath")]
    pub workers_survive_ufl_death: bool,
}

fn default_sheepit_jar_urls() -> Vec<String> {
    vec![
        "https://www.sheepit-renderfarm.com/media/applet/client-latest.php".to_string(),
        "https://www.sheepit-renderfarm.com/media/applet/client-latest.jar".to_string(),
    ]
}

/// Stock Flamenco Manager job-type style capabilities used as global defaults.
pub fn default_flamenco_task_types() -> Vec<String> {
    vec![
        "blender".into(),
        "file-management".into(),
        "misc".into(),
        "video-encoding".into(),
        "ffmpeg".into(),
    ]
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            sheepit_jar_urls: default_sheepit_jar_urls(),
            sheep_it_username: String::new(),
            sheep_it_render_key: String::new(),
            flamenco_worker_path: String::new(),
            flamenco_worker_exe: String::new(),
            flamenco_install_root: String::new(),
            flamenco_manager_url: String::new(),
            flamenco_task_types: default_flamenco_task_types(),
            network_drive_maps: Vec::new(),
            network_share_username: String::new(),
            network_share_password: String::new(),
            workers_survive_ufl_death: false,
        }
    }
}

/// Next unused positive worker id (contiguous 1..=N after [`renumber_worker_ids`]).
pub fn next_worker_id(workers: &[WorkerConfig]) -> i32 {
    (workers.len() as i32).saturating_add(1)
}

/// Assign `id = 1..=N` in list order so display numbers stay contiguous after delete/reorder.
pub fn renumber_worker_ids(workers: &mut [WorkerConfig]) {
    for (i, w) in workers.iter_mut().enumerate() {
        w.id = (i + 1) as i32;
    }
}

/// List letter↔UNC maps currently active on this control PC (Windows only).
///
/// Uses `Win32_MappedLogicalDisk` so cloud/redirected providers that expose a UNC are included.
/// Non-Windows hosts return an error (letter drives are a Windows Flamenco concern).
pub fn list_local_network_drive_maps() -> Result<Vec<NetworkDriveMap>, String> {
    #[cfg(not(windows))]
    {
        return Err("Importing drive maps is only available on Windows.".into());
    }
    #[cfg(windows)]
    {
        list_local_network_drive_maps_windows()
    }
}

#[cfg(windows)]
fn list_local_network_drive_maps_windows() -> Result<Vec<NetworkDriveMap>, String> {
    use std::process::Command;

    #[derive(Deserialize)]
    struct MappedDisk {
        #[serde(rename = "DeviceID")]
        device_id: String,
        #[serde(rename = "ProviderName")]
        provider_name: String,
    }

    // Force a JSON array even for 0/1 results (ConvertTo-Json alone returns an object for one row).
    const LIST_MAPPED_DRIVES_PS1: &str = include_str!("../scripts/list_mapped_drives.ps1");
    let script = crate::ps_templates::minify_for_encoded_command(LIST_MAPPED_DRIVES_PS1);
    let encoded = crate::ps_templates::encode_powershell_unicode_base64(&script);
    let output = Command::new("powershell")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .output()
        .map_err(|e| format!("run powershell for mapped drives: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "listing mapped drives failed (exit {}): {}",
            output.status.code().unwrap_or(-1),
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json = stdout.trim();
    if json.is_empty() || json == "null" {
        return Ok(Vec::new());
    }
    let disks: Vec<MappedDisk> =
        serde_json::from_str(json).map_err(|e| format!("parse mapped drives JSON: {e}: {json}"))?;
    let mut maps = Vec::new();
    for disk in disks {
        let drive = normalize_local_drive_letter(&disk.device_id);
        let unc = disk.provider_name.trim();
        if drive.is_empty() || unc.is_empty() {
            continue;
        }
        maps.push(NetworkDriveMap {
            drive,
            unc: unc.to_string(),
            ..Default::default()
        });
    }
    maps.sort_by(|a, b| a.drive.cmp(&b.drive));
    maps.dedup_by(|a, b| a.drive == b.drive);
    Ok(maps)
}

#[cfg(windows)]
fn normalize_local_drive_letter(raw: &str) -> String {
    let s = raw.trim().trim_end_matches(['\\', '/']);
    let letters: String = s.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    if letters.len() != 1 {
        return String::new();
    }
    format!("{}:", letters.chars().next().unwrap().to_ascii_uppercase())
}

#[cfg(all(test, windows))]
mod mapped_drive_tests {
    use super::list_local_network_drive_maps;

    #[test]
    fn list_local_maps_succeeds() {
        let maps = list_local_network_drive_maps().expect("list mapped drives");
        for m in &maps {
            assert!(m.drive.ends_with(':'), "drive={}", m.drive);
            assert!(
                m.unc.starts_with('\\') || m.unc.starts_with("//"),
                "unc={}",
                m.unc
            );
        }
    }
}

/// Parse a multiline editor buffer into trimmed non-empty entries.
pub fn lines_to_list(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Join list entries for a multiline editor (one per line).
pub fn list_to_lines(items: &[String]) -> String {
    items.join("\n")
}

/// App config root - Windows: `%AppData%\UFL\config`.
pub fn prefs_dir() -> Option<PathBuf> {
    ProjectDirs::from("", "", "UFL").map(|d| d.config_dir().to_path_buf())
}

/// App root - Windows: `%AppData%\UFL` (parent of `config`).
pub fn app_root() -> Option<PathBuf> {
    prefs_dir().and_then(|d| d.parent().map(|p| p.to_path_buf()))
}

/// Durable logs - Windows: `%AppData%\UFL\logs`.
pub fn logs_dir() -> Option<PathBuf> {
    app_root().map(|d| d.join("logs"))
}

/// Create `logs/` under the UFL app root.
pub fn ensure_logs_dir() -> Result<PathBuf, String> {
    let dir = logs_dir().ok_or_else(|| "could not resolve AppData logs dir".to_string())?;
    fs::create_dir_all(&dir).map_err(|e| format!("create logs dir: {e}"))?;
    Ok(dir)
}

fn prefs_path() -> Option<PathBuf> {
    prefs_dir().map(|d| d.join("prefs.json"))
}

/// Load prefs from AppData; missing/corrupt → defaults (corrupt file is copied aside, never overwritten here).
pub fn load() -> Prefs {
    let Some(path) = prefs_path() else {
        return Prefs::default();
    };
    load_from_path(&path)
}

/// Load prefs from an explicit path (tests / import helpers).
pub fn load_from_path(path: &Path) -> Prefs {
    match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Prefs>(&text) {
            Ok(mut p) => {
                // Share creds are sealed on disk; open into plaintext for the rest of the app.
                if let Some(dir) = path.parent() {
                    if let Err(e) = crate::secret::open_share_creds(&mut p, dir) {
                        eprintln!(
                            "UFL: could not decrypt share credentials ({e}); leaving sealed values as-is"
                        );
                    }
                }
                p
            }
            Err(e) => {
                let bad = path.with_extension("json.bad");
                let _ = fs::copy(path, &bad);
                eprintln!(
                    "UFL: prefs.json failed to parse ({e}); kept copy at {}; using defaults in memory (not saved)",
                    bad.display()
                );
                Prefs::default()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Prefs::default(),
        Err(e) => {
            eprintln!("UFL: could not read prefs.json ({e}); using defaults in memory");
            Prefs::default()
        }
    }
}

/// Save prefs to AppData (creates directory if needed). Rotates `prefs.json.bak` first.
pub fn save(prefs: &Prefs) -> Result<(), String> {
    let dir = prefs_dir().ok_or_else(|| "could not resolve AppData config dir".to_string())?;
    save_to_dir(prefs, &dir)
}

/// Save prefs into an explicit config directory (tests).
///
/// Seals share username/password into the on-disk JSON only; `prefs` in memory stays plaintext.
pub fn save_to_dir(prefs: &Prefs, dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create prefs dir: {e}"))?;
    let path = dir.join("prefs.json");
    if path.is_file() {
        let bak = dir.join("prefs.json.bak");
        let _ = fs::copy(&path, &bak);
    }
    let mut disk = prefs.clone();
    crate::secret::seal_share_creds(&mut disk, dir)?;
    let text = serde_json::to_string_pretty(&disk).map_err(|e| format!("serialize prefs: {e}"))?;
    let tmp = dir.join("prefs.json.tmp");
    fs::write(&tmp, &text).map_err(|e| format!("write prefs tmp: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("replace prefs.json: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_config_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ufl-prefs-test-{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp config dir");
        dir
    }

    #[test]
    fn round_trip_empty_prefs() {
        let dir = temp_config_dir();
        let prefs = Prefs::default();
        save_to_dir(&prefs, &dir).expect("save");
        let loaded = load_from_path(&dir.join("prefs.json"));
        assert_eq!(loaded.workers.len(), 0);
        assert!(loaded.global_settings.sheep_it_username.is_empty());
        assert_eq!(
            loaded.global_settings.sheepit_jar_urls,
            default_sheepit_jar_urls()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trip_worker() {
        let dir = temp_config_dir();
        let prefs = Prefs {
            workers: vec![WorkerConfig {
                id: 1,
                name: "worker-a".into(),
                enabled: true,
                ssh: SshConfig {
                    host: "192.168.1.10".into(),
                    port: 22,
                    args: "-i key".into(),
                },
                worker_types: WorkerTypeConfig {
                    sheepit: Some(SheepItConfig {
                        gpu: "CPU".into(),
                    }),
                    flamenco: Some(FlamencoConfig {
                        install_dir: String::new(),
                        manager_url: String::new(),
                        task_types: vec!["misc".into(), "cpu".into()],
                    }),
                },
            }],
            global_settings: GlobalSettings {
                sheep_it_username: "user".into(),
                sheep_it_render_key: "key".into(),
                flamenco_worker_path: r"C:\flamenco".into(),
                flamenco_install_root: r"D:\FlamencoDist".into(),
                flamenco_manager_url: "http://manager:8080/".into(),
                network_drive_maps: vec![NetworkDriveMap {
                    drive: "F:".into(),
                    unc: r"\\server\share".into(),
                    username: "mapuser".into(),
                    password: "mappass".into(),
                }],
                network_share_username: "shareuser".into(),
                network_share_password: "sharepass".into(),
                ..GlobalSettings::default()
            },
            operation_mode: OperationMode::Flamenco,
            verbose: false,
            minimize_to_tray: true,
        };
        save_to_dir(&prefs, &dir).expect("save");
        let on_disk = fs::read_to_string(dir.join("prefs.json")).expect("read disk");
        // Share creds sealed; rest of JSON stays plain and editable.
        assert!(!on_disk.contains("\"networkShareUsername\": \"shareuser\""));
        assert!(!on_disk.contains("\"networkSharePassword\": \"sharepass\""));
        assert!(!on_disk.contains("\"username\": \"mapuser\""));
        assert!(!on_disk.contains("\"password\": \"mappass\""));
        assert!(on_disk.contains("ufl1:"));
        assert!(on_disk.contains("\"flamencoManagerUrl\""));
        let loaded = load_from_path(&dir.join("prefs.json"));
        assert_eq!(loaded, prefs);
        assert_eq!(loaded.global_settings.network_share_password, "sharepass");
        assert_eq!(loaded.global_settings.network_drive_maps[0].username, "mapuser");
        assert_eq!(loaded.global_settings.network_drive_maps[0].password, "mappass");
        // Second save creates .bak
        save_to_dir(&loaded, &dir).expect("save again");
        assert!(dir.join("prefs.json.bak").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plaintext_share_password_still_loads() {
        let dir = temp_config_dir();
        let json = r#"{
            "workers": [],
            "globalSettings": {
                "networkShareUsername": "plainuser",
                "networkSharePassword": "plainpass"
            }
        }"#;
        fs::write(dir.join("prefs.json"), json).expect("write");
        let loaded = load_from_path(&dir.join("prefs.json"));
        assert_eq!(loaded.global_settings.network_share_username, "plainuser");
        assert_eq!(loaded.global_settings.network_share_password, "plainpass");
        save_to_dir(&loaded, &dir).expect("re-save seals");
        let on_disk = fs::read_to_string(dir.join("prefs.json")).expect("read");
        assert!(on_disk.contains("ufl1:"));
        assert!(!on_disk.contains("plainpass"));
        let again = load_from_path(&dir.join("prefs.json"));
        assert_eq!(again.global_settings.network_share_password, "plainpass");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn camel_case_keys_in_json() {
        let prefs = Prefs::default();
        let text = serde_json::to_string(&prefs).expect("serialize");
        assert!(text.contains("globalSettings"));
        assert!(text.contains("sheepitJarUrls"));
        assert!(text.contains("flamencoWorkerPath"));
        assert!(text.contains("flamencoTaskTypes"));
        assert!(text.contains("\"operationMode\":\"flamenco\""));
        assert!(text.contains("workersSurviveUflDeath"));
        assert!(!text.contains("global_settings"));
    }

    #[test]
    fn workers_survive_ufl_death_defaults_off() {
        assert!(!GlobalSettings::default().workers_survive_ufl_death);
        let loaded: Prefs = serde_json::from_str(r#"{"workers":[]}"#).expect("parse");
        assert!(!loaded.global_settings.workers_survive_ufl_death);
        let aliased: Prefs = serde_json::from_str(
            r#"{"workers":[],"globalSettings":{"workersSurviveOperatorDeath":true}}"#,
        )
        .expect("parse alias");
        assert!(aliased.global_settings.workers_survive_ufl_death);
    }

    #[test]
    fn operation_mode_defaults_to_flamenco() {
        assert_eq!(Prefs::default().operation_mode, OperationMode::Flamenco);
        let loaded: Prefs = serde_json::from_str(r#"{"workers":[]}"#).expect("parse");
        assert_eq!(loaded.operation_mode, OperationMode::Flamenco);
        assert!(loaded.minimize_to_tray);
    }

    #[test]
    fn default_flamenco_task_types_stock() {
        assert_eq!(
            default_flamenco_task_types(),
            vec![
                "blender",
                "file-management",
                "misc",
                "video-encoding",
                "ffmpeg"
            ]
        );
        assert_eq!(
            Prefs::default().global_settings.flamenco_task_types,
            default_flamenco_task_types()
        );
    }

    #[test]
    fn corrupt_prefs_yield_defaults() {
        let dir = temp_config_dir();
        let path = dir.join("prefs.json");
        fs::write(&path, "{not json").expect("write bad");
        let loaded = load_from_path(&path);
        assert_eq!(loaded, Prefs::default());
        assert!(dir.join("prefs.json.bad").is_file() || path.with_extension("json.bad").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
