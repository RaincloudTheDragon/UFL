//! UFL core - prefs and worker config model (no UI).

pub mod flamenco;
pub mod prefs;
pub mod sheepit;

pub use flamenco::{
    build_payload as build_flamenco_payload, ensure_flamenco, flamenco_workers, is_flamenco_worker,
    FlamencoError, FlamencoResolved, DEFAULT_WORKER_EXE,
};
pub use prefs::{
    app_root, ensure_logs_dir, lines_to_list, list_to_lines, load, load_from_path, logs_dir,
    next_worker_id, prefs_dir, save, save_to_dir, ConfigRoot, FlamencoConfig, GlobalSettings, Prefs,
    SheepItConfig, SshConfig, WorkerConfig, WorkerTypeConfig,
};
pub use sheepit::{
    build_payload as build_sheepit_payload, ensure_sheepit, is_sheepit_worker, sheepit_workers,
    SheepItError, SheepItResolved,
};
