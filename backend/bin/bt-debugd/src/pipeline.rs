//! Byte pipeline: every byte — from the device or injected through the debug byte entry —
//! goes through one framing deframer and one broadcast bus (AC-03, AC-31).
//!
//! Keeping a single deframer for both sources means injected bytes and real device bytes obey
//! exactly the same resynchronisation rules.

use crate::host::{HostHandle, PushAdmission, TelemetrySample};
use crate::metrics::Metrics;
use crate::session::DeviceRuntime;
use device::DeviceState;
use errors::{AppError, ErrorDef};
use framing::{Deframer, FrameError};
use protocol::{Frame, FrameKind};
use serde::Serialize;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::watch;
use transport::TransportEvent;
use session::{Client, Disposition};

pub const PIPELINE_QUEUE_CAPACITY: usize = 256;
const PIPELINE_BYTE_CAPACITY: u64 = 128 * 1024;

#[derive(Debug)]
pub enum PipelineCmd {
    Bytes { epoch: u64, bytes: PipelineBytes },
    Injection(PipelineBytes),
    Reset,
}

/// Owns the byte-budget reservation until a command is consumed or dropped.
#[derive(Debug)]
pub struct PipelineBytes {
    bytes: Vec<u8>,
    reservation: ByteReservation,
}

impl PipelineBytes {
    pub(crate) fn into_vec(self) -> Vec<u8> {
        let Self { bytes, reservation } = self;
        drop(reservation);
        bytes
    }
}

struct ByteReservation {
    bytes: u64,
    metrics: Arc<Metrics>,
}

impl std::fmt::Debug for ByteReservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_tuple("ByteReservation").field(&self.bytes).finish()
    }
}

