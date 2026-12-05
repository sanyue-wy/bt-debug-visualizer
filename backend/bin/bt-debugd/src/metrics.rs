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
    /// Bytes currently waiting in the bounded pipeline channel.
    pub pipeline_queue_bytes: AtomicU64,
    /// Largest observed pipeline message count since process start.
    pub pipeline_queue_high_water: AtomicU64,
    /// Physical transport chunks rejected because the pipeline queue was full.
    pub pipeline_overflow: AtomicU64,
    /// Debug/replay injections rejected because the pipeline queue was full.
    pub pipeline_rejected_injections: AtomicU64,
    /// WebSocket response messages rejected because a client's bounded queue was full.
    pub ws_outbound_overflows: AtomicU64,
    /// Current response messages retained across all WebSocket client queues.
    pub ws_outbound_queue_depth: AtomicU64,
    /// Bytes retained in bounded per-client WebSocket response queues.
    pub ws_outbound_queue_bytes: AtomicU64,
    /// Largest per-client response queue observed since process start.
    pub ws_outbound_queue_high_water: AtomicU64,
    /// Largest per-client response queue byte count observed since process start.
    pub ws_outbound_queue_bytes_high_water: AtomicU64,
    /// Events lost by slow WebSocket broadcast subscribers.
    pub broadcast_lagged: AtomicU64,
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
    pub rss_supported: bool,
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
    /// Current pipeline channel length, in messages.
    pub pipeline_queue_depth: usize,
    pub pipeline_queue_capacity: usize,
    /// Current bytes held by queued pipeline byte/injection messages.
    pub pipeline_queue_bytes: u64,
    /// Maximum pipeline channel length observed since process start, in messages.
    pub pipeline_queue_high_water: u64,
    /// Physical chunks rejected at ingress because the pipeline channel was full.
    pub pipeline_overflow: u64,
    /// Debug/replay injections rejected at ingress because the pipeline channel was full.
    pub pipeline_rejected_injections: u64,
    /// Current host normal-lane queue length, in messages.
    pub host_queue_depth: usize,
    /// Current host urgent-lane queue length, in messages.
    pub host_urgent_queue_depth: usize,
    pub host_queue_capacity: usize,
    pub host_urgent_queue_capacity: usize,
    pub host_push_queue_depth: usize,
    pub host_push_queue_capacity: usize,
    /// Host push frames rejected by its bounded push lane since process start.
    pub host_push_dropped: u64,
    /// Stop reports merged into the fixed-size host safety slot since process start.
    pub host_safety_push_coalesced: u64,
    /// WebSocket response messages rejected by bounded per-client queues since process start.
    pub ws_outbound_overflows: u64,
    /// Current queued responses across all clients. Excludes the response being written.
    pub ws_outbound_queue_depth: u64,
    /// Current queued response bytes across all clients. Excludes the response being written.
    pub ws_outbound_queue_bytes: u64,
    /// Maximum queued responses observed for one client since process start.
    pub ws_outbound_queue_high_water: u64,
    pub ws_outbound_queue_capacity_per_client: usize,
    pub ws_outbound_queue_bytes_high_water: u64,
    pub ws_outbound_queue_byte_capacity_per_client: usize,
    pub ws_client_capacity: usize,
    pub ws_requests_in_flight: usize,
    pub ws_request_capacity: usize,
    pub replay_requests_in_flight: usize,
    pub replay_request_capacity: usize,
    /// Current retained entries in the fixed-size broadcast ring.
    pub broadcast_ring_depth: usize,
    /// Capacity of the fixed-size broadcast ring.
    pub broadcast_capacity: usize,
    /// Events lost by lagging WebSocket subscribers since process start.
    pub broadcast_lagged: u64,
    pub device_link: String,
    pub device_state: String,
}

impl Metrics {
    pub fn snapshot(&self, started: Instant) -> MetricsSnapshot {
        MetricsSnapshot {
            version: env!("CARGO_PKG_VERSION"),
            uptime_s: started.elapsed().as_secs(),
            rss_bytes: rss_bytes(),
            rss_supported: cfg!(any(windows, target_os = "linux")),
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
            pipeline_queue_depth: 0,
            pipeline_queue_capacity: 0,
            pipeline_queue_bytes: self.pipeline_queue_bytes.load(Ordering::Relaxed),
            pipeline_queue_high_water: self.pipeline_queue_high_water.load(Ordering::Relaxed),
            pipeline_overflow: self.pipeline_overflow.load(Ordering::Relaxed),
            pipeline_rejected_injections: self.pipeline_rejected_injections.load(Ordering::Relaxed),
            host_queue_depth: 0,
            host_urgent_queue_depth: 0,
            host_queue_capacity: 0,
            host_urgent_queue_capacity: 0,
            host_push_queue_depth: 0,
            host_push_queue_capacity: 0,
            host_push_dropped: 0,
            host_safety_push_coalesced: 0,
            ws_outbound_overflows: self.ws_outbound_overflows.load(Ordering::Relaxed),
            ws_outbound_queue_depth: self.ws_outbound_queue_depth.load(Ordering::Relaxed),
            ws_outbound_queue_bytes: self.ws_outbound_queue_bytes.load(Ordering::Relaxed),
            ws_outbound_queue_high_water: self.ws_outbound_queue_high_water.load(Ordering::Relaxed),
            ws_outbound_queue_bytes_high_water: self.ws_outbound_queue_bytes_high_water.load(Ordering::Relaxed),
            ws_outbound_queue_capacity_per_client: 0,
            ws_outbound_queue_byte_capacity_per_client: 0,
            ws_client_capacity: 0,
            ws_requests_in_flight: 0,
            ws_request_capacity: 0,
            replay_requests_in_flight: 0,
            replay_request_capacity: 0,
            broadcast_ring_depth: 0,
            broadcast_capacity: 0,
            broadcast_lagged: self.broadcast_lagged.load(Ordering::Relaxed),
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
#[cfg(target_os = "linux")]
pub fn rss_bytes() -> u64 {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else { return 0 };
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse::<u64>().ok())
        .map(|kilobytes| kilobytes.saturating_mul(1024))
        .unwrap_or(0)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn rss_bytes() -> u64 {
    0
}
