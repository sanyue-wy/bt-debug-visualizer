//! runtime.json — port + one-time token discovery for the CLI and a reopened frontend (R8, R34).
//!
//! Kept in `%LOCALAPPDATA%\<product>\`. `%LOCALAPPDATA%` is already user-scoped by Windows; we
//! additionally try to tighten the ACL to the current user (best effort, never fatal).

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub version: String,
    pub started_at_ms: u64,
    pub mock: bool,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl RuntimeInfo {
    pub fn new(pid: u32, port: u16, token: String, version: &str, mock: bool) -> Self {
        Self { pid, port, token, version: version.to_string(), started_at_ms: now_ms(), mock }
    }
}

pub fn read(path: &Path) -> std::io::Result<RuntimeInfo> {
    let text = std::fs::read_to_string(path)?;
    serde_json::from_str(&text).map_err(|e| std::io::Error::other(format!("{}: {e}", path.display())))
}

/// Atomic write: temp file in the same directory, fsync, then persist over the old file.
pub fn write(path: &Path, info: &RuntimeInfo) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
    let body = serde_json::to_vec_pretty(info).map_err(std::io::Error::other)?;
    tmp.write_all(&body)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| std::io::Error::other(format!("persist runtime.json: {e}")))?;
    restrict_acl(path);
    Ok(())
}

pub fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Best effort: remove inherited ACEs and grant the current user full control.
fn restrict_acl(path: &Path) {
    let user = match std::env::var("USERNAME") {
        Ok(u) if !u.is_empty() => u,
        _ => return,
    };
    let status = std::process::Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(format!("{user}:F"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !matches!(status, Ok(s) if s.success()) {
        tracing::warn!(target: "audit", path = %path.display(), "runtime.json ACL hardening skipped (LOCALAPPDATA is already user-scoped)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_atomic_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.json");
        let a = RuntimeInfo::new(1, 5000, "abc".into(), "0.1.0", false);
        write(&path, &a).unwrap();
        assert_eq!(read(&path).unwrap(), a);
        let b = RuntimeInfo::new(2, 5001, "def".into(), "0.1.0", true);
        write(&path, &b).unwrap();
        assert_eq!(read(&path).unwrap(), b);
        assert!(!dir.path().join("runtime.json.tmp").exists());
    }

    #[test]
    fn missing_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(&dir.path().join("nope.json")).is_err());
    }
}