impl Drop for ByteReservation {
    fn drop(&mut self) {
        self.metrics.pipeline_queue_bytes.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Latest lifecycle state plus watermarks that survive coalesced disconnect/reconnect updates.
#[derive(Debug, Clone, Default)]
pub struct LinkUpdate {
    pub epoch: u64,
    pub revision: u64,
    pub connected: bool,
    closed: bool,
    loss_revision: u64,
    event: Option<TransportEvent>,
    last_error: Option<(u64, transport::TransportError)>,
}

/// Bounded data ingress and an independent coalescing lifecycle channel.
#[derive(Clone)]
pub struct PipelineSender {
    tx: mpsc::Sender<PipelineCmd>,
    link_tx: watch::Sender<LinkUpdate>,
    link: Arc<Mutex<LinkUpdate>>,
    metrics: Arc<Metrics>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PipelineSendError {
    #[error("字节管线队列已满，请稍后重试")]
    Full,
    #[error("字节管线已关闭")]
    Closed,
    #[error("连接已失效")]
    StaleConnection,
}

impl PipelineSender {
    pub fn new(tx: mpsc::Sender<PipelineCmd>, metrics: Arc<Metrics>) -> Self {
        let initial = LinkUpdate::default();
        let (link_tx, _) = watch::channel(initial.clone());
        Self { tx, link_tx, link: Arc::new(Mutex::new(initial)), metrics }
    }

    pub fn subscribe_links(&self) -> watch::Receiver<LinkUpdate> {
        self.link_tx.subscribe()
    }

    pub fn begin_link(&self) -> u64 {
        let mut link = self.link.lock().unwrap();
        link.revision = link.revision.wrapping_add(1);
        if link.epoch != 0 {
            link.loss_revision = link.revision;
        }
        link.epoch = link.epoch.wrapping_add(1);
        link.connected = false;
        link.closed = false;
        link.event = None;
        self.link_tx.send_replace(link.clone());
        link.epoch
    }

    pub fn report_link(&self, epoch: u64, event: TransportEvent) {
        let mut link = self.link.lock().unwrap();
        if link.epoch != epoch || (link.closed && matches!(event, TransportEvent::Connected)) {
            return;
        }
        self.publish_event(&mut link, event);
    }

    fn publish_event(&self, link: &mut LinkUpdate, event: TransportEvent) {
        link.revision = link.revision.wrapping_add(1);
        link.connected = matches!(event, TransportEvent::Connected);
        if !link.connected {
            link.closed = true;
            link.loss_revision = link.revision;
        }
        if let TransportEvent::Error(error) = &event {
            link.last_error = Some((link.revision, error.clone()));
        }
        link.event = Some(event);
        // Publishing while holding the same lock as mutation preserves update ordering.
        self.link_tx.send_replace(link.clone());
    }

    pub(crate) fn is_epoch_open(&self, epoch: u64) -> bool {
        let link = self.link.lock().unwrap();
        link.epoch == epoch && !link.closed
    }

    pub(crate) fn is_current_update(&self, update: &LinkUpdate) -> bool {
        let link = self.link.lock().unwrap();
        link.epoch == update.epoch && link.revision == update.revision
    }

    pub fn try_send_bytes(&self, epoch: u64, bytes: &[u8]) -> Result<(), PipelineSendError> {
        let mut link = self.link.lock().unwrap();
        if link.epoch != epoch || link.closed {
            return Err(PipelineSendError::StaleConnection);
        }
        let result = self.reserve_bytes(bytes.len() as u64).and_then(|reservation| {
            let bytes = PipelineBytes { bytes: bytes.to_vec(), reservation };
            self.try_send(PipelineCmd::Bytes { epoch, bytes })
        });
        if result == Err(PipelineSendError::Full) {
            Metrics::inc(&self.metrics.pipeline_overflow, 1);
            self.publish_event(&mut link, TransportEvent::Error(transport::TransportError::PortLost(
                "字节管线积压已满，链路已中止".into(),
            )));
        }
        result
    }

    pub fn try_send_injection(&self, bytes: Vec<u8>) -> Result<(), PipelineSendError> {
        let result = self.reserve_bytes(bytes.len() as u64).and_then(|reservation| {
            self.try_send(PipelineCmd::Injection(PipelineBytes { bytes, reservation }))
        });
        self.count_injection(result)
    }

    /// The byte reservation includes payloads waiting for message capacity. An exhausted byte
    /// budget returns BUSY instead of retaining another waiter outside the bounded channel.
    pub async fn send_injection(&self, bytes: Vec<u8>) -> Result<(), PipelineSendError> {
        let reservation = match self.reserve_bytes(bytes.len() as u64) {
            Ok(reservation) => reservation,
            Err(error) => return self.count_injection(Err(error)),
        };
        let command = PipelineCmd::Injection(PipelineBytes { bytes, reservation });
        let result = self.tx.send(command).await.map_err(|_| PipelineSendError::Closed);
        if result.is_ok() {
            self.record_high_water();
        }
        self.count_injection(result)
    }

    pub fn try_reset(&self) -> Result<(), PipelineSendError> {
        self.try_send(PipelineCmd::Reset)
    }

    fn try_send(&self, command: PipelineCmd) -> Result<(), PipelineSendError> {
        self.tx.try_send(command).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => PipelineSendError::Full,
            mpsc::error::TrySendError::Closed(_) => PipelineSendError::Closed,
        })?;
        self.record_high_water();
        Ok(())
    }

    fn count_injection(&self, result: Result<(), PipelineSendError>) -> Result<(), PipelineSendError> {
        match result {
            Ok(()) => Metrics::inc(&self.metrics.injections, 1),
            Err(PipelineSendError::Full) => Metrics::inc(&self.metrics.pipeline_rejected_injections, 1),
            _ => {},
        }
        result
    }

    fn reserve_bytes(&self, bytes: u64) -> Result<ByteReservation, PipelineSendError> {
        let counter = &self.metrics.pipeline_queue_bytes;
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            let total = current.checked_add(bytes).filter(|total| *total <= PIPELINE_BYTE_CAPACITY)
                .ok_or(PipelineSendError::Full)?;
            match counter.compare_exchange_weak(current, total, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Ok(ByteReservation { bytes, metrics: self.metrics.clone() }),
                Err(actual) => current = actual,
            }
        }
    }

    pub fn len(&self) -> usize {
        self.tx.max_capacity() - self.tx.capacity()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.tx.max_capacity()
    }

