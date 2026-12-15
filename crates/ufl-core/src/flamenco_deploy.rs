//! Deploy Flamenco binaries / worker YAML over SSH and revive stuck workers.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use base64::Engine;

use crate::flamenco::{
    render_worker_yaml_from_prefs, resolve_remote_dir, FlamencoError, FlamencoResolved,
    DEFAULT_WORKER_EXE,
};
use crate::prefs::{GlobalSettings, WorkerConfig};
use crate::ps_templates;
use crate::ssh::SshClient;
use crate::worker::{self, WorkerError, WorkerKind};

const WRITE_REMOTE_BYTES_PS1: &str = include_str!("../scripts/write_remote_bytes.ps1");
const ENSURE_REMOTE_DIR_PS1: &str = include_str!("../scripts/ensure_remote_dir.ps1");
const FORCE_KILL_FLAMENCO_PS1: &str = include_str!("../scripts/force_kill_flamenco.ps1");

/// Join remote Windows path segments with backslashes.
fn join_remote(base: &str, rel: &str) -> String {
    let base = base.trim_end_matches(['\\', '/']);
    let rel = rel.trim_start_matches(['\\', '/']).replace('/', "\\");
    if rel.is_empty() {
        base.to_string()
    } else {
        format!("{base}\\{rel}")
    }
}

fn ensure_remote_dir(ssh: &SshClient, worker: &WorkerConfig, dir: &str) -> Result<(), WorkerError> {
    let script = ps_templates::fill(ENSURE_REMOTE_DIR_PS1, &[("REMOTE_DIR", dir)]);
    ssh.execute_remote_script(worker, &script, false)?;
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

fn local_exe_path(global: &GlobalSettings) -> Result<PathBuf, FlamencoError> {
    let root = global.flamenco_install_root.trim();
    if root.is_empty() {
        return Err(FlamencoError::MissingInstallRoot);
    }
    let exe = {
        let e = global.flamenco_worker_exe.trim();
        if e.is_empty() {
            DEFAULT_WORKER_EXE
        } else {
            e
        }
    };
    let path = Path::new(root).join(exe);
    if !path.is_file() {
        return Err(FlamencoError::LocalExeMissing {
            path: path.display().to_string(),
        });
    }
    Ok(path)
}

fn collect_tools_files(tools_dir: &Path) -> Result<Vec<(PathBuf, String)>, WorkerError> {
    let mut out = Vec::new();
    if !tools_dir.is_dir() {
        return Ok(out);
    }
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<(PathBuf, String)>) -> Result<(), WorkerError> {
        let entries = fs::read_dir(dir).map_err(|e| WorkerError::Payload(format!("read tools: {e}")))?;
        for entry in entries {
            let entry = entry.map_err(|e| WorkerError::Payload(format!("read tools entry: {e}")))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}\\{name}")
            };
            if path.is_dir() {
                walk(&path, &rel, out)?;
            } else if path.is_file() {
                out.push((path, format!("tools\\{rel}")));
            }
        }
        Ok(())
    }
    walk(tools_dir, "", &mut out)?;
    Ok(out)
}

/// Copy control-side Flamenco exe (+ optional `tools\`) to the worker's remote install dir.
pub fn deploy_flamenco_binaries(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<(), WorkerError> {
    worker::ensure_worker_ready(worker, WorkerKind::Flamenco)?;
    let flamenco = worker
        .worker_types
        .flamenco
        .as_ref()
        .ok_or(WorkerError::NotConfigured {
            worker: worker.name.clone(),
            kind: WorkerKind::Flamenco,
        })?;
    let remote_dir = resolve_remote_dir(flamenco, global);
    let local_exe = local_exe_path(global)?;
    let exe_name = local_exe
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| DEFAULT_WORKER_EXE.to_string());

    ensure_remote_dir(ssh, worker, &remote_dir)?;
    let remote_exe = join_remote(&remote_dir, &exe_name);
    // Prefer SCP for large binaries; fall back to Base64 write on failure.
    if let Err(scp_err) = ssh.copy_file_to_remote(worker, &local_exe, &remote_exe) {
        let bytes = fs::read(&local_exe).map_err(|e| WorkerError::Payload(format!("read exe: {e}")))?;
        write_remote_bytes(ssh, worker, &remote_exe, &bytes).map_err(|e| {
            WorkerError::Payload(format!(
                "SCP failed ({scp_err}); Base64 write also failed: {e}"
            ))
        })?;
    }

    let tools_dir = Path::new(global.flamenco_install_root.trim()).join("tools");
    for (local, rel) in collect_tools_files(&tools_dir)? {
        let remote = join_remote(&remote_dir, &rel);
        // Ensure parent exists (nested tools).
        if let Some(parent) = Path::new(&remote).parent() {
            ensure_remote_dir(ssh, worker, &parent.to_string_lossy())?;
        }
        if let Err(scp_err) = ssh.copy_file_to_remote(worker, &local, &remote) {
            let bytes =
                fs::read(&local).map_err(|e| WorkerError::Payload(format!("read {}: {e}", local.display())))?;
            write_remote_bytes(ssh, worker, &remote, &bytes).map_err(|e| {
                WorkerError::Payload(format!(
                    "SCP tools failed ({scp_err}); Base64 write also failed: {e}"
                ))
            })?;
        }
    }
    Ok(())
}

/// Write `flamenco-worker.yaml` into the resolved remote install dir.
pub fn deploy_flamenco_yaml(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<(), WorkerError> {
    worker::ensure_worker_ready(worker, WorkerKind::Flamenco)?;
    let resolved = FlamencoResolved::from_prefs(worker, global)?;
    let yaml = render_worker_yaml_from_prefs(worker, global)?;
    ensure_remote_dir(ssh, worker, &resolved.worker_path)?;
    let remote_yaml = join_remote(&resolved.worker_path, "flamenco-worker.yaml");
    write_remote_bytes(ssh, worker, &remote_yaml, yaml.as_bytes())?;
    Ok(())
}

/// Stop via controller, force-kill leftover processes, redeploy YAML, start.
pub fn revive_flamenco_worker(
    ssh: &SshClient,
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<(), WorkerError> {
    worker::ensure_worker_ready(worker, WorkerKind::Flamenco)?;
    let resolved = FlamencoResolved::from_prefs(worker, global)?;
    // Soft stop through UnifiedWorkers controller (best-effort).
    let _ = worker::stop_worker(ssh, worker, WorkerKind::Flamenco);
    thread::sleep(Duration::from_secs(2));
    force_kill_flamenco(ssh, worker, &resolved.worker_exe)?;
    thread::sleep(Duration::from_secs(1));
    deploy_flamenco_yaml(ssh, worker, global)?;
    worker::start_worker(ssh, worker, global, WorkerKind::Flamenco)?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_remote_normalizes() {
        assert_eq!(
            join_remote(r"C:\Program Files\Flamenco\", r"tools/ffmpeg.exe"),
            r"C:\Program Files\Flamenco\tools\ffmpeg.exe"
        );
    }

    #[test]
    fn scripts_have_placeholders() {
        assert!(WRITE_REMOTE_BYTES_PS1.contains("@@REMOTE_PATH@@"));
        assert!(WRITE_REMOTE_BYTES_PS1.contains("@@FILE_BASE64@@"));
        assert!(ENSURE_REMOTE_DIR_PS1.contains("@@REMOTE_DIR@@"));
        assert!(FORCE_KILL_FLAMENCO_PS1.contains("@@EXE_BASE_NAME@@"));
    }
}
