//! Filesystem layout (R7): config is separated from the executable.

use std::path::{Path, PathBuf};

pub const PRODUCT: &str = "bt-debug-visualizer";

pub fn local_appdata() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("LocalAppData"))
}

/// Per-user application directory: runtime.json lives here, config may live anywhere.
pub fn app_dir() -> PathBuf {
    local_appdata().join(PRODUCT)
}

pub fn runtime_path() -> PathBuf {
    app_dir().join("runtime.json")
}

pub fn default_config_dir() -> PathBuf {
    app_dir().join("config")
}

/// Directories from R7. Missing ones are created; nothing is deleted.
pub fn ensure_config_dirs(config_dir: &Path) -> std::io::Result<()> {
    for sub in ["gate", "pdef", "params", "settings", "logs", "reason", "telemetry", "profiles"] {
        std::fs::create_dir_all(config_dir.join(sub))?;
    }
    Ok(())
}

/// Resolve relative paths against the current directory for CLI friendliness.
pub fn absolute(path: impl AsRef<Path>) -> PathBuf {
    let p = path.as_ref();
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map(|cwd| cwd.join(p)).unwrap_or_else(|_| p.to_path_buf())
    }
}