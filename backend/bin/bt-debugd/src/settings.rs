//! Performance thresholds (R15, AGENT_PROMPT §3.11). Stored as plain JSON in
//! `config/settings/performance.json`; every AC that measures time reads the current values.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Performance {
    /// One request attempt (R12: 500 ms).
    pub command_timeout_ms: u64,
    /// Retries after a timeout; total transmissions = 1 + retries (R12: 1).
    pub command_retries: u8,
    /// Opening the SPP port (R23: 5 s).
    pub link_connect_timeout_ms: u64,
    /// No valid frame for this long means the link is lost (R23 / 5006: 3 s).
    pub link_loss_timeout_ms: u64,
    /// Parameters per group download (R25: 16).
    pub batch_limit: usize,
    /// Telemetry batching towards the frontend (§5.4: 50 ms).
    pub telemetry_batch_ms: u64,
    /// Reconnect attempts and spacing (R23: 3 × 2 s).
    pub reconnect_attempts: u32,
    pub reconnect_interval_ms: u64,
    /// How long the readback diff is shown after reconnect (R12: 5 s).
    pub readback_show_ms: u64,
    /// Whole parameter-set download budget (R15: 3 s for ≤32 items).
    pub param_set_timeout_ms: u64,
}

impl Default for Performance {
    fn default() -> Self {
        Self {
            command_timeout_ms: 500,
            command_retries: 1,
            link_connect_timeout_ms: 5000,
            link_loss_timeout_ms: 3000,
            batch_limit: 16,
            telemetry_batch_ms: 50,
            reconnect_attempts: 3,
            reconnect_interval_ms: 2000,
            readback_show_ms: 5000,
            param_set_timeout_ms: 3000,
        }
    }
}

impl Performance {
    pub fn retry_policy(&self) -> session::RetryPolicy {
        session::RetryPolicy {
            timeout: std::time::Duration::from_millis(self.command_timeout_ms.clamp(50, 10_000)),
            max_attempts: self.command_retries.saturating_add(1).clamp(1, 5),
        }
    }

    /// Clamp every field into a sane range; returns the list of fields that were adjusted.
    pub fn sanitized(mut self) -> (Self, Vec<String>) {
        let mut notes: Vec<String> = Vec::new();
        let fix = |name: &str, value: &mut u64, lo: u64, hi: u64, notes: &mut Vec<String>| {
            if *value < lo || *value > hi {
                notes.push(format!("{name}: {value} 超出 {lo}–{hi}，已修正"));
                *value = (*value).clamp(lo, hi);
            }
        };
        fix("commandTimeoutMs", &mut self.command_timeout_ms, 50, 10_000, &mut notes);
        fix("linkConnectTimeoutMs", &mut self.link_connect_timeout_ms, 500, 30_000, &mut notes);
        fix("linkLossTimeoutMs", &mut self.link_loss_timeout_ms, 500, 30_000, &mut notes);
        fix("telemetryBatchMs", &mut self.telemetry_batch_ms, 10, 1000, &mut notes);
        fix("reconnectIntervalMs", &mut self.reconnect_interval_ms, 200, 60_000, &mut notes);
        fix("readbackShowMs", &mut self.readback_show_ms, 500, 60_000, &mut notes);
        fix("paramSetTimeoutMs", &mut self.param_set_timeout_ms, 500, 60_000, &mut notes);
        if !(1..=16).contains(&self.batch_limit) {
            notes.push(format!("batchLimit: {} 超出 1–16，已修正", self.batch_limit));
            self.batch_limit = self.batch_limit.clamp(1, 16);
        }
        if !(1..=4).contains(&self.command_retries) {
            notes.push(format!("commandRetries: {} 超出 1–4，已修正", self.command_retries));
            self.command_retries = self.command_retries.clamp(1, 4);
        }
        if !(1..=10).contains(&self.reconnect_attempts) {
            notes.push(format!("reconnectAttempts: {} 超出 1–10，已修正", self.reconnect_attempts));
            self.reconnect_attempts = self.reconnect_attempts.clamp(1, 10);
        }
        (self, notes)
    }
}

pub fn path(config_dir: &Path) -> PathBuf {
    config_dir.join("settings").join("performance.json")
}

/// Missing file = defaults (a fresh install must run without setup). Invalid fields are clamped
/// and reported; the daemon never refuses to start because of this file.
pub fn load(config_dir: &Path) -> (Performance, Vec<String>) {
    let file = path(config_dir);
    let parsed = match std::fs::read_to_string(&file) {
        Ok(text) => match serde_json::from_str::<Performance>(&text) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(target: "audit", path = %file.display(), "performance.json invalid ({e}); using defaults");
                Performance::default()
            }
        },
        Err(_) => Performance::default(),
    };
    parsed.sanitized()
}

/// Atomic write (temp + fsync + persist), same discipline as the store (R7).
pub fn save(config_dir: &Path, perf: &Performance) -> std::io::Result<()> {
    let file = path(config_dir);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let dir = file.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(serde_json::to_vec_pretty(perf).map_err(std::io::Error::other)?.as_slice())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&file).map_err(|e| std::io::Error::other(format!("persist performance.json: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_requirements() {
        let p = Performance::default();
        assert_eq!(p.command_timeout_ms, 500);
        assert_eq!(p.command_retries, 1);
        assert_eq!(p.batch_limit, 16);
        assert_eq!(p.telemetry_batch_ms, 50);
        assert_eq!(p.link_loss_timeout_ms, 3000);
        assert_eq!(p.reconnect_attempts, 3);
        assert_eq!(p.reconnect_interval_ms, 2000);
        let policy = p.retry_policy();
        assert_eq!(policy.max_attempts, 2);
    }

    #[test]
    fn out_of_range_values_are_clamped_with_notes() {
        let p = Performance {
            command_timeout_ms: 1,
            batch_limit: 99,
            command_retries: 0,
            ..Performance::default()
        }
        .sanitized();
        assert_eq!(p.0.command_timeout_ms, 50);
        assert_eq!(p.0.batch_limit, 16);
        assert_eq!(p.0.command_retries, 1);
        assert_eq!(p.1.len(), 3);
    }

    #[test]
    fn missing_file_uses_defaults_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let (p, notes) = load(dir.path());
        assert_eq!(p, Performance::default());
        assert!(notes.is_empty());
        let custom = Performance { command_timeout_ms: 250, ..Performance::default() };
        save(dir.path(), &custom).unwrap();
        assert_eq!(load(dir.path()).0.command_timeout_ms, 250);
    }
}
