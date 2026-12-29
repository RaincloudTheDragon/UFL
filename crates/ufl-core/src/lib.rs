//! UFL core - prefs, payloads, and OpenSSH worker control (no UI).

pub mod flamenco;
pub mod flamenco_deploy;
pub mod log;
pub mod prefs;
pub mod ps_templates;
pub mod secret;
pub mod sheepit;
pub mod ssh;
pub mod worker;

pub use flamenco::{
    apply_worker_task_types, build_payload as build_flamenco_payload, build_payload_for_os,
    ensure_flamenco, flamenco_workers, is_flamenco_worker, localappdata_relative,
    parse_worker_task_types_plaintext, render_worker_yaml, render_worker_yaml_from_prefs,
    resolve_exe_for_os, worker_task_types_plaintext, ApplyTaskTypesReport, FlamencoError,
    FlamencoResolved, DEFAULT_FLAMENCO_REMOTE_DIR, DEFAULT_WORKER_EXE, DEFAULT_WORKER_EXE_LINUX,
    TASK_TYPE_PRESETS,
};
pub use flamenco_deploy::{
    deploy_flamenco_binaries, deploy_flamenco_yaml, ensure_binary_deploy_source,
    revive_flamenco_worker,
};
pub use prefs::{
    app_root, default_flamenco_task_types, ensure_logs_dir, lines_to_list, list_local_network_drive_maps,
    list_to_lines, load, load_from_path, logs_dir, next_worker_id, prefs_dir, renumber_worker_ids,
    save, save_to_dir, ConfigRoot, FlamencoConfig, GlobalSettings, NetworkDriveMap, OperationMode,
    Prefs, SheepItConfig, SshConfig, WorkerConfig, WorkerTypeConfig,
};
pub use sheepit::{
    build_payload as build_sheepit_payload, ensure_sheepit, is_sheepit_worker, sheepit_workers,
    SheepItError, SheepItResolved,
};
pub use ssh::{
    encode_powershell_unicode_base64, RemoteOs, SshClient, SshConnectionParts, SshError,
};
pub use worker::{
    batch_setstatus_offline, manager_signoff_local, orphan_cleanup, remote_signoff,
    spawn_exit_cleanup, start_worker, stop_worker, teardown_worker_on_exit, WorkerError, WorkerKind,
    WorkerSession,
};