    fn record_high_water(&self) {
        self.metrics.pipeline_queue_high_water.fetch_max(self.len() as u64, Ordering::Relaxed);
    }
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
    /// A frame completed by physical bytes is still injected if any earlier fragment was.
    partial_injected: bool,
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
        Self { deframer: Deframer::new(), partial_injected: false, bus, metrics, client, host }
    }

    pub fn process(&mut self, bytes: &[u8], injected: bool) {
        let _ = self.process_checked(bytes, injected);
    }

    fn process_checked(&mut self, bytes: &[u8], injected: bool) -> Result<(), transport::TransportError> {
        Metrics::inc(&self.metrics.bytes_rx, bytes.len() as u64);
        // Preserve the single shared deframer's resynchronisation semantics, but track
        // provenance through each COBS delimiter, including mixed injected/physical chunks.
        for part in bytes.split_inclusive(|b| *b == 0) {
            self.partial_injected |= injected;
            for result in self.deframer.push(part) {
                match result {
                    Ok(payload) => {
                        let frame_injected = self.partial_injected;
                        Metrics::inc(&self.metrics.frames_rx, 1);
                        let _ = self.bus.send(ServerEvent::Frame {
                            dir: if frame_injected { "inject" } else { "rx" },
                            hex: hex(&payload),
                            len: payload.len(),
                        });
                        match Frame::decode(&payload) {
                            Ok(frame) => {
                                if !frame_injected {
                                    // Matched replies never visit the actor. Mark ingress before
                                    // routing so lengthy batches cannot look like link loss.
                                    self.host.mark_rx();
                                }
                                let disposition = self.client.on_frame(&frame);
                                if (disposition == Disposition::Push
                                    || frame.kind == FrameKind::DevicePush)
                                    && self.host.push(frame) == PushAdmission::Overloaded
                                {
                                    return Err(transport::TransportError::PortLost(
                                        "会话关键事件队列已满，链路已中止".into(),
                                    ));
                                }
                            }
                            Err(e) => {
                                Metrics::inc(&self.metrics.frame_errors, 1);
                                tracing::warn!(target: "audit", code = e.code(), "L2 frame rejected: {e}");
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
            if part.last() == Some(&0) {
                self.partial_injected = false;
            }
        }
        Ok(())
    }

    pub fn reset(&mut self) {
        self.deframer.reset();
        self.partial_injected = false;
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
    mut rx: mpsc::Receiver<PipelineCmd>,
    mut link_updates: watch::Receiver<LinkUpdate>,
    mut pipeline: Pipeline,
    bus: broadcast::Sender<ServerEvent>,
    device: Arc<Mutex<DeviceRuntime>>,
    client: Arc<Client>,
    host: HostHandle,
) {
    let mut epoch = 0;
    let mut last_loss_revision = 0;
    let mut last_error_revision = 0;
    link_updates.mark_changed();
    loop {
        tokio::select! {
            biased;
            changed = link_updates.changed() => {
                if changed.is_err() { break; }
                let update = link_updates.borrow_and_update().clone();
                if update.epoch != epoch || update.loss_revision != last_loss_revision {
                    pipeline.reset();
                    epoch = update.epoch;
                }
                let had_link_loss = update.loss_revision != last_loss_revision;
                if update.loss_revision != last_loss_revision {
                    last_loss_revision = update.loss_revision;
                    // Preserve cancellation before reconnecting. A terminal event handles the
                    // down transition below so a single physical loss advances safety once.
                    if update.event.is_none() || update.connected {
                        client.set_link(false);
                        let _ = host.set_link(false);
                    }
                }
                if let Some((revision, error)) = &update.last_error {
                    if *revision != last_error_revision {
                        last_error_revision = *revision;
                        report_transport_error(&bus, error);
                    }
                }
                let Some(event) = &update.event else { continue };
                let snapshot = {
                    let mut runtime = device.lock().unwrap();
                    if !runtime.apply_pipeline_update(&update, event) {
                        None
                    } else {
                        Some((runtime.link_connected, runtime.link_name.clone(), runtime.sm.state(), runtime.link_type))
                    }
                };
                let Some((connected, name, state, link_type)) = snapshot else { continue };
                // DeviceRuntime::connect may have replaced the link while this task waited for
                // its mutex. Never publish the old connection as the newly opened connection.
                if link_updates.borrow().revision != update.revision { continue; }
                if connected {
                    client.set_link(true);
                    let _ = host.set_link(true);
                } else if !had_link_loss {
                    client.set_link(false);
                    let _ = host.set_link(false);
                }
                let _ = bus.send(ServerEvent::Link { connected, link_name: name.clone(), name, link_type });
                let _ = bus.send(ServerEvent::DeviceState { state, label: state.label() });
            }
            command = rx.recv() => {
                let Some(command) = command else { break };
                let result = match command {
                    PipelineCmd::Bytes { epoch: bytes_epoch, bytes } => {
                        let bytes = bytes.into_vec();
                        let current = link_updates.borrow().clone();
                        if bytes_epoch != epoch || bytes_epoch != current.epoch || !current.connected {
                            continue;
                        }
                        pipeline.process_checked(&bytes, false)
                    }
                    PipelineCmd::Injection(bytes) => pipeline.process_checked(&bytes.into_vec(), true),
                    PipelineCmd::Reset => {
                        pipeline.reset();
                        let _ = bus.send(ServerEvent::Reset);
                        Ok(())
                    }
                };
                if let Err(error) = result {
                    pipeline.reset();
                    client.set_link(false);
                    let _ = host.set_link(false);
                    let failed = device.lock().unwrap().fail_pipeline(epoch, error.clone());
                    if !failed {
                        report_transport_error(&bus, &error);
                    }
                }
            }
        }
    }
}

fn report_transport_error(bus: &broadcast::Sender<ServerEvent>, error: &transport::TransportError) {
    let info = error.info();
    let (meaning, action) = error.hint();
    tracing::error!(target: "audit", code = error.code(), layer = info.layer.label(), "{} | 建议: {} | 详情: {}", meaning, action, error);
    let _ = bus.send(ServerEvent::Notice { code: error.code(), message: meaning, action });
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

    #[test]
    fn full_transport_queue_closes_the_epoch_and_retains_its_error() {
        let metrics = Arc::new(Metrics::default());
        let (raw_tx, mut rx) = mpsc::channel(1);
        let tx = PipelineSender::new(raw_tx, metrics.clone());
        let updates = tx.subscribe_links();
        let epoch = tx.begin_link();
        tx.report_link(epoch, TransportEvent::Connected);
        tx.try_send_bytes(epoch, b"first").unwrap();
        assert_eq!(tx.try_send_bytes(epoch, b"second"), Err(PipelineSendError::Full));
        assert_eq!(tx.try_send_bytes(epoch, b"later"), Err(PipelineSendError::StaleConnection));
        tx.report_link(epoch, TransportEvent::Disconnected);
        assert!(!updates.borrow().connected);
        assert!(updates.borrow().last_error.is_some());
        assert_eq!(metrics.pipeline_overflow.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), 5);
        drop(rx.try_recv().unwrap());
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn byte_budget_and_receiver_drop_release_all_reserved_memory() {
        let metrics = Arc::new(Metrics::default());
        let (raw_tx, rx) = mpsc::channel(PIPELINE_QUEUE_CAPACITY);
        let tx = PipelineSender::new(raw_tx, metrics.clone());
        tx.try_send_injection(vec![1; PIPELINE_BYTE_CAPACITY as usize]).unwrap();
        assert_eq!(tx.try_send_injection(vec![2]), Err(PipelineSendError::Full));
        assert_eq!(tx.len(), 1);
        assert_eq!(metrics.injections.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.pipeline_rejected_injections.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), PIPELINE_BYTE_CAPACITY);
        drop(rx);
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(tx.try_send_injection(vec![3]), Err(PipelineSendError::Closed));
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn replay_waiter_is_budgeted_and_cancellation_releases_its_bytes() {
        let metrics = Arc::new(Metrics::default());
        let (raw_tx, mut rx) = mpsc::channel(1);
        let tx = PipelineSender::new(raw_tx, metrics.clone());
        tx.try_send_injection(vec![1; 8]).unwrap();
        let mut waiting = Box::pin(tx.send_injection(vec![2; 12]));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), 20);
        drop(waiting);
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), 8);
        drop(rx.recv().await.unwrap());
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn replay_waits_for_channel_space_then_counts_one_admission() {
        let metrics = Arc::new(Metrics::default());
        let (raw_tx, mut rx) = mpsc::channel(1);
        let tx = PipelineSender::new(raw_tx, metrics.clone());
        tx.try_send_injection(vec![1]).unwrap();
        let mut waiting = Box::pin(tx.send_injection(vec![2]));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        drop(rx.recv().await.unwrap());
        waiting.await.unwrap();
        assert_eq!(metrics.injections.load(Ordering::Relaxed), 2);
        drop(rx.recv().await.unwrap());
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn reconnect_keeps_loss_and_error_watermarks_and_rejects_old_callbacks() {
        let metrics = Arc::new(Metrics::default());
        let (raw_tx, _rx) = mpsc::channel(4);
        let tx = PipelineSender::new(raw_tx, metrics);
        let updates = tx.subscribe_links();
        let old = tx.begin_link();
        tx.report_link(old, TransportEvent::Connected);
        tx.report_link(old, TransportEvent::Error(transport::TransportError::PortLost("test".into())));
        tx.report_link(old, TransportEvent::Disconnected);
        let error_revision = updates.borrow().last_error.as_ref().unwrap().0;
        let epoch = tx.begin_link();
        tx.report_link(epoch, TransportEvent::Connected);
        tx.report_link(old, TransportEvent::Disconnected);
        assert_eq!(tx.try_send_bytes(old, b"stale"), Err(PipelineSendError::StaleConnection));
        let update = updates.borrow().clone();
        assert_eq!(update.epoch, epoch);
        assert!(update.connected);
        assert!(update.loss_revision >= error_revision);
        assert_eq!(update.last_error.as_ref().unwrap().0, error_revision);
    }

    #[tokio::test]
    async fn disconnect_resets_partial_injection_and_discards_queued_old_bytes() {
        let metrics = Arc::new(Metrics::default());
        let (raw_tx, rx) = mpsc::channel(PIPELINE_QUEUE_CAPACITY);
        let tx = PipelineSender::new(raw_tx, metrics.clone());
        let updates = tx.subscribe_links();
        let (bus, mut sub) = broadcast::channel(64);
        let dev = runtime();
        let (client, host) = stubs();
        let task = tokio::spawn(run(rx, updates,
            Pipeline::new(bus.clone(), metrics.clone(), client.clone(), host.clone()),
            bus, dev, client, host));
        let frame = Frame::request(protocol::CMD_PING, 1, vec![9, 8, 7]).unwrap();
        let wire = encode(&frame.encode()).unwrap();
        tx.try_send_injection(wire[..3].to_vec()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while metrics.bytes_rx.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();

        let old = tx.begin_link();
        tx.report_link(old, TransportEvent::Connected);
        tx.try_send_bytes(old, &wire[3..]).unwrap();
        tx.report_link(old, TransportEvent::Error(transport::TransportError::PortLost("test".into())));
        tx.report_link(old, TransportEvent::Disconnected);
        let epoch = tx.begin_link();
        tx.report_link(epoch, TransportEvent::Connected);
        tx.try_send_bytes(epoch, &wire).unwrap();

        let mut error_seen = false;
        let dir = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match sub.recv().await.unwrap() {
                    ServerEvent::Notice { code: errors::PORT_LOST, .. } => error_seen = true,
                    ServerEvent::Frame { dir, .. } => break dir,
                    _ => {},
                }
            }
        }).await.unwrap();
        assert_eq!(dir, "rx");
        assert!(error_seen);
        assert_eq!(metrics.frames_rx.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.frame_errors.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.pipeline_queue_bytes.load(Ordering::Relaxed), 0);
        drop(tx);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn injection_yields_frames_and_survives_bad_frames() {
        // AC-03 at the byte entry: CRC error + bad COBS + oversized, then a valid frame.
        let metrics = Arc::new(Metrics::default());
        let (bus, mut sub) = broadcast::channel(64);
        let (raw_tx, rx) = mpsc::channel(PIPELINE_QUEUE_CAPACITY);
        let tx = PipelineSender::new(raw_tx, metrics.clone());
        let updates = tx.subscribe_links();
        let dev = runtime();
        let (client, host) = stubs();
        let task = tokio::spawn(run(
            rx,
            updates,
            Pipeline::new(bus.clone(), metrics.clone(), client.clone(), host.clone()),
            bus.clone(),
            dev,
            client,
            host,
        ));

        tx.try_send_injection(vec![0x05, 0x11, 0x22, 0x00]).unwrap();
        let ping = Frame::request(protocol::CMD_PING, 1, Vec::new()).unwrap();
        let ping_hex: String = ping.encode().iter().map(|b| format!("{b:02x}")).collect();
        tx.try_send_injection(encode(&ping.encode()).unwrap()).unwrap();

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
        let (raw_tx, rx) = mpsc::channel(PIPELINE_QUEUE_CAPACITY);
        let tx = PipelineSender::new(raw_tx, metrics.clone());
        let updates = tx.subscribe_links();
        let dev = runtime();
        let (client, host) = stubs();
        let task = tokio::spawn(run(
            rx,
            updates,
            Pipeline::new(bus.clone(), metrics, client.clone(), host.clone()),
            bus.clone(),
            dev.clone(),
            client,
            host,
        ));
        let epoch = tx.begin_link();
        tx.report_link(epoch, TransportEvent::Connected);
        let ev = tokio::time::timeout(Duration::from_secs(1), sub.recv()).await.unwrap().unwrap();
        assert!(matches!(ev, ServerEvent::Link { connected: true, .. }));
        assert!(dev.lock().unwrap().link_connected);
        // Without a handshake the device state stays "disconnected" (chapter 4 definition).
        assert_eq!(dev.lock().unwrap().sm.state(), DeviceState::Disconnected);
        drop(tx);
        let _ = task.await;
    }
}
