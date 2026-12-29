//! Deploy Flamenco binaries / worker YAML over SSH and revive stuck workers.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use base64::Engine;

use crate::flamenco::{
    localappdata_relative, render_worker_yaml_from_prefs, resolve_exe_for_os, resolve_remote_dir,
    FlamencoError, FlamencoResolved, DEFAULT_WORKER_EXE, DEFAULT_WORKER_EXE_LINUX,
};
use crate::prefs::{GlobalSettings, WorkerConfig};
use crate::ps_templates;
use crate::ssh::{RemoteOs, SshClient};
use crate::worker::{self, WorkerError, WorkerKind};

const WRITE_REMOTE_BYTES_PS1: &str = include_str!("../scripts/write_remote_bytes.ps1");
const ENSURE_REMOTE_DIR_PS1: &str = include_str!("../scripts/ensure_remote_dir.ps1");
const FORCE_KILL_FLAMENCO_PS1: &str = include_str!("../scripts/force_kill_flamenco.ps1");
const REMOTE_FILE_SIZE_PS1: &str = include_str!("../scripts/remote_file_size.ps1");
const MOVE_REMOTE_FILE_PS1: &str = include_str!("../scripts/move_remote_file.ps1");

/// Base64-in-script is only sane for small files (YAML); large exes blow up `powershell -Command -`.
const MAX_BASE64_DEPLOY_BYTES: u64 = 512 * 1024;

/// Stderr step line tagged with the worker name (needed when batch ops run in parallel).
fn log_w(worker: &WorkerConfig, msg: impl std::fmt::Display) {
    crate::log::worker(&worker.name, msg);
}

/// Path separator for the remote OS.
fn remote_sep(os: RemoteOs) -> char {
    match os {
        RemoteOs::Windows => '\\',
        RemoteOs::Linux => '/',
    }
}

/// Join remote path segments with the separator for `os`.
fn join_remote(base: &str, rel: &str, os: RemoteOs) -> String {
    let sep = remote_sep(os);
    let base = base.trim_end_matches(['\\', '/']);
    let rel = rel
        .trim_start_matches(['\\', '/'])
        .replace(['\\', '/'], &sep.to_string());
    if rel.is_empty() {
        base.to_string()
    } else {
        format!("{base}{sep}{rel}")
    }
}

/// Turn `%LOCALAPPDATA%\…` into an absolute remote path via SSH LocalAppData lookup.
fn expand_remote_dir(
    ssh: &SshClient,
    worker: &WorkerConfig,
    dir: &str,
    os: RemoteOs,
) -> Result<String, WorkerError> {
    if let Some(rel) = localappdata_relative(dir) {
        let unified = ssh.worker_base_path(worker)?;
        let local_appdata = unified.parent().ok_or_else(|| {
            WorkerError::Payload(format!(
                "cannot resolve LocalAppData from {}",
                unified.display()
            ))
        })?;
        return Ok(join_remote(&local_appdata.to_string_lossy(), rel, os));
    }
    Ok(dir.to_string())
}

fn ensure_remote_dir(ssh: &SshClient, worker: &WorkerConfig, dir: &str) -> Result<(), WorkerError> {
    let script = ps_templates::fill(ENSURE_REMOTE_DIR_PS1, &[("REMOTE_DIR", dir)]);
    let out = ssh.execute_remote_script(worker, &script, false)?;
    let line = out
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("ensure dir");
    log_w(worker, line);
    Ok(())
}

fn move_remote_file(
    ssh: &SshClient,
    worker: &WorkerConfig,
    src: &str,
    dst: &str,
) -> Result<(), WorkerError> {
    let script = ps_templates::fill(MOVE_REMOTE_FILE_PS1, &[("SRC", src), ("DST", dst)]);
    let out = ssh.execute_remote_script(worker, &script, false)?;
    let line = out
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("moved");
    log_w(worker, line);
    Ok(())
}

fn write_remote_bytes(
    ssh: &SshClient,
    worker: &WorkerConfig,
    remote_path: &str,
    bytes: &[u8],
) -> Result<(), WorkerError> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    let script = ps_templates::fill(
        WRITE_REMOTE_BYTES_PS1,
        &[("REMOTE_PATH", remote_path), ("FILE_BASE64", &b64)],
    );
    ssh.execute_remote_script(worker, &script, false)?;
    Ok(())
}

