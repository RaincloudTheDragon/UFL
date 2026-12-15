//! UFL core - prefs and worker config model (no UI).

pub mod prefs;

pub use prefs::{
    app_root, ensure_logs_dir, load, logs_dir, prefs_dir, save, ConfigRoot, FlamencoConfig,
    GlobalSettings, Prefs, SheepItConfig, SshConfig, WorkerConfig, WorkerTypeConfig,
};
