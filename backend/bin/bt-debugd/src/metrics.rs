//! `/metrics` counters for AC-23 (8 h stability) and queue/frame visibility.
//! Loopback-only; called by the CLI and by the phase-4 soak test.

use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Default)]
pub struct Metrics {
    pub frames_rx: AtomicU64,
    pub frame_errors: AtomicU64,
    /// Subset of `frame_errors` with code 1003 (CRC) — soak CSV needs it separately (OI-10).
    pub crc_errors: AtomicU64,
    pub bytes_rx: AtomicU64,
    pub bytes_tx: AtomicU64,
    pub injections: AtomicU64,
    pub ws_clients: AtomicU64,
    pub ws_messages: AtomicU64,
    pub rejected_handshakes: AtomicU64,
    pub telemetry_frames: AtomicU64,
    pub telemetry_samples: AtomicU64,
}

impl Metrics {
    pub fn inc(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }
}

#[derive(Serialize)]
pub struct MetricsSnapshot {
    pub version: &'static str,
    pub uptime_s: u64,
    pub rss_bytes: u64,
    pub frames_rx: u64,
    pub frame_errors: u64,
    pub crc_errors: u64,
    pub bytes_rx: u64,
    pub bytes_tx: u64,
    pub injections: u64,
    pub ws_clients: u64,
    pub ws_messages: u64,
    pub rejected_handshakes: u64,
    pub telemetry_frames: u64,
    pub telemetry_samples: u64,
    pub device_link: String,
    pub device_state: String,
}

impl Metrics {
    pub fn snapshot(&self, started: Instant) -> MetricsSnapshot {
        MetricsSnapshot {
            version: env!("CARGO_PKG_VERSION"),
            uptime_s: started.elapsed().as_secs(),
            rss_bytes: rss_bytes(),
            frames_rx: self.frames_rx.load(Ordering::Relaxed),
            frame_errors: self.frame_errors.load(Ordering::Relaxed),
            crc_errors: self.crc_errors.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            injections: self.injections.load(Ordering::Relaxed),
            ws_clients: self.ws_clients.load(Ordering::Relaxed),
            ws_messages: self.ws_messages.load(Ordering::Relaxed),
            rejected_handshakes: self.rejected_handshakes.load(Ordering::Relaxed),
            telemetry_frames: self.telemetry_frames.load(Ordering::Relaxed),
            telemetry_samples: self.telemetry_samples.load(Ordering::Relaxed),
            device_link: String::new(),
            device_state: String::new(),
        }
    }
}

/// Working set of this process. Returns 0 if the API is unavailable.
#[cfg(windows)]
pub fn rss_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if ok != 0 { counters.WorkingSetSize as u64 } else { 0 }
}

#[cfg(not(windows))]
pub fn rss_bytes() -> u64 {
    0
}