/// Remote file length, or `None` if missing / unreadable.
fn remote_file_size(
    ssh: &SshClient,
    worker: &WorkerConfig,
    remote_path: &str,
) -> Result<Option<u64>, WorkerError> {
    let script = ps_templates::fill(REMOTE_FILE_SIZE_PS1, &[("REMOTE_PATH", remote_path)]);
    let output = ssh.execute_remote_script(worker, &script, false)?;
    // Prefer an all-digit line or MISSING (ignore banners / residual stderr).
    let line = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .rev()
        .find(|l| l.eq_ignore_ascii_case("MISSING") || l.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or("MISSING");
    if line.eq_ignore_ascii_case("MISSING") {
        return Ok(None);
    }
    line.parse::<u64>()
        .map(Some)
        .map_err(|e| WorkerError::Payload(format!("parse remote size for {remote_path}: {e} ({line})")))
}

/// Parent of a remote path string without relying on host `Path` semantics.
fn remote_parent(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches(['\\', '/']);
    let idx = trimmed.rfind(['\\', '/'])?;
    if idx == 0 {
        return Some(trimmed[..=0].to_string());
    }
    Some(trimmed[..idx].to_string())
}

/// Leaf name of a remote path.
fn remote_leaf(path: &str) -> &str {
    path.rsplit(['\\', '/'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
}

/// Copy one local file to `remote_path`, verifying size.
///
/// Order: direct SCP → SCP into `%LOCALAPPDATA%\Temp` + Move-Item → Base64 (small files only).
fn deploy_one_file(
    ssh: &SshClient,
    worker: &WorkerConfig,
    local: &Path,
    remote_path: &str,
    os: RemoteOs,
) -> Result<u64, WorkerError> {
    let expected = fs::metadata(local)
        .map_err(|e| WorkerError::Payload(format!("stat {}: {e}", local.display())))?
        .len();

    if let Some(parent) = remote_parent(remote_path) {
        ensure_remote_dir(ssh, worker, &parent)?;
    }

    // 1) Direct SCP into the final path.
    match ssh.copy_file_to_remote(worker, local, remote_path) {
        Ok(()) => {
            if remote_file_size(ssh, worker, remote_path)? == Some(expected) {
                return Ok(expected);
            }
            log_w(
                worker,
                format!(
                    "WARN: SCP ok but size mismatch/missing for {remote_path} (expected {expected})"
                ),
            );
        }
        Err(e) => log_w(worker, format!("WARN: direct SCP failed for {remote_path}: {e}")),
    }

    // 2) SCP into Local\Temp (usually exists), then Move-Item into place.
    let unified = ssh.worker_base_path(worker)?;
    let local_appdata = unified.parent().ok_or_else(|| {
        WorkerError::Payload(format!(
            "cannot resolve LocalAppData from {}",
            unified.display()
        ))
    })?;
    let leaf = remote_leaf(remote_path);
    let temp_remote = join_remote(
        &local_appdata.to_string_lossy(),
        &format!("Temp/ufl-{leaf}"),
        os,
    );
    ensure_remote_dir(
        ssh,
        worker,
        &join_remote(&local_appdata.to_string_lossy(), "Temp", os),
    )?;
    match ssh.copy_file_to_remote(worker, local, &temp_remote) {
        Ok(()) => {
            move_remote_file(ssh, worker, &temp_remote, remote_path)?;
            if remote_file_size(ssh, worker, remote_path)? == Some(expected) {
                return Ok(expected);
            }
            log_w(
                worker,
                format!("WARN: temp SCP+move did not yield expected size for {remote_path}"),
            );
        }
        Err(e) => log_w(worker, format!("WARN: temp SCP failed for {temp_remote}: {e}")),
    }

    // 3) Base64 only for small payloads (YAML). Large exes cannot ride in a -Command - script.
    if expected > MAX_BASE64_DEPLOY_BYTES {
        return Err(WorkerError::Payload(format!(
            "failed to deploy {remote_path} ({expected} bytes): SCP failed and file is too large for Base64 fallback"
        )));
    }
    log_w(
        worker,
        format!("WARN: falling back to Base64 write for {remote_path} ({expected} bytes)"),
    );
    let data =
        fs::read(local).map_err(|e| WorkerError::Payload(format!("read {}: {e}", local.display())))?;
    write_remote_bytes(ssh, worker, remote_path, &data)?;
    match remote_file_size(ssh, worker, remote_path)? {
        Some(n) if n == expected => Ok(expected),
        Some(n) => Err(WorkerError::Payload(format!(
            "wrote {remote_path} but size {n} != expected {expected}"
        ))),
        None => Err(WorkerError::Payload(format!(
            "wrote {remote_path} but file is still missing on remote"
        ))),
    }
}

fn local_exe_path(global: &GlobalSettings, os: RemoteOs) -> Result<PathBuf, FlamencoError> {
    let root = global.flamenco_install_root.trim();
    if root.is_empty() {
        return Err(FlamencoError::MissingInstallRoot);
    }
    let exe = resolve_exe_for_os(global, os);
    let path = Path::new(root).join(&exe);
    if !path.is_file() {
        return Err(FlamencoError::LocalExeMissing {
            path: path.display().to_string(),
        });
    }
    Ok(path)
}

/// Control-side Flamenco distro check (empty root / missing Windows exe) before fanning out deploy.
pub fn ensure_binary_deploy_source(global: &GlobalSettings) -> Result<(), FlamencoError> {
    local_exe_path(global, RemoteOs::Windows).map(|_| ())
}

/// POSIX single-quote for remote `chmod` argv (SCP leaves mode 0644; Linux needs +x).
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Make a just-deployed Linux binary executable; no-op on Windows.
fn chmod_remote_executable(
    ssh: &SshClient,
    worker: &WorkerConfig,
    remote_path: &str,
    os: RemoteOs,
) -> Result<(), WorkerError> {
    if os != RemoteOs::Linux {
        return Ok(());
    }
    let cmd = format!("chmod +x -- {}", shell_single_quote(remote_path));
    ssh.execute_remote_command(worker, &cmd, false)?;
    log_w(worker, format!("chmod +x {remote_path}"));
    Ok(())
}

/// Keep tools that match the remote OS; drop the other platform and macOS-tagged files.
fn tool_relevant_for_remote(file_name: &str, os: RemoteOs) -> bool {
    let n = file_name.to_ascii_lowercase();
    let has_linux = n.contains("linux") || n.ends_with(".so");
    let has_windows = n.contains("windows") || n.ends_with(".exe") || n.ends_with(".dll");
    let has_mac = n.contains("darwin")
        || n.contains("macos")
        || n.contains("-osx")
        || n.contains("_osx")
        || n.ends_with(".dylib");
    if has_mac {
        return false;
    }
    match os {
        RemoteOs::Windows => !has_linux,
        RemoteOs::Linux => !has_windows,
    }
}

fn collect_tools_files(
    worker: &WorkerConfig,
    tools_dir: &Path,
    os: RemoteOs,
) -> Result<Vec<(PathBuf, String)>, WorkerError> {
    let mut out = Vec::new();
    if !tools_dir.is_dir() {
        return Ok(out);
    }
    let sep = remote_sep(os);
    fn walk(
        worker: &WorkerConfig,
        dir: &Path,
        prefix: &str,
        os: RemoteOs,
        sep: char,
        out: &mut Vec<(PathBuf, String)>,
    ) -> Result<(), WorkerError> {
        let entries = fs::read_dir(dir).map_err(|e| WorkerError::Payload(format!("read tools: {e}")))?;
        for entry in entries {
            let entry = entry.map_err(|e| WorkerError::Payload(format!("read tools entry: {e}")))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}{sep}{name}")
            };
            if path.is_dir() {
                walk(worker, &path, &rel, os, sep, out)?;
            } else if path.is_file() {
                if !tool_relevant_for_remote(&name, os) {
                    log_w(
                        worker,
                        format!("skip tool (not for {} remote): {rel}", os.as_str()),
                    );
                    continue;
                }
                out.push((path, format!("tools{sep}{rel}")));
            }
        }
        Ok(())
    }
    walk(worker, tools_dir, "", os, sep, &mut out)?;
    Ok(out)
}

/// Copy control-side Flamenco exe (+ optional `tools\`) to the worker's remote install dir.
///
/// Returns a short summary (remote dir + bytes) for the UI/stderr status line.
pub fn deploy_flamenco_binaries(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<String, WorkerError> {
    worker::ensure_worker_ready(worker, WorkerKind::Flamenco)?;
    let flamenco = worker
        .worker_types
        .flamenco
        .as_ref()
        .ok_or(WorkerError::NotConfigured {
            worker: worker.name.clone(),
            kind: WorkerKind::Flamenco,
        })?;
    let remote_os = ssh.remote_os(worker)?;
    log_w(worker, format!("remote OS: {}", remote_os.as_str()));
    let remote_dir =
        expand_remote_dir(ssh, worker, &resolve_remote_dir(flamenco, global), remote_os)?;
    let local_exe = local_exe_path(global, remote_os)?;
    let exe_name = local_exe
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| match remote_os {
            RemoteOs::Windows => DEFAULT_WORKER_EXE.to_string(),
            RemoteOs::Linux => DEFAULT_WORKER_EXE_LINUX.to_string(),
        });

    log_w(worker, format!("deploy binaries → {remote_dir}"));
    ensure_remote_dir(ssh, worker, &remote_dir)?;
    let remote_exe = join_remote(&remote_dir, &exe_name, remote_os);
    let local_len = fs::metadata(&local_exe)
        .map_err(|e| WorkerError::Payload(format!("stat {}: {e}", local_exe.display())))?
        .len();
    let remote_len = remote_file_size(ssh, worker, &remote_exe)?;
    // Windows: kill only when replacing a different (or missing) exe; identical size means leave the running worker alone.
    // Linux: never kill; in-place replace of a running binary is fine.
    if should_force_kill_before_replace(remote_os, local_len, remote_len) {
        log_w(
            worker,
            format!(
                "deploy: kill flamenco-worker before replace (local {local_len}, remote {remote_len:?})"
            ),
        );
        if let Err(e) = force_kill_flamenco(ssh, worker, &exe_name) {
            log_w(
                worker,
                format!("deploy: kill best-effort (continuing): {e}"),
            );
        }
        // Brief gap so the image unlocks before SCP / temp+Move.
        thread::sleep(Duration::from_millis(400));
    } else if remote_os == RemoteOs::Windows {
        log_w(
            worker,
            format!("deploy: remote exe matches ({local_len} bytes); skip kill"),
        );
    }
    log_w(worker, format!("deploy: {remote_exe}"));
    let exe_bytes = if remote_os == RemoteOs::Windows && remote_len == Some(local_len) {
        // Same bytes already on disk (and possibly still running); skip SCP overwrite.
        log_w(worker, "deploy: skip exe copy (identical size)");
        local_len
    } else {
        deploy_one_file(ssh, worker, &local_exe, &remote_exe, remote_os)?
    };
    chmod_remote_executable(ssh, worker, &remote_exe, remote_os)?;

    let tools_dir = Path::new(global.flamenco_install_root.trim()).join("tools");
    let mut tools_count = 0u32;
    let mut tools_bytes = 0u64;
    for (local, rel) in collect_tools_files(worker, &tools_dir, remote_os)? {
        let remote = join_remote(&remote_dir, &rel, remote_os);
        if let Some(parent) = remote_parent(&remote) {
            ensure_remote_dir(ssh, worker, &parent)?;
        }
        log_w(worker, format!("deploy: {remote}"));
        tools_bytes += deploy_one_file(ssh, worker, &local, &remote, remote_os)?;
        chmod_remote_executable(ssh, worker, &remote, remote_os)?;
        tools_count += 1;
    }

    Ok(format!(
        "{remote_dir} ({exe_name} {exe_bytes} bytes, {tools_count} tools files / {tools_bytes} bytes)"
    ))
}

/// Write `flamenco-worker.yaml` into the resolved remote install dir.
pub fn deploy_flamenco_yaml(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<(), WorkerError> {
    worker::ensure_worker_ready(worker, WorkerKind::Flamenco)?;
    let remote_os = ssh.remote_os(worker)?;
    let resolved = FlamencoResolved::from_prefs_with_os(worker, global, remote_os)?;
    let yaml = render_worker_yaml_from_prefs(worker, global)?;
    let remote_dir = expand_remote_dir(ssh, worker, &resolved.worker_path, remote_os)?;
    ensure_remote_dir(ssh, worker, &remote_dir)?;
    let remote_yaml = join_remote(&remote_dir, "flamenco-worker.yaml", remote_os);
    log_w(worker, format!("deploy YAML: {remote_yaml}"));
    write_remote_bytes(ssh, worker, &remote_yaml, yaml.as_bytes())?;
    Ok(())
}

/// Force-kill leftovers, redeploy YAML, start a new legacy ssh -tt session.
pub fn revive_flamenco_worker(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<worker::WorkerSession, WorkerError> {
    worker::ensure_worker_ready(worker, WorkerKind::Flamenco)?;
    let remote_os = ssh.remote_os(worker)?;
    let resolved = FlamencoResolved::from_prefs_with_os(worker, global, remote_os)?;
    log_w(worker, "revive: signoff");
    let _ = worker::remote_signoff(ssh, worker, global, WorkerKind::Flamenco);
    log_w(worker, "revive: orphan cleanup");
    let _ = worker::orphan_cleanup(ssh, worker, WorkerKind::Flamenco);
    thread::sleep(Duration::from_millis(500));
    log_w(worker, "revive: force-kill");
    force_kill_flamenco(ssh, worker, &resolved.worker_exe)?;
    thread::sleep(Duration::from_millis(500));
    log_w(worker, "revive: redeploy YAML");
    deploy_flamenco_yaml(ssh, worker, global)?;
    log_w(worker, "revive: start");
    worker::start_worker(ssh, worker, global, WorkerKind::Flamenco)
}

fn force_kill_flamenco(
    ssh: &SshClient,
    worker: &WorkerConfig,
    exe_name: &str,
) -> Result<(), WorkerError> {
    let base = Path::new(exe_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "flamenco-worker".into());
    let script = ps_templates::fill(FORCE_KILL_FLAMENCO_PS1, &[("EXE_BASE_NAME", &base)]);
    ssh.execute_remote_script(worker, &script, false)?;
    Ok(())
}

/// Whether Windows deploy should `force_kill_flamenco` before overwriting the worker exe.
///
/// Linux never kills (in-place replace is fine). Windows kills only when the remote file is missing or a different size than the local candidate; identical size skips the kill.
fn should_force_kill_before_replace(
    os: RemoteOs,
    local_len: u64,
    remote_len: Option<u64>,
) -> bool {
    match os {
        RemoteOs::Linux => false,
        RemoteOs::Windows => remote_len != Some(local_len),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_force_kill_skips_identical_windows_exe() {
        assert!(!should_force_kill_before_replace(
            RemoteOs::Windows,
            20_336_128,
            Some(20_336_128)
        ));
        assert!(should_force_kill_before_replace(
            RemoteOs::Windows,
            20_336_128,
            Some(19_000_000)
        ));
        assert!(should_force_kill_before_replace(
            RemoteOs::Windows,
            20_336_128,
            None
        ));
        // Linux never kills regardless of size mismatch.
        assert!(!should_force_kill_before_replace(
            RemoteOs::Linux,
            19_877_563,
            None
        ));
        assert!(!should_force_kill_before_replace(
            RemoteOs::Linux,
            19_877_563,
            Some(1)
        ));
    }

    #[test]
    fn join_remote_normalizes_windows() {
        assert_eq!(
            join_remote(
                r"C:\Program Files\Flamenco\",
                r"tools/ffmpeg.exe",
                RemoteOs::Windows
            ),
            r"C:\Program Files\Flamenco\tools\ffmpeg.exe"
        );
    }

    #[test]
    fn join_remote_normalizes_linux() {
        assert_eq!(
            join_remote("/home/worker/.local/share", r"UFL\Flamenco", RemoteOs::Linux),
            "/home/worker/.local/share/UFL/Flamenco"
        );
        assert_eq!(
            join_remote(
                "/home/worker/.local/share/UFL/Flamenco",
                "flamenco-worker.yaml",
                RemoteOs::Linux
            ),
            "/home/worker/.local/share/UFL/Flamenco/flamenco-worker.yaml"
        );
    }

    #[test]
    fn tool_filter_matches_remote_os() {
        assert!(tool_relevant_for_remote(
            "ffmpeg-windows-amd64.exe",
            RemoteOs::Windows
        ));
        assert!(!tool_relevant_for_remote(
            "ffmpeg-windows-amd64.exe",
            RemoteOs::Linux
        ));
        assert!(tool_relevant_for_remote(
            "ffmpeg-linux-amd64",
            RemoteOs::Linux
        ));
        assert!(!tool_relevant_for_remote(
            "ffmpeg-linux-amd64",
            RemoteOs::Windows
        ));
        assert!(tool_relevant_for_remote("notes.txt", RemoteOs::Windows));
        assert!(tool_relevant_for_remote("notes.txt", RemoteOs::Linux));
        assert!(!tool_relevant_for_remote(
            "ffmpeg-darwin-arm64",
            RemoteOs::Windows
        ));
    }

    #[test]
    fn scripts_have_placeholders() {
        assert!(WRITE_REMOTE_BYTES_PS1.contains("@@REMOTE_PATH@@"));
        assert!(WRITE_REMOTE_BYTES_PS1.contains("@@FILE_BASE64@@"));
        assert!(ENSURE_REMOTE_DIR_PS1.contains("@@REMOTE_DIR@@"));
        assert!(FORCE_KILL_FLAMENCO_PS1.contains("@@EXE_BASE_NAME@@"));
        assert!(REMOTE_FILE_SIZE_PS1.contains("@@REMOTE_PATH@@"));
        assert!(MOVE_REMOTE_FILE_PS1.contains("@@SRC@@"));
        assert!(MOVE_REMOTE_FILE_PS1.contains("@@DST@@"));
    }
}
