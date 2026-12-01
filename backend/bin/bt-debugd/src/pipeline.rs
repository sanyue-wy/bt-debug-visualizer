//! Byte pipeline: every byte — from the device or injected through the debug byte entry —
//! goes through one framing deframer and one broadcast bus (AC-03, AC-31).
//!
//! Keeping a single deframer for both sources means injected bytes and real device bytes obey
//! exactly the same resynchronisation rules.

use crate::host::{HostHandle, TelemetrySample};
use crate::metrics::Metrics;
use crate::session::DeviceRuntime;
use device::DeviceState;
use errors::{AppError, ErrorDef};
use framing::{Deframer, FrameError};
use protocol::{Frame, FrameKind};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio::sync::mpsc::UnboundedReceiver;
use transport::TransportEvent;
use session::{Client, Disposition};

#[derive(Debug)]
pub enum PipelineCmd {
    /// Raw bytes from the transport I/O thread.
    Bytes(Vec<u8>),
    /// Raw bytes injected by the debug byte entry (V17, AC-31).
    Injection(Vec<u8>),
    /// Transport link state.
    Link(TransportEvent),
    /// Drop any partial frame (debug.reset).
    Reset,
}

/// Messages pushed to every connected frontend / CLI client.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum ServerEvent {
    Frame { dir: &'static str, hex: String, len: usize },
    FrameError { code: u16, message: &'static str, action: &'static str },
    /// v1.2 keeps `name`; v1.3 §1 appends `linkType` (`serial`/`ble`/`mock`) and `linkName` so the
    /// frontend never guesses the link kind (contract §1, "只允许追加字段").
    Link {
        connected: bool,
        name: String,
        link_type: &'static str,
        link_name: String,
    },
    DeviceState { state: DeviceState, label: &'static str },
    /// STATE frame's reason byte + its display label from `config/reason/<model>.json`
    /// (appendix A v1.2 §5.2.1). Unknown codes show `原因码 0xNN` and are not errors.
    StateReason { state: u8, reason: u8, label: String },
    Reset,
    Notice { code: u16, message: &'static str, action: &'static str },
    /// One 50 ms telemetry batch (§5.4). The raw values are kept even when flagged illegal.
    Telemetry { tick_ms: u64, rate_hz: u8, samples: Vec<TelemetrySample> },
    /// Outcome of one single write.
    Transaction {
        param_id: String,
        requested: f64,
        readback: Option<f64>,
        applied: bool,
        code: Option<u16>,
        message: String,
        /// Round-trip time of this write (SET + readback), for the R15 performance panel.
        elapsed_ms: u64,
    },
    /// Outcome of a group download / diff apply (AC-14, AC-26).
    Batch {
        group: Option<String>,
        applied: usize,
        failed: usize,
        partial: bool,
        stopped_at: Option<String>,
        version_bumped: bool,
        pset_version: u32,
        /// Wall-clock time of the whole batch.
        elapsed_ms: u64,
    },
    /// Calibration finished push or the 10 s timeout guard.
    Calib { result: u8, mask: u8, timed_out: bool },

    // -- v1.3 events (contract §3). Payloads are built by the host in one place so the frozen
    // JSON shapes (`ActionView`, latency, estop, profile, telemetry_meta) live together.
    /// `action` — final outcome of any `0x31..0x34`, including an estop the UI did not send.
    Action { #[serde(flatten)] view: serde_json::Value },
    /// `latency` — top-bar three-segment latency + pure PING RTT.
    Latency { #[serde(flatten)] view: serde_json::Value },
    /// `estop` — `source` is `host` (we sent it) or `device` (derived from a STATE push).
    #[serde(rename = "estop")]
    EstopEvent { #[serde(flatten)] view: serde_json::Value },
    /// `profile` — the active profile changed (reconnect reported a different model).
    Profile { #[serde(flatten)] view: serde_json::Value },
    /// `telemetry_meta` — display metadata for the active telemetry channels.
    TelemetryMeta { #[serde(flatten)] view: serde_json::Value },
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub struct Pipeline {
    deframer: Deframer,
    bus: broadcast::Sender<ServerEvent>,
    metrics: Arc<Metrics>,
    client: Arc<Client>,
    host: HostHandle,
}

impl Pipeline {
    pub fn new(
        bus: broadcast::Sender<ServerEvent>,
        metrics: Arc<Metrics>,
        client: Arc<Client>,
        host: HostHandle,
    ) -> Self {
        Self { deframer: Deframer::new(), bus, metrics, client, host }
    }

    pub fn process(&mut self, bytes: &[u8], injected: bool) {
        Metrics::inc(&self.metrics.bytes_rx, bytes.len() as u64);
        if injected {
            Metrics::inc(&self.metrics.injections, 1);
        }
        for result in self.deframer.push(bytes) {
            match result {
                Ok(payload) => {
                    Metrics::inc(&self.metrics.frames_rx, 1);
                    let _ = self.bus.send(ServerEvent::Frame {
                        dir: if injected { "inject" } else { "rx" },
                        hex: hex(&payload),
                        len: payload.len(),
                    });
                    match Frame::decode(&payload) {
                        Ok(frame) => {
                            let disposition = self.client.on_frame(&frame);
                            if disposition == Disposition::Push || frame.kind == FrameKind::DevicePush {
                                self.host.push(frame);
                            }
                        }
                        Err(e) => {
                            Metrics::inc(&self.metrics.frame_errors, 1);
                            tracing::warn!(
                                target: "audit",
                                code = e.code(),
                                "L2 frame rejected: {e}"
                            );
                            let info = e.info();
                            let _ = self.bus.send(ServerEvent::Notice {
                                code: e.code(),
                                message: info.meaning,
                                action: info.action,
                            });
                        }
                    }
                }
                Err(err) => self.report_frame_error(&err),
            }
        }
    }

    pub fn reset(&mut self) {
        self.deframer.reset();
    }

    fn report_frame_error(&self, err: &FrameError) {
        Metrics::inc(&self.metrics.frame_errors, 1);
        if err.code() == errors::FRAME_BAD_CRC {
            Metrics::inc(&self.metrics.crc_errors, 1);
        }
        let info: &'static ErrorDef = err.info();
        log_error(info, "frame dropped, resynchronising at next 0x00");
        let _ = self.bus.send(ServerEvent::FrameError { code: err.code(), message: info.meaning, action: info.action });
    }
}

fn log_error(info: &ErrorDef, context: &str) {
    let app = AppError::new(info.code);
    tracing::warn!(target: "audit", code = app.code, layer = info.layer.label(), context, "{} | 建议: {}", info.meaning, info.action);
}

/// Pipeline actor. Owns the only deframer for the process.
pub async fn run(
    mut rx: UnboundedReceiver<PipelineCmd>,
    mut pipeline: Pipeline,
    bus: broadcast::Sender<ServerEvent>,
    device: Arc<Mutex<DeviceRuntime>>,
    client: Arc<Client>,
    host: HostHandle,
) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            PipelineCmd::Bytes(bytes) => pipeline.process(&bytes, false),
            PipelineCmd::Injection(bytes) => pipeline.process(&bytes, true),
            PipelineCmd::Reset => {
                pipeline.reset();
                let _ = bus.send(ServerEvent::Reset);
            }
            PipelineCmd::Link(event) => {
                let (connected, name, state, link_type) = {
                    let mut rt = device.lock().unwrap();
                    rt.on_link_event(&event);
                    (rt.link_connected, rt.link_name.clone(), rt.sm.state(), rt.link_type)
                };
                match &event {
                    TransportEvent::Connected => tracing::info!(target: "audit", link = %name, "transport connected"),
                    TransportEvent::Disconnected => tracing::warn!(target: "audit", link = %name, "transport disconnected"),
                    TransportEvent::Error(e) => {
                        let info = e.info();
                        let (meaning, action) = e.hint();
                        tracing::error!(target: "audit", code = e.code(), layer = info.layer.label(), "{} | 建议: {} | 详情: {}", meaning, action, e);
                        let _ = bus.send(ServerEvent::Notice { code: e.code(), message: meaning, action });
                    }
                }
                client.set_link(connected);
                host.set_link(connected);
                let _ = bus.send(ServerEvent::Link { connected, link_name: name.clone(), name, link_type });
                let _ = bus.send(ServerEvent::DeviceState { state, label: state.label() });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use framing::encode;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tokio::sync::mpsc;

    fn runtime() -> Arc<Mutex<DeviceRuntime>> {
        Arc::new(Mutex::new(DeviceRuntime::new()))
    }

    fn stubs() -> (Arc<Client>, HostHandle) {
        (Arc::new(Client::new(session::RetryPolicy::default(), false)), crate::host::spawn_for_tests())
    }

    #[tokio::test]
    async fn injection_yields_frames_and_survives_bad_frames() {
        // AC-03 at the byte entry: CRC error + bad COBS + oversized, then a valid frame.
        let metrics = Arc::new(Metrics::default());
        let (bus, mut sub) = broadcast::channel(64);
        let (tx, rx) = mpsc::unbounded_channel();
        let dev = runtime();
        let (client, host) = stubs();
        let task = tokio::spawn(run(
            rx,
            Pipeline::new(bus.clone(), metrics.clone(), client.clone(), host.clone()),
            bus.clone(),
            dev,
            client,
            host,
        ));

        tx.send(PipelineCmd::Injection(vec![0x05, 0x11, 0x22, 0x00])).unwrap();
        let ping = Frame::request(protocol::CMD_PING, 1, Vec::new()).unwrap();
        let ping_hex: String = ping.encode().iter().map(|b| format!("{b:02x}")).collect();
        tx.send(PipelineCmd::Injection(encode(&ping.encode()).unwrap())).unwrap();

        let mut got_frame = false;
        let mut got_error = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !(got_frame && got_error) && tokio::time::Instant::now() < deadline {
            if let Ok(ev) = tokio::time::timeout(Duration::from_millis(200), sub.recv()).await {
                match ev.unwrap() {
                    ServerEvent::Frame { hex, .. } => {
                        assert_eq!(hex, ping_hex);
                        got_frame = true;
                    }
                    ServerEvent::FrameError { code, .. } => {
                        assert_eq!(code, 1002);
                        got_error = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(got_frame && got_error, "frame={got_frame} error={got_error}");
        assert_eq!(metrics.frames_rx.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.frame_errors.load(Ordering::Relaxed), 1);
        drop(tx);
        let _ = task.await;
    }

    #[tokio::test]
    async fn link_events_update_device_state() {
        let metrics = Arc::new(Metrics::default());
        let (bus, mut sub) = broadcast::channel(64);
        let (tx, rx) = mpsc::unbounded_channel();
        let dev = runtime();
        let (client, host) = stubs();
        let task = tokio::spawn(run(
            rx,
            Pipeline::new(bus.clone(), metrics, client.clone(), host.clone()),
            bus.clone(),
            dev.clone(),
            client,
            host,
        ));
        tx.send(PipelineCmd::Link(TransportEvent::Connected)).unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), sub.recv()).await.unwrap().unwrap();
        assert!(matches!(ev, ServerEvent::Link { connected: true, .. }));
        assert!(dev.lock().unwrap().link_connected);
        // Without a handshake the device state stays "disconnected" (chapter 4 definition).
        assert_eq!(dev.lock().unwrap().sm.state(), DeviceState::Disconnected);
        drop(tx);
        let _ = task.await;
    }
}