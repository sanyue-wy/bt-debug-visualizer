//! Host service (phase 3): owns the [`Session`] orchestration, the local parameter sets and the
//! WebSocket-facing command API. The byte pipeline hands decoded device pushes to this actor;
//! WS handlers send commands and await typed JSON replies.
//!
//! Everything here is model-agnostic: the parameter table, gate and business overlay come from
//! configuration, never from code (AC-04, AC-38).

use crate::configmap::{Maps, TELEMETRY_CH_MOTOR};
use crate::metrics::Metrics;
use crate::pipeline::ServerEvent;
use crate::session::DeviceRuntime;
use crate::settings::Performance;
use device::DeviceState;
use gate::Gate;
use pdef::ModelTable;
use protocol::{Frame, CMD_CALIB_DONE, CMD_ESTOP, CMD_HEARTBEAT, CMD_STATE, CMD_TELEMETRY};
use pdef::ActiveProfile;
use serde::Serialize;
use serde_json::{json, Value as Json};
use session::{
    ActionOutcome, BatchOutcome, CalibReply, Client, DiffEntry, DiffKind, MotionTuner, OpsError, ParamSet,
    ReadOutcome, ServoOutcome, Session, TuneCommand, TuneConfirm, TunePhase, WriteOutcome,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::{interval_at, MissedTickBehavior};

const HOST_COMMAND_QUEUE_CAPACITY: usize = 64;
const HOST_URGENT_QUEUE_CAPACITY: usize = 16;
const HOST_PUSH_QUEUE_CAPACITY: usize = 256;
const HOST_CRITICAL_PUSH_QUEUE_CAPACITY: usize = 64;
const TELEMETRY_BATCH_CAPACITY: usize = 4096;

/// One sample inside a telemetry batch. `illegal` is the upstream 2001 marker; the raw value is
/// always kept (V1, AC-01).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySample {
    pub id: String,
    pub value: f64,
    pub illegal: bool,
}

/// Reply type for every host command: a JSON value or a six-layer error.
pub type HostResult = Result<Json, OpsError>;

enum HostCmd {
    Hello(oneshot::Sender<HostResult>),
    Status(oneshot::Sender<HostResult>),
    ReadAll(oneshot::Sender<HostResult>),
    ReadParam(String, oneshot::Sender<HostResult>),
    Write { id: String, value: f64, reply: oneshot::Sender<HostResult> },
    WriteGroup { group: String, values: BTreeMap<String, f64>, reply: oneshot::Sender<HostResult> },
    WriteServos { angles: Vec<(u8, f64)>, reply: oneshot::Sender<HostResult> },
    Diff(oneshot::Sender<HostResult>),
    AdoptDevice { ids: Vec<String>, reply: oneshot::Sender<HostResult> },
    CreateSet { name: String, reply: oneshot::Sender<HostResult> },
    RenameSet { name: String, reply: oneshot::Sender<HostResult> },
    ResetLocal(oneshot::Sender<HostResult>),
    ReconcileVersion(oneshot::Sender<HostResult>),
    SetReportRate { hz: u8, reply: oneshot::Sender<HostResult> },
    ZeroCalib { mask: u8, reply: oneshot::Sender<HostResult> },
    SaveFlash(oneshot::Sender<HostResult>),
    Push(Frame),
    LinkUp(bool),

    // -- v1.3 actions (contract §2). Every one of them runs on this actor thread, so a motion
    // command can never overlap another device request, and the capability gate at the single
    // send point (`Session::supports`) is consulted in exactly one place.
    Estop { source: &'static str, reply: oneshot::Sender<HostResult> },
    MotorCtrl { motor_id: u8, mode: u8, target: f32, timeout_ms: u16, reply: oneshot::Sender<HostResult> },
    ServoCtrl { servo_id: u8, angle_deg: f32, duration_ms: u16, reply: oneshot::Sender<HostResult> },
    ChassisMove { mode: u8, value: f32, speed: f32, timeout_ms: u16, reply: oneshot::Sender<HostResult> },
    SubscribeTelemetry { channels: Vec<u8>, report_hz: Option<u8>, reply: oneshot::Sender<HostResult> },
    ProfileGet(oneshot::Sender<HostResult>),
    Autotune { op: AutotuneOp, reply: oneshot::Sender<HostResult> },
}

/// The four `autotune.*` requests (contract §2).
pub enum AutotuneOp {
    Start { actuator: String, motor_id: Option<u8>, confirm: TuneConfirm },
    Status,
    Cancel,
    Commit { save_to_flash: bool },
}

/// One live auto-tune run. The tuner is a pure state machine (Wave 1 lock): the actor feeds it
/// telemetry and action results, then executes the [`TuneCommand`]s it hands back.
struct AutoRun {
    run_id: u32,
    /// Raw telemetry frames forwarded to the tuner so far (diagnostic log, first few only).
    samples_seen: u32,
    tuner: MotionTuner,
    /// Commands produced by the last input, drained by [`Actor::pump_autotune`]. The rollback
    /// baseline lives inside the tuner (`set_baseline`), so this struct only carries the queue.
    pending: Vec<TuneCommand>,
}

/// Serializes stop ingress, command enqueue and the last send-time cancellation check.
/// An in-flight transport write cannot be recalled; neither can bytes already on the wire.
/// A request already awaiting a reply finishes its current attempt before the actor serves the
/// urgent lane (bounded by that attempt's configured timeout, not the entire batch/retry budget).
#[derive(Default)]
struct Safety {
    state: Mutex<SafetyState>,
}

#[derive(Default)]
struct SafetyState {
    generation: u64,
    pending_stops: u64,
    generation_before_pending_stops: Option<u64>,
    pending_safety_pushes: u64,
    latest_safety_push: Option<SafetyPush>,
    pending_link_down: Option<(u64, u64)>,
}

struct SafetyPush {
    generation: u64,
    frame: Frame,
}

impl Safety {
    fn generation(&self) -> u64 {
        self.state.lock().unwrap().generation
    }

    fn complete_stops_count(&self, count: u64) {
        let mut state = self.state.lock().unwrap();
        Self::complete_stops(&mut state, count);
    }

    fn begin_stop(state: &mut SafetyState) -> u64 {
        if state.pending_stops == 0 {
            state.generation_before_pending_stops = Some(state.generation);
        }
        state.generation = state.generation.wrapping_add(1);
        state.pending_stops = state.pending_stops.saturating_add(1);
        state.generation
    }

    fn complete_stops(state: &mut SafetyState, count: u64) {
        state.pending_stops = state.pending_stops.saturating_sub(count);
        if state.pending_stops == 0 {
            state.generation_before_pending_stops = None;
        }
    }

    fn take_control(&self) -> Option<Queued> {
        let mut state = self.state.lock().unwrap();
        // Apply the retained fault and link-loss reports in ingress order. A later link loss
        // must finish in Disconnected after publishing an earlier fault's reason.
        let link_down_first = match (&state.latest_safety_push, state.pending_link_down) {
            (Some(push), Some((generation, _))) => {
                generation.wrapping_sub(push.generation) > u64::MAX / 2
            }
            (None, _) => true,
            _ => false,
        };
        if link_down_first {
            if let Some((generation, count)) = state.pending_link_down.take() {
                return Some(Queued { generation, cmd: HostCmd::LinkUp(false), stop_count: count });
            }
        }
        let push = state.latest_safety_push.take()?;
        let count = std::mem::take(&mut state.pending_safety_pushes);
        Some(Queued { generation: push.generation, cmd: HostCmd::Push(push.frame), stop_count: count })
    }

    fn control_queue_len(&self) -> usize {
        let state = self.state.lock().unwrap();
        usize::from(state.latest_safety_push.is_some()) + usize::from(state.pending_link_down.is_some())
    }
}

struct Queued {
    generation: u64,
    cmd: HostCmd,
    stop_count: u64,
}

enum ActorWake {
    SafetySignal(Result<(), watch::error::RecvError>),
    Urgent(Queued),
    Normal(Queued),
    Push(Queued),
    FlushTelemetry,
    Tick,
}

impl HostCmd {
    fn is_state_report(&self) -> bool {
        matches!(self, Self::Push(frame) if matches!(frame.cmd, CMD_STATE | CMD_HEARTBEAT))
    }

    fn is_push(&self) -> bool {
        matches!(self, Self::Push(_))
    }

    /// Conservative: any queued write can be a trigger/reset in a model's parameter table.
    fn invalidated_by_stop(&self) -> bool {
        matches!(self,
            Self::Write { .. } | Self::WriteGroup { .. } | Self::WriteServos { .. }
            | Self::ZeroCalib { .. } | Self::SaveFlash(_) | Self::ReconcileVersion(_)
            | Self::MotorCtrl { .. } | Self::ServoCtrl { .. } | Self::ChassisMove { .. }
            | Self::SetReportRate { .. } | Self::SubscribeTelemetry { .. }
            | Self::Autotune { op: AutotuneOp::Start { .. } | AutotuneOp::Commit { .. } | AutotuneOp::Cancel, .. })
    }

    fn reject_stale(self) {
        let reply = match self {
            Self::Write { reply, .. } | Self::WriteGroup { reply, .. }
            | Self::WriteServos { reply, .. } | Self::ZeroCalib { reply, .. }
            | Self::MotorCtrl { reply, .. } | Self::ServoCtrl { reply, .. }
            | Self::ChassisMove { reply, .. } | Self::Autotune { reply, .. }
            | Self::SetReportRate { reply, .. } | Self::SubscribeTelemetry { reply, .. }
            | Self::SaveFlash(reply) | Self::ReconcileVersion(reply) => reply,
            _ => unreachable!("only invalidated commands have a rejection reply"),
        };
        let _ = reply.send(Err(OpsError::new(errors::DEVICE_BUSY, "安全停止：排队中的旧下发指令已丢弃")));
    }
}

/// Cloneable handle used by the server, pipeline and watchdog.
#[derive(Clone)]
pub struct HostHandle {
    tx: mpsc::Sender<Queued>,
    urgent: mpsc::Sender<Queued>,
    push_tx: mpsc::Sender<Queued>,
    critical_push_tx: mpsc::Sender<Queued>,
    safety_signal: watch::Sender<u64>,
    safety: Arc<Safety>,
    push_dropped: Arc<AtomicU64>,
    safety_push_coalesced: Arc<AtomicU64>,
    last_rx_ms: Arc<AtomicU64>,
    link_up: Arc<std::sync::atomic::AtomicBool>,
    info: Arc<HostInfo>,
}

/// Admission result for a decoded device push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushAdmission {
    Queued,
    SafetyStopQueued,
    Dropped,
    /// A critical state/calibration event could not be admitted. The caller must fail the link.
    Overloaded,
    Closed,
}

/// Immutable bits shared with the server (table, paths, performance).
pub struct HostInfo {
    pub table: ModelTable,
    pub model: String,
    pub business: Vec<String>,
    pub config_dir: PathBuf,
    pub perf: Arc<RwLock<Performance>>,
    /// Sealed reason / telemetry display tables (R14), also sent in the WS `hello` event.
    pub maps: Arc<Maps>,
}

impl HostHandle {
    fn command_generation(&self, safety: &SafetyState) -> u64 {
        safety.generation_before_pending_stops.unwrap_or(safety.generation)
    }

    fn enqueue(&self, cmd: HostCmd) -> Result<(), OpsError> {
        let stop = matches!(cmd, HostCmd::Estop { .. });
        let mut safety = self.safety.state.lock().unwrap();
        // Commands enqueued while a stop is awaiting actor service belong to the prior epoch:
        // they must not be rebased and sent immediately after the stop completes.
        let generation = if stop {
            safety.generation.wrapping_add(1)
        } else {
            self.command_generation(&safety)
        };
        let queue = if stop { &self.urgent } else { &self.tx };
        match queue.try_send(Queued { generation, cmd, stop_count: u64::from(stop) }) {
            Ok(()) => {
                if stop {
                    let admitted_generation = Safety::begin_stop(&mut safety);
                    debug_assert_eq!(admitted_generation, generation);
                }
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => Err(OpsError::new(
                errors::DEVICE_BUSY,
                if stop { "安全停止队列已满，请稍后重试" } else { "会话请求队列已满，请稍后重试" },
            )),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(OpsError::new(errors::NOT_CONNECTED, "会话服务已停止"))
            }
        }
    }

    async fn ask(&self, make: impl FnOnce(oneshot::Sender<HostResult>) -> HostCmd) -> HostResult {
        let (tx, rx) = oneshot::channel();
        self.enqueue(make(tx))?;
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(OpsError::new(errors::NOT_CONNECTED, "会话服务已停止")),
        }
    }

    pub async fn hello(&self) -> HostResult {
        self.ask(HostCmd::Hello).await
    }

    pub async fn status(&self) -> HostResult {
        self.ask(HostCmd::Status).await
    }

    pub async fn read_all(&self) -> HostResult {
        self.ask(HostCmd::ReadAll).await
    }

    pub async fn read_param(&self, id: String) -> HostResult {
        self.ask(move |reply| HostCmd::ReadParam(id, reply)).await
    }

    pub async fn write(&self, id: String, value: f64) -> HostResult {
        self.ask(move |reply| HostCmd::Write { id, value, reply }).await
    }

    pub async fn write_group(&self, group: String, values: BTreeMap<String, f64>) -> HostResult {
        self.ask(move |reply| HostCmd::WriteGroup { group, values, reply }).await
    }

    pub async fn write_servos(&self, angles: Vec<(u8, f64)>) -> HostResult {
        self.ask(move |reply| HostCmd::WriteServos { angles, reply }).await
    }

    pub async fn diff(&self) -> HostResult {
        self.ask(HostCmd::Diff).await
    }

    pub async fn adopt_device(&self, ids: Vec<String>) -> HostResult {
        self.ask(move |reply| HostCmd::AdoptDevice { ids, reply }).await
    }

    pub async fn create_set(&self, name: String) -> HostResult {
        self.ask(move |reply| HostCmd::CreateSet { name, reply }).await
    }

    pub async fn rename_set(&self, name: String) -> HostResult {
        self.ask(move |reply| HostCmd::RenameSet { name, reply }).await
    }

    pub async fn reset_local(&self) -> HostResult {
        self.ask(HostCmd::ResetLocal).await
    }

    pub async fn reconcile_version(&self) -> HostResult {
        self.ask(HostCmd::ReconcileVersion).await
    }

    pub async fn set_report_rate(&self, hz: u8) -> HostResult {
        self.ask(move |reply| HostCmd::SetReportRate { hz, reply }).await
    }

    pub async fn zero_calib(&self, mask: u8) -> HostResult {
        self.ask(move |reply| HostCmd::ZeroCalib { mask, reply }).await
    }

    pub async fn save_flash(&self) -> HostResult {
        self.ask(HostCmd::SaveFlash).await
    }

    pub fn push(&self, frame: Frame) -> PushAdmission {
        if is_safety_stop(&frame) {
            if self.safety_signal.is_closed() {
                return PushAdmission::Closed;
            }
            let mut safety = self.safety.state.lock().unwrap();
            let previous = safety.latest_safety_push.take();
            let generation = Safety::begin_stop(&mut safety);
            let frame = if let Some(mut pending) = previous {
                self.safety_push_coalesced.fetch_add(1, Ordering::Relaxed);
                pending.generation = generation;
                // A heartbeat carries fault state but no reason. Preserve a queued STATE report
                // so the actor can still publish the device's latched-stop reason to clients.
                if pending.frame.cmd == CMD_STATE && frame.cmd == CMD_HEARTBEAT {
                    pending.frame
                } else {
                    frame
                }
            } else {
                frame
            };
            safety.pending_safety_pushes = safety.pending_safety_pushes.saturating_add(1);
            safety.latest_safety_push = Some(SafetyPush { generation, frame });
            // The one-slot state is authoritative. The signal only wakes the actor.
            let _ = self.safety_signal.send(generation);
            return PushAdmission::SafetyStopQueued;
        }

        let safety = self.safety.state.lock().unwrap();
        let generation = self.command_generation(&safety);
        let telemetry = frame.cmd == CMD_TELEMETRY;
        let queue = if telemetry { &self.push_tx } else { &self.critical_push_tx };
        match queue.try_send(Queued { generation, cmd: HostCmd::Push(frame), stop_count: 0 }) {
            Ok(()) => PushAdmission::Queued,
            Err(mpsc::error::TrySendError::Full(_)) if telemetry => {
                self.push_dropped.fetch_add(1, Ordering::Relaxed);
                PushAdmission::Dropped
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                drop(safety);
                self.push_dropped.fetch_add(1, Ordering::Relaxed);
                let _ = self.set_link(false);
                PushAdmission::Overloaded
            }
            Err(mpsc::error::TrySendError::Closed(_)) => PushAdmission::Closed,
        }
    }

    // -- v1.3 actions (contract §2) ---------------------------------------------------------

    /// `estop` is idempotent and always answers `ok` once the frame went out; `source` records
    /// whether the operator or a safety path asked for it (`host` / `device` / `watchdog`).
    pub async fn estop(&self, source: &'static str) -> HostResult {
        self.ask(move |reply| HostCmd::Estop { source, reply }).await
    }

    pub async fn motor_ctrl(&self, motor_id: u8, mode: u8, target: f32, timeout_ms: u16) -> HostResult {
        self.ask(move |reply| HostCmd::MotorCtrl { motor_id, mode, target, timeout_ms, reply }).await
    }

    pub async fn servo_ctrl(&self, servo_id: u8, angle_deg: f32, duration_ms: u16) -> HostResult {
        self.ask(move |reply| HostCmd::ServoCtrl { servo_id, angle_deg, duration_ms, reply }).await
    }

    pub async fn chassis_move(&self, mode: u8, value: f32, speed: f32, timeout_ms: u16) -> HostResult {
        self.ask(move |reply| HostCmd::ChassisMove { mode, value, speed, timeout_ms, reply }).await
    }

    pub async fn subscribe_telemetry(&self, channels: Vec<u8>, report_hz: Option<u8>) -> HostResult {
        self.ask(move |reply| HostCmd::SubscribeTelemetry { channels, report_hz, reply }).await
    }

    pub async fn profile_get(&self) -> HostResult {
        self.ask(HostCmd::ProfileGet).await
    }

    pub async fn autotune(&self, op: AutotuneOp) -> HostResult {
        self.ask(move |reply| HostCmd::Autotune { op, reply }).await
    }

    pub fn set_link(&self, up: bool) -> Result<(), OpsError> {
        if up {
            self.link_up.store(true, Ordering::Relaxed);
            Ok(())
        } else {
            self.link_up.store(false, Ordering::Relaxed);
            if self.safety_signal.is_closed() {
                return Err(OpsError::new(errors::NOT_CONNECTED, "会话服务已停止"));
            }
            let mut safety = self.safety.state.lock().unwrap();
            if safety.pending_link_down.is_some() {
                return Ok(());
            }
            let generation = Safety::begin_stop(&mut safety);
            safety.pending_link_down = Some((generation, 1));
            let _ = self.safety_signal.send(generation);
            Ok(())
        }
    }

    /// Called only for valid, physical frames, before matching replies or queuing pushes.
    pub(crate) fn mark_rx(&self) {
        self.last_rx_ms.store(now_ms(), Ordering::Relaxed);
    }

    pub fn last_rx_age(&self) -> Duration {
        let now = now_ms();
        let last = self.last_rx_ms.load(Ordering::Relaxed);
        Duration::from_millis(now.saturating_sub(last))
    }

    pub fn link_up(&self) -> bool {
        self.link_up.load(Ordering::Relaxed)
    }

    pub fn info(&self) -> Arc<HostInfo> {
        self.info.clone()
    }

    pub fn normal_queue_len(&self) -> usize {
        self.tx.max_capacity() - self.tx.capacity()
    }

    pub fn normal_queue_capacity(&self) -> usize {
        self.tx.max_capacity()
    }

    pub fn urgent_queue_len(&self) -> usize {
        self.urgent.max_capacity() - self.urgent.capacity() + self.safety.control_queue_len()
    }

    pub fn urgent_queue_capacity(&self) -> usize {
        self.urgent.max_capacity() + 2
    }

    pub fn push_queue_len(&self) -> usize {
        self.push_tx.max_capacity() - self.push_tx.capacity()
            + self.critical_push_tx.max_capacity() - self.critical_push_tx.capacity()
    }

    pub fn push_queue_capacity(&self) -> usize {
        self.push_tx.max_capacity() + self.critical_push_tx.max_capacity()
    }

    pub fn push_dropped(&self) -> u64 {
        self.push_dropped.load(Ordering::Relaxed)
    }

    /// Number of device-stop frames coalesced into the one-slot safety lane.
    pub fn safety_push_coalesced(&self) -> u64 {
        self.safety_push_coalesced.load(Ordering::Relaxed)
    }
}

struct Actor {
    device: Arc<Mutex<DeviceRuntime>>,
    bus: broadcast::Sender<ServerEvent>,
    metrics: Arc<Metrics>,
    session: Session,
    table: ModelTable,
    config_dir: PathBuf,
    model: String,
    business: Vec<String>,
    pset_dir: Option<PathBuf>,
    safety: Arc<Safety>,
    /// Fixed for the entire current operation, including newly-created batch/tuner senders.
    generation: u64,
    telemetry: Vec<TelemetrySample>,
    telemetry_tick: u64,
    /// Last raw device timestamp + completed 2^32 wraps (u32 wraps every ~49.7 days).
    telemetry_last_raw: u32,
    telemetry_wrap: u64,
    last_state: DeviceState,
    calib_deadline: Option<(Instant, u8)>,
    maps: Arc<Maps>,
    /// The profile currently in force, shared with the server so `profile.get` and the `hello`
    /// payload never disagree with the limits the session is actually applying.
    profile: Arc<RwLock<Arc<ActiveProfile>>>,
    /// The live auto-tune run, if any (one at a time — contract §2 `runId`).
    autotune: Option<AutoRun>,
    /// Monotonic `runId` source.
    autotune_seq: u32,
}

/// A write half: raw L2 bytes in, transport error out. Boxed so the type stays readable — the
/// tuple of two opaque closure types tripped `type_complexity` at every call site.
type WireSender = Box<dyn FnMut(&[u8]) -> Result<(), String> + Send>;

impl Actor {
    /// The two independent write halves one request pair needs (one for the frame, one for the
    /// read-back).
    fn senders(&self) -> (WireSender, WireSender) {
        (self.wire_sender(false), self.wire_sender(false))
    }

    fn wire_sender(&self, estop: bool) -> WireSender {
        let dev = self.device.clone();
        let metrics = self.metrics.clone();
        let safety = self.safety.clone();
        let generation = self.generation;
        Box::new(move |w| {
            // Keep the check and write atomic with stop ingress. This also bars retries,
            // readbacks, version/Flash writes and the next servo in an existing operation.
            let current = safety.state.lock().unwrap();
            if current.generation != generation {
                return Err("安全停止：旧操作已取消，不再下发或重试".into());
            }
            tracing::debug!(target: "wire", dir = "tx", estop, hex = %hex(w), len = w.len(), "frame");
            let mut rt = dev.lock().unwrap();
            let result = if estop { rt.write_estop(w) } else { rt.write(w) }.map_err(|e| e.to_string());
            if result.is_ok() {
                Metrics::inc(&metrics.bytes_tx, w.len() as u64);
            }
            result
        })
    }

    fn cancelled(&self) -> bool {
        self.safety.generation() != self.generation
    }

    fn discard_autotune(&mut self) {
        // MotionTuner::cancel emits baseline rollback writes. Safety cancellation must NOT.
        if let Some(run) = self.autotune.take() {
            tracing::warn!(target: "audit", run_id = run.run_id, "autotune discarded by safety stop; no rollback");
        }
        self.calib_deadline = None;
        self.session.keepalive.set_motion(false);
    }

    fn emit(&self, event: ServerEvent) {
        let _ = self.bus.send(event);
    }

    /// The `0x31` write path (contract §4 rule 3): highest priority at the transport, so an estop
    /// never waits behind queued motion frames.
    fn estop_sender(&self) -> WireSender {
        self.wire_sender(true)
    }

    /// Publish the profile for the model the device just reported.
    ///
    /// `ActiveProfile::load_for` is the single fallback decision (missing / unsealed / tampered /
    /// unsafe model name ⇒ `generic_v1_2`): the host never guesses a motion range, and the
    /// session — which reads `action_timeout_ms` and the limits from this value — never disagrees
    /// with what `profile.get` reports.
    fn adopt_profile(&mut self, device_model: &str) -> (Arc<ActiveProfile>, Option<String>) {
        let (profile, fallback) = ActiveProfile::load_for(&self.config_dir, device_model);
        let warning = fallback.as_ref().map(|e| e.to_string());
        match &warning {
            Some(reason) => tracing::warn!(
                target: "audit",
                model = %device_model,
                "profile not usable; falling back to generic_v1_2: {reason}"
            ),
            None => tracing::info!(target: "audit", model = %device_model, "profile loaded"),
        }
        let profile = Arc::new(profile);
        self.session.profile = (*profile).clone();
        if let Ok(mut slot) = self.profile.write() {
            *slot = profile.clone();
        }
        (profile, warning)
    }

    /// Audit, broadcast and render one `0x31..0x34` outcome (contract §2/§3).
    ///
    /// ESTOP is the one special case: the contract promises `ok: true` as soon as the frame went
    /// out (the UI must show "已发送", never a red failure for a stop that may well have landed),
    /// so the session's `unconfirmed` outcome is rendered as success here — at the WS layer, where
    /// the promise is made — while `unconfirmed` still travels in the payload.
    fn finish_action(
        &mut self,
        source: &'static str,
        cmd: u8,
        result: Result<ActionOutcome, OpsError>,
    ) -> HostResult {
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(e) => {
                tracing::warn!(target: "audit", cmd = format_args!("0x{cmd:02X}"), code = e.code, "action refused: {}", e.message);
                return Err(e);
            }
        };
        tracing::info!(
            target: "audit",
            cmd = format_args!("0x{cmd:02X}"),
            seq = outcome.seq,
            result = outcome.result,
            attempts = outcome.attempts,
            unconfirmed = outcome.unconfirmed,
            "action outcome"
        );
        let mut view = crate::v13::action_view(&outcome);
        if cmd == CMD_ESTOP {
            // Contract §2 promises `ok: true` for a stop that *went out*, acknowledged or not —
            // the UI reads "已发送" and `unconfirmed` carries the doubt. This promotes the sent
            // state, it does not blanket-override: a transport failure returned `Err` above, and
            // a future third outcome stays `ok: false`.
            if let Some(obj) = view.as_object_mut() {
                obj.insert("ok".into(), json!(outcome.ok || outcome.unconfirmed));
                obj.insert("source".into(), json!(source));
            }
        }
        self.emit(ServerEvent::Action { view: view.clone() });
        self.emit(ServerEvent::Latency {
            view: json!({
                "cmd": outcome.cmd,
                "pingRttMs": outcome.latency.ping_rtt_ms,
                "sentToAckMs": outcome.latency.sent_to_ack_ms,
                "ackToMotionMs": outcome.latency.ack_to_motion_ms,
                "sentToMotionMs": outcome.latency.sent_to_motion_ms,
            }),
        });
        if cmd == CMD_ESTOP {
            let reason = protocol::REASON_HOST_ESTOP;
            let label = self.maps.reasons.label(reason);
            self.emit(ServerEvent::EstopEvent { view: crate::v13::estop_view("host", reason, &label) });
        }
        Ok(view)
    }

    /// Values the tuner must be able to restore (`MotionTuner::set_baseline`): the RAM value of
    /// every loop constant named by the profile. A missing value is simply left out — the tuner's
    /// contract is that it never invents a number (T3).
    fn tune_baseline(&self) -> Vec<(String, f32)> {
        let autotune = &self.session.profile.autotune;
        let mut out = Vec::new();
        for triple in [&autotune.speed_loop, &autotune.position_loop] {
            for id in [&triple.kp, &triple.ki, &triple.kd] {
                if id.is_empty() {
                    continue;
                }
                if let Some(value) = self.session.values.get(id) {
                    out.push((id.clone(), *value as f32));
                }
            }
        }
        out
    }

    /// Execute one command the tuner asked for; `true` means the device accepted it.
    async fn exec_tune_command(&mut self, cmd: &TuneCommand) -> bool {
        match cmd {
            TuneCommand::MotorCtrl { motor_id, mode, target, timeout_ms } => {
                let (mut s1, _s2) = self.senders();
                matches!(
                    self.session.motor_ctrl(*motor_id, *mode, *target, *timeout_ms, &mut s1).await,
                    Ok(outcome) if outcome.ok
                )
            }
            TuneCommand::WriteParam { id, value } => {
                let (mut s1, mut s2) = self.senders();
                self.session.write_param(id, *value as f64, &mut s1, &mut s2).await.is_ok()
            }
            TuneCommand::ReadParam { id } => {
                let (mut s1, _s2) = self.senders();
                self.session.read_param(id, &mut s1).await.is_ok()
            }
            TuneCommand::Estop { .. } => {
                let mut es = self.estop_sender();
                self.session.estop(&mut es).await.is_ok()
            }
        }
    }

    /// Drain the tuner's queue: execute each command, feed the outcome back, repeat until the
    /// tuner stops asking for anything (it may chain, e.g. write → read back → next step).
    async fn pump_autotune(&mut self) {
        loop {
            if self.cancelled() {
                self.discard_autotune();
                return;
            }
            let Some(run) = self.autotune.as_mut() else { return };
            if run.pending.is_empty() {
                return;
            }
            let commands = std::mem::take(&mut run.pending);
            for cmd in commands {
                let accepted = self.exec_tune_command(&cmd).await;
                if self.cancelled() {
                    self.discard_autotune();
                    return;
                }
                if let Some(run) = self.autotune.as_mut() {
                    let more = run.tuner.on_result(&cmd, accepted);
                    run.pending.extend(more);
                }
            }
        }
    }

    /// `autotune.start` / `status` / `cancel` / `commit` (contract §2).
    async fn handle_autotune(&mut self, op: AutotuneOp) -> HostResult {
        match op {
            AutotuneOp::Start { actuator, motor_id, confirm } => {
                if self.autotune.is_some() {
                    return Err(OpsError::new(errors::ILLEGAL_VALUE, "已有一次整定在进行中，请先取消或提交"));
                }
                let profile = self.session.profile.clone();
                let expected = match profile.autotune.actuator {
                    pdef::AutotuneActuator::Chassis => "chassis",
                    pdef::AutotuneActuator::Lift => "lift",
                };
                if actuator != expected {
                    return Err(OpsError::new(
                        errors::ILLEGAL_VALUE,
                        format!("本机型整定对象为 {expected}，不接受 {actuator}"),
                    ));
                }
                let _ = motor_id; // the profile owns the motor id; the request may only confirm it
                let mut tuner = MotionTuner::new(&profile, confirm)?;
                tuner.set_baseline(&self.tune_baseline());
                self.autotune_seq = self.autotune_seq.wrapping_add(1);
                tracing::info!(
                    target: "audit",
                    run_id = self.autotune_seq,
                    actuator = %actuator,
                    wheels_off_ground = confirm.wheels_off_ground,
                    homed = confirm.homed,
                    start_mid_travel = confirm.start_mid_travel,
                    "autotune started"
                );
                self.autotune = Some(AutoRun { run_id: self.autotune_seq, samples_seen: 0, tuner, pending: Vec::new() });
                Ok(json!({ "runId": self.autotune_seq, "actuator": actuator }))
            }
            AutotuneOp::Status => {
                let Some(run) = self.autotune.as_ref() else {
                    return Err(OpsError::new(errors::ILLEGAL_VALUE, "当前没有整定任务"));
                };
                Ok(crate::v13::autotune_status_view(run.run_id, &run.tuner.status()))
            }
            AutotuneOp::Cancel => {
                let Some(mut run) = self.autotune.take() else {
                    return Err(OpsError::new(errors::ILLEGAL_VALUE, "当前没有整定任务"));
                };
                let commands = run.tuner.cancel();
                self.autotune = Some(run);
                if let Some(run) = self.autotune.as_mut() {
                    run.pending = commands;
                }
                self.pump_autotune().await;
                let run_id = self.autotune.as_ref().map(|r| r.run_id).unwrap_or(0);
                tracing::warn!(target: "audit", run_id, "autotune cancelled by the operator");
                Ok(json!({ "runId": run_id, "stopped": true }))
            }
            AutotuneOp::Commit { save_to_flash } => {
                let Some(run) = self.autotune.as_ref() else {
                    return Err(OpsError::new(errors::ILLEGAL_VALUE, "当前没有整定任务"));
                };
                let run_id = run.run_id;
                // Only a run that actually completed may be persisted: a run that aborted
                // (overshoot / feedback lost / soft limit / cancel) has already had its rollback
                // written, and committing its partial gains — especially to Flash — would store
                // exactly the constants the abort rejected.
                match run.tuner.status().phase {
                    TunePhase::Done => {}
                    TunePhase::Aborted => {
                        return Err(OpsError::new(
                            errors::ILLEGAL_VALUE,
                            "本次整定已中止（超调/反馈中断/软限位/取消），中止轮的参数不可提交",
                        ));
                    }
                    _ => return Err(OpsError::new(errors::ILLEGAL_VALUE, "整定尚未结束，暂不能提交")),
                }
                let fitted = run.tuner.fitted();
                let profile = self.session.profile.clone();
                let mut applied = Vec::new();
                for fit in fitted {
                    let triple = match fit.id.as_str() {
                        "speed_loop" => &profile.autotune.speed_loop,
                        "position_loop" => &profile.autotune.position_loop,
                        other => {
                            tracing::warn!(target: "audit", loop_name = %other, "unknown autotune loop, skipped");
                            continue;
                        }
                    };
                    for (id, value) in [(triple.kp.clone(), fit.kp), (triple.ki.clone(), fit.ki), (triple.kd.clone(), fit.kd)] {
                        if id.is_empty() {
                            continue;
                        }
                        let (mut s1, mut s2) = self.senders();
                        match self.session.write_param(&id, value as f64, &mut s1, &mut s2).await {
                            Ok(_) => applied.push(json!({ "id": id, "value": value })),
                            Err(e) => tracing::error!(target: "audit", id = %id, code = e.code, "autotune commit write failed"),
                        }
                    }
                }
                let mut saved = false;
                if save_to_flash {
                    let (mut s1, _s2) = self.senders();
                    match self.session.save_flash(&mut s1).await {
                        Ok(()) => saved = true,
                        Err(e) => tracing::error!(target: "audit", code = e.code, "autotune commit save failed"),
                    }
                }
                self.autotune = None;
                tracing::info!(
                    target: "audit",
                    run_id,
                    applied = applied.len(),
                    saved,
                    "autotune committed"
                );
                Ok(json!({ "runId": run_id, "applied": applied, "saved": saved }))
            }
        }
    }

    fn status_json(&self) -> Json {
        let hello = self.session.hello.clone();
        let pset = self.session.pset.as_ref();
        let version_mismatch = pset
            .map(|p| self.session.device_pset_ver != 0 && p.pset_version != self.session.device_pset_ver)
            .unwrap_or(false);
        json!({
            "link": self.session.state != DeviceState::Disconnected,
            "state": self.session.state,
            "stateLabel": self.session.state.label(),
            "hello": hello,
            "devicePsetVersion": self.session.device_pset_ver,
            "reportHz": self.session.report_hz,
            "pset": pset.map(|p| json!({
                "name": p.name,
                "uid": p.uid,
                "version": p.pset_version,
                "business": p.business,
                "values": p.values,
                "changeLog": p.change_log.iter().rev().take(50).collect::<Vec<_>>(),
            })),
            "needsCreate": hello.is_some() && pset.is_none(),
            "versionMismatch": version_mismatch,
            "groups": self.session.groups(),
            "values": self.session.values,
            "illegal": self.session.illegal,
        })
    }

    fn pset_root(&self) -> PathBuf {
        let business = if self.business.is_empty() {
            self.table.business_type.clone()
        } else {
            self.business.join("+")
        };
        self.config_dir.join("params").join(&self.model).join(sanitize(&business))
    }

    /// Load the set archived for this UID (AC-17: identity = name + UID; a MAC change must not
    /// create a second set).
    fn load_set_for_uid(&mut self, uid: &str) {
        let root = self.pset_root();
        let Ok(entries) = std::fs::read_dir(&root) else { return };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.ends_with(&format!("_{uid}")) {
                continue;
            }
            let pair = store::SlotPair::for_base(&dir.join("set"));
            match store::load_typed::<ParamSet>(&pair, store::SCHEMA_VERSION) {
                Ok(outcome) => {
                    if let Some(set) = outcome.payload {
                        let mut set = set;
                        set.trim_change_log();
                        if set.change_log.len() == session::paramset::CHANGE_LOG_CAP {
                            tracing::info!(
                                target: "audit",
                                kept = set.change_log.len(),
                                "parameter-set history loaded at its retention limit"
                            );
                        }
                        for note in &outcome.notes {
                            tracing::warn!(target: "audit", ?note, "parameter set load note");
                            let alert = match note {
                                store::StoreNote::RecoveredFromBackup => Some((
                                    errors::STORE_PRIMARY_CORRUPT,
                                    "参数集主文件损坏，已从备份恢复并回拷主文件",
                                )),
                                store::StoreNote::BothCorrupt => Some((
                                    errors::STORE_BOTH_CORRUPT,
                                    "参数集主备文件均损坏，本地按默认值处理",
                                )),
                                store::StoreNote::PrimaryRewriteFailed(_) => Some((
                                    errors::STORE_PRIMARY_CORRUPT,
                                    "已从备份加载，但回拷主文件失败（详见日志）",
                                )),
                                _ => None,
                            };
                            if let Some((code, message)) = alert {
                                self.emit(ServerEvent::Notice {
                                    code,
                                    message,
                                    action: "查看日志；必要时恢复出厂（仅本地）",
                                });
                            }
                        }
                        tracing::info!(
                            target: "audit",
                            uid,
                            name = %set.name,
                            version = set.pset_version,
                            path = %dir.display(),
                            "parameter set loaded"
                        );
                        self.pset_dir = Some(dir);
                        self.session.pset = Some(set);
                        return;
                    }
                }
                Err(e) => tracing::error!(
                    target: "audit",
                    code = e.code(),
                    path = %dir.display(),
                    "parameter set load failed: {e}"
                ),
            }
        }
    }

    /// Names already used by a *different* UID (AC-17 rename prompt).
    fn name_conflicts(&self, uid: &str) -> Vec<String> {
        let root = self.pset_root();
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&root) else { return out };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(&format!("_{uid}")) {
                if let Some((n, _)) = name.rsplit_once('_') {
                    out.push(n.to_string());
                }
            }
        }
        out.sort();
        out
    }

    fn persist(&self, set: &ParamSet) -> Result<(), OpsError> {
        let dir = self
            .pset_dir
            .clone()
            .unwrap_or_else(|| self.pset_root().join(format!("{}_{}", sanitize(&set.name), set.uid)));
        std::fs::create_dir_all(&dir)
            .map_err(|e| OpsError::new(errors::STORE_WRITE_FAILED, format!("创建参数集目录失败: {e}")))?;
        let pair = store::SlotPair::for_base(&dir.join("set"));
        store::save(&pair, store::SCHEMA_VERSION, set)
            .map_err(|e| OpsError::new(e.code(), e.to_string()))?;
        Ok(())
    }

    fn persist_current(&mut self) -> Result<(), OpsError> {
        let Some(set) = self.session.pset.as_ref() else { return Ok(()) };
        let set = set.clone();
        self.persist(&set)
    }

    fn after_write(&mut self, outcome: &WriteOutcome) {
        tracing::info!(
            target: "audit",
            param = %outcome.param_id,
            requested = outcome.requested,
            readback = ?outcome.readback,
            result = ?outcome.result,
            code = ?outcome.code,
            elapsed_ms = outcome.elapsed_ms,
            "transaction concluded"
        );
        self.emit(ServerEvent::Transaction {
            param_id: outcome.param_id.clone(),
            requested: outcome.requested,
            readback: outcome.readback,
            applied: outcome.result == session::ChangeResult::Applied && outcome.readback_ok,
            code: outcome.code,
            message: outcome.message.clone(),
            elapsed_ms: outcome.elapsed_ms,
        });
        if let Err(e) = self.persist_current() {
            tracing::error!(target: "audit", code = e.code, "parameter set persist failed: {e}");
            self.emit(ServerEvent::Notice {
                code: e.code,
                message: "参数集保存失败，本地改动可能丢失",
                action: "检查配置目录权限与磁盘空间",
            });
        }
    }

    /// Servo slots are one operator action: log every slot, but persist once and do not emit
    /// per-slot `transaction` toasts (the `servo.set` response already carries the per-slot result).
    fn after_servos(&mut self, out: &ServoOutcome) {
        for item in &out.servos {
            tracing::info!(
                target: "audit",
                param = %item.param_id,
                requested = item.requested,
                readback = ?item.readback,
                result = ?item.result,
                code = ?item.code,
                elapsed_ms = item.elapsed_ms,
                "servo slot concluded"
            );
        }
        tracing::info!(
            target: "audit",
            applied = out.applied,
            failed = out.failed,
            elapsed_ms = out.elapsed_ms,
            "servo batch concluded"
        );
        if let Err(e) = self.persist_current() {
            tracing::error!(target: "audit", code = e.code, "parameter set persist failed: {e}");
            self.emit(ServerEvent::Notice {
                code: e.code,
                message: "参数集保存失败，本地改动可能丢失",
                action: "检查配置目录权限与磁盘空间",
            });
        }
    }

    fn after_batch(&mut self, out: &BatchOutcome) {
        tracing::info!(
            target: "audit",
            group = ?out.group,
            applied = out.applied,
            failed = out.failed,
            partial = out.partial,
            stopped_at = ?out.stopped_at,
            version_bumped = out.version_bumped,
            pset_version = out.pset_version,
            elapsed_ms = out.elapsed_ms,
            "batch concluded"
        );
        if let Err(e) = self.persist_current() {
            tracing::error!(target: "audit", code = e.code, "parameter set persist failed: {e}");
        }
        self.emit(ServerEvent::Batch {
            group: out.group.clone(),
            applied: out.applied,
            failed: out.failed,
            partial: out.partial,
            stopped_at: out.stopped_at.clone(),
            version_bumped: out.version_bumped,
            pset_version: out.pset_version,
            elapsed_ms: out.elapsed_ms,
        });
    }

    fn handle_push(&mut self, frame: Frame) {
        // Feed the rtt/telemetry window every inbound frame (contract §4 rule 4): the keepalive
        // bookkeeping must see PONG and telemetry alike, whatever the frame was.
        self.session.on_frame(&frame);
        match frame.cmd {
            CMD_TELEMETRY => {
                Metrics::inc(&self.metrics.telemetry_frames, 1);
                match protocol::Telemetry::decode(&frame.payload) {
                    Ok(t) => {
                        // Device time (ms, wraps after ~49.7 days) is the chart's x axis
                        // (appendix A v1.2 §5.4); unwrap it so the series stays monotonic.
                        let (tick, wrap, last) =
                            unwrap_tick(self.telemetry_last_raw, self.telemetry_wrap, t.ts_ms);
                        self.telemetry_tick = tick;
                        self.telemetry_wrap = wrap;
                        self.telemetry_last_raw = last;
                        let extra_samples = t.values.len()
                            + usize::from(t.ch == TELEMETRY_CH_MOTOR && t.values.len() >= 2);
                        if self.telemetry.len() + extra_samples > TELEMETRY_BATCH_CAPACITY {
                            self.flush_telemetry();
                        }
                        for (index, value) in t.values.iter().enumerate() {
                            // Contract §4 rule 7: the profile's channel definition wins over the
                            // module table; the module table is the v1.2 / unknown-model fallback.
                            let id = match self.session.profile.telemetry_channel(t.ch) {
                                Some(ch) if index < ch.fields.len() => ch.fields[index].key.clone(),
                                _ => self.maps.telemetry.sample_id(t.ch, index),
                            };
                            self.telemetry.push(TelemetrySample {
                                id,
                                value: *value as f64,
                                illegal: false,
                            });
                        }
                        // PID 页「误差」= 目标 − 实际，由上位机计算，固件不发 (§5.4.1).
                        if t.ch == TELEMETRY_CH_MOTOR && t.values.len() >= 2 {
                            self.telemetry.push(TelemetrySample {
                                id: self.maps.telemetry.error_id(t.ch),
                                value: (t.values[0] - t.values[1]) as f64,
                                illegal: false,
                            });
                        }
                        // A live auto-tune run sees every sample; its commands are drained on the
                        // next tick (this handler is synchronous by design — one device request is
                        // in flight at a time, and the tuner must not re-enter it).
                        if let Some(run) = self.autotune.as_mut() {
                            if run.samples_seen < 6 {
                                run.samples_seen += 1;
                                tracing::info!(
                                    target: "audit",
                                    ch = t.ch,
                                    ts = t.ts_ms,
                                    vals = ?t.values,
                                    "autotune sample"
                                );
                            }
                            let cmds = run.tuner.on_telemetry(t.ch, t.ts_ms, &t.values);
                            run.pending.extend(cmds);
                        }
                        if self.telemetry.len() >= TELEMETRY_BATCH_CAPACITY {
                            self.flush_telemetry();
                        }
                    }
                    Err(e) => {
                        Metrics::inc(&self.metrics.frame_errors, 1);
                        tracing::warn!(target: "audit", code = 1007, "telemetry frame invalid: {e}");
                    }
                }
            }
            protocol::CMD_STATE => match protocol::parse_state_report(&frame.payload) {
                Ok(report) => {
                    let (state, err) = DeviceState::from_report(report.state);
                    if let Some(e) = err {
                        tracing::error!(target: "audit", code = e.code, "undefined device state treated as fault");
                    }
                    self.session.state = state;
                    if let Ok(mut rt) = self.device.lock() {
                        let _ = rt.sm.on_state_report(report.state);
                    }
                    let reason_label = self.maps.reasons.label(report.reason);
                    if state == DeviceState::Fault {
                        tracing::warn!(
                            target: "audit",
                            state = state.as_str(),
                            reason = format_args!("0x{:02X}", report.reason),
                            reason_label = %reason_label,
                            "device reported FAULT"
                        );
                    }
                    if state != self.last_state {
                        self.last_state = state;
                        tracing::info!(target: "audit", state = state.as_str(), "device state changed");
                        self.emit(ServerEvent::DeviceState { state, label: state.label() });
                    }
                    // Reason codes are display data, not error codes (appendix A v1.2 §5.2.1).
                    self.emit(ServerEvent::StateReason {
                        state: report.state,
                        reason: report.reason,
                        label: reason_label.clone(),
                    });
                    // A device-side stop is an estop the UI did not ask for (contract §3): the
                    // frontend must raise the red bar and highlight the estop button.
                    if is_estop_reason(report.reason) {
                        tracing::warn!(
                            target: "audit",
                            reason = format_args!("0x{:02X}", report.reason),
                            reason_label = %reason_label,
                            "device-reported stop (derived estop)"
                        );
                        self.emit(ServerEvent::EstopEvent {
                            view: crate::v13::estop_view("device", report.reason, &reason_label),
                        });
                    }
                }
                Err(e) => tracing::warn!(target: "audit", "state frame invalid: {e}"),
            },
            protocol::CMD_HEARTBEAT => {
                if let Ok(hb) = protocol::parse_heartbeat(&frame.payload) {
                    let (state, _) = DeviceState::from_report(hb.state);
                    if state != self.session.state {
                        self.session.state = state;
                        self.last_state = state;
                        self.emit(ServerEvent::DeviceState { state, label: state.label() });
                    }
                }
            }
            CMD_CALIB_DONE => {
                self.calib_deadline = None;
                let (result, mask) = match frame.payload.as_slice() {
                    [r, m] => (*r, *m),
                    _ => (0xFF, 0),
                };
                tracing::info!(target: "audit", result, mask, "calibration finished push received");
                self.emit(ServerEvent::Calib { result, mask, timed_out: false });
            }
            other => tracing::debug!(target: "audit", cmd = other, "unhandled device push"),
        }
    }

    fn flush_telemetry(&mut self) {
        if self.telemetry.is_empty() {
            return;
        }
        Metrics::inc(&self.metrics.telemetry_samples, self.telemetry.len() as u64);
        let samples = std::mem::take(&mut self.telemetry);
        self.emit(ServerEvent::Telemetry {
            tick_ms: self.telemetry_tick,
            rate_hz: self.session.report_hz,
            samples,
        });
    }

    fn tick(&mut self) {
        if let Some((deadline, mask)) = self.calib_deadline {
            if Instant::now() >= deadline {
                self.calib_deadline = None;
                tracing::warn!(target: "audit", mask, "calibration timeout (10 s)");
                self.emit(ServerEvent::Calib { result: 0xFF, mask, timed_out: true });
            }
        }
    }
}

/// Recognise safety cancellation at ingress, not after a busy actor eventually handles pushes.
fn is_safety_stop(frame: &Frame) -> bool {
    match frame.cmd {
        protocol::CMD_STATE => protocol::parse_state_report(&frame.payload).is_ok_and(|report| {
            DeviceState::from_report(report.state).0 == DeviceState::Fault || is_estop_reason(report.reason)
        }),
        protocol::CMD_HEARTBEAT => protocol::parse_heartbeat(&frame.payload)
            .is_ok_and(|hb| DeviceState::from_report(hb.state).0 == DeviceState::Fault),
        _ => false,
    }
}

/// Latched stops: explicit host/local estops (`0x02`/`0x08`) and faults (`0x10..0x12`).
/// IDLE timeouts `0x07`/`0x09` are soft stops, not latches needing ESTOP_RESET.
fn is_estop_reason(reason: u8) -> bool {
    matches!(
        reason,
        protocol::REASON_HOST_ESTOP
            | protocol::REASON_LOCAL_ESTOP
            | protocol::REASON_NO_ENCODER_FB
            | protocol::REASON_LIFT_STALL
            | protocol::REASON_LIFT_SOFT_LIMIT
    )
}

fn sanitize(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| if r#"/\:*?"<>|"#.contains(c) || c.is_control() { '_' } else { c })
        .collect();
    out.truncate(64);
    let out = out.trim().to_string();
    if out.is_empty() {
        "set".into()
    } else {
        out
    }
}

/// Spawn the host actor.
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    client: Arc<Client>,
    device: Arc<Mutex<DeviceRuntime>>,
    bus: broadcast::Sender<ServerEvent>,
    metrics: Arc<Metrics>,
    table: ModelTable,
    gate: Arc<Gate>,
    config_dir: PathBuf,
    model: String,
    business: Vec<String>,
    perf: Arc<RwLock<Performance>>,
    maps: Arc<Maps>,
    profile: Arc<RwLock<Arc<ActiveProfile>>>,
) -> HostHandle {
    let (tx, mut rx) = mpsc::channel::<Queued>(HOST_COMMAND_QUEUE_CAPACITY);
    let (urgent, mut urgent_rx) = mpsc::channel::<Queued>(HOST_URGENT_QUEUE_CAPACITY);
    let (push_tx, mut push_rx) = mpsc::channel::<Queued>(HOST_PUSH_QUEUE_CAPACITY);
    let (critical_push_tx, mut critical_push_rx) = mpsc::channel::<Queued>(HOST_CRITICAL_PUSH_QUEUE_CAPACITY);
    let (safety_signal, mut safety_rx) = watch::channel(0u64);
    let safety = Arc::new(Safety::default());
    let push_dropped = Arc::new(AtomicU64::new(0));
    let safety_push_coalesced = Arc::new(AtomicU64::new(0));
    let info = Arc::new(HostInfo {
        table: table.clone(),
        model: model.clone(),
        business: business.clone(),
        config_dir: config_dir.clone(),
        perf: perf.clone(),
        maps: maps.clone(),
    });
    let last_rx_ms = Arc::new(AtomicU64::new(now_ms()));
    let link_up = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let session = Session::new(client.clone(), table.clone(), Some(gate));
    let mut actor = Actor {
        device,
        bus,
        metrics,
        session,
        table,
        config_dir,
        model,
        business,
        pset_dir: None,
        safety: safety.clone(),
        generation: 0,
        telemetry: Vec::new(),
        telemetry_tick: 0,
        telemetry_last_raw: 0,
        telemetry_wrap: 0,
        last_state: DeviceState::Disconnected,
        calib_deadline: None,
        maps,
        profile,
        autotune: None,
        autotune_seq: 0,
    };
    let mut tick = interval_at((Instant::now() + Duration::from_millis(500)).into(), Duration::from_millis(500));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let flush_period = Duration::from_millis(
        perf.read().map(|p| p.telemetry_batch_ms).unwrap_or(50).clamp(10, 1000),
    );
    let mut flush = interval_at((Instant::now() + flush_period).into(), flush_period);
    flush.set_missed_tick_behavior(MissedTickBehavior::Skip);

    tokio::spawn(async move {
        let mut prefer_push = false;
        loop {
            // Control slots can stay ready under a faulty device's report flood. Preserve
            // cooperative scheduling even when draining them does not await a channel.
            tokio::task::consume_budget().await;
            let configured_flush_period = Duration::from_millis(
                perf.read().map(|p| p.telemetry_batch_ms).unwrap_or(50).clamp(10, 1000),
            );
            if flush.period() != configured_flush_period {
                flush = interval_at((Instant::now() + configured_flush_period).into(), configured_flush_period);
                flush.set_missed_tick_behavior(MissedTickBehavior::Skip);
            }
            // Stop ingress invalidates intent immediately; service its lane before the FIFO.
            // Do not drop in-flight Client futures: they own associator cleanup/seq retirement.
            let wake = if let Ok(command) = urgent_rx.try_recv() {
                ActorWake::Urgent(command)
            } else if let Some(control) = actor.safety.take_control() {
                ActorWake::Urgent(control)
            } else if prefer_push {
                tokio::select! {
                    biased;
                    result = safety_rx.changed() => ActorWake::SafetySignal(result),
                    Some(cmd) = urgent_rx.recv() => ActorWake::Urgent(cmd),
                    _ = flush.tick() => ActorWake::FlushTelemetry,
                    _ = tick.tick() => ActorWake::Tick,
                    Some(cmd) = critical_push_rx.recv() => ActorWake::Push(cmd),
                    Some(cmd) = push_rx.recv() => ActorWake::Push(cmd),
                    Some(cmd) = rx.recv() => ActorWake::Normal(cmd),
                }
            } else {
                tokio::select! {
                    biased;
                    result = safety_rx.changed() => ActorWake::SafetySignal(result),
                    Some(cmd) = urgent_rx.recv() => ActorWake::Urgent(cmd),
                    _ = flush.tick() => ActorWake::FlushTelemetry,
                    _ = tick.tick() => ActorWake::Tick,
                    Some(cmd) = critical_push_rx.recv() => ActorWake::Push(cmd),
                    Some(cmd) = rx.recv() => ActorWake::Normal(cmd),
                    Some(cmd) = push_rx.recv() => ActorWake::Push(cmd),
                }
            };
            if matches!(wake, ActorWake::Push(_) | ActorWake::Normal(_)) {
                prefer_push = !prefer_push;
            }
            let queued = match wake {
                ActorWake::SafetySignal(Ok(())) => {
                    // The signal only wakes the loop. Fixed-size control slots are drained
                    // before it waits again, including when several stops share one signal.
                    continue;
                }
                ActorWake::SafetySignal(Err(_)) => break,
                ActorWake::Urgent(cmd) | ActorWake::Normal(cmd) | ActorWake::Push(cmd) => cmd,
                ActorWake::FlushTelemetry => {
                    actor.flush_telemetry();
                    actor.pump_autotune().await;
                    continue;
                }
                ActorWake::Tick => {
                    actor.tick();
                    // Deadlines first (the tuner's step hold / settle window), then the
                    // keepalive PING, whose cadence remains independent of action ACKs.
                    if actor.autotune.is_some() {
                        if let Some(run) = actor.autotune.as_mut() {
                            let cmds = run.tuner.on_tick(actor.telemetry_tick);
                            run.pending.extend(cmds);
                        }
                        actor.pump_autotune().await;
                    }
                    let (mut s1, _s2) = actor.senders();
                    if let Ok(Some(rtt)) = actor.session.keepalive_ping(Instant::now(), &mut s1).await {
                        let _ = actor.bus.send(ServerEvent::Latency {
                            view: json!({
                                "cmd": protocol::CMD_PING,
                                "pingRttMs": rtt,
                                "sentToAckMs": null,
                                "ackToMotionMs": null,
                                "sentToMotionMs": null,
                            }),
                        });
                    }
                    continue;
                }
            };
            let generation = actor.safety.generation();
            if actor.generation != generation {
                // A stop may arrive just after select chose a FIFO item. Never rebase an
                // existing run to the new epoch while its urgent stop is still pending.
                actor.discard_autotune();
            }
            actor.generation = generation;
            let queued_generation = queued.generation;
            let stop_count = queued.stop_count;
            let cmd = queued.cmd;
            if cmd.is_push() && queued_generation != actor.generation && !cmd.is_state_report() {
                continue;
            }
            let completes_stop = matches!(cmd, HostCmd::Estop { .. } | HostCmd::LinkUp(false))
                || matches!(&cmd, HostCmd::Push(frame) if is_safety_stop(frame));
            if queued.generation != actor.generation && cmd.is_state_report() && !completes_stop {
                // A heartbeat/state sampled before a newer fault/stop/link-loss cannot undo it.
                continue;
            }
            if queued.generation != actor.generation && cmd.invalidated_by_stop() {
                cmd.reject_stale();
                continue;
            }
            if completes_stop {
                actor.discard_autotune();
            }
            macro_rules! answer {
                ($reply:expr, $result:expr) => {{
                    let result: HostResult = $result;
                    let _ = $reply.send(result);
                    continue;
                }};
            }
            match cmd {
                HostCmd::Hello(reply) => {
                    let (mut s1, _s2) = actor.senders();
                    let hello = match actor.session.hello(&mut s1).await {
                        Ok(h) => {
                            tracing::info!(
                                target: "audit",
                                uid = %h.uid,
                                uid_valid = h.uid_valid,
                                proto_ver = h.proto_ver,
                                fw_ver = h.fw_ver,
                                pset_ver = h.pset_ver,
                                rate = h.rate,
                                state = h.state.as_str(),
                                "hello completed"
                            );
                            h
                        }
                        Err(e) => answer!(reply, Err(e)),
                    };
                    if let Ok(mut rt) = actor.device.lock() {
                        let _ = rt.sm.on_handshake(Some(hello.state.report_value()));
                    }
                    actor.last_state = hello.state;
                    actor.load_set_for_uid(&hello.uid);
                    let conflicts = actor.name_conflicts(&hello.uid);
                    // Resolve the profile from the model the device just reported (contract §1):
                    // a missing / unsealed / tampered profile falls back to `generic_v1_2` and the
                    // session keeps its conservative limits — never a guessed motion range.
                    let (profile, profile_warning) = actor.adopt_profile(&hello.device_model);
                    let mut out = actor.status_json();
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("nameConflicts".into(), json!(conflicts));
                        obj.insert("caps".into(), json!(hello.caps));
                        obj.insert("deviceModel".into(), json!(hello.device_model));
                        obj.insert("capsFallback".into(), json!(hello.caps_fallback));
                        obj.insert("capsWarning".into(), json!(hello.caps_warning));
                        obj.insert("profileWarning".into(), json!(profile_warning));
                        obj.insert("profile".into(), crate::v13::profile_view(&profile));
                    }
                    let profile_view = crate::v13::profile_view(&profile);
                    actor.emit(ServerEvent::Profile { view: profile_view });
                    let meta = crate::v13::telemetry_meta(&profile, &actor.maps);
                    actor.emit(ServerEvent::TelemetryMeta { view: meta });
                    actor.emit(ServerEvent::DeviceState { state: hello.state, label: hello.state.label() });
                    answer!(reply, Ok(out));
                }
                HostCmd::Status(reply) => {
                    let mut out = actor.status_json();
                    if let Some(hello) = actor.session.hello.clone() {
                        if let Some(obj) = out.as_object_mut() {
                            obj.insert("nameConflicts".into(), json!(actor.name_conflicts(&hello.uid)));
                        }
                    }
                    answer!(reply, Ok(out));
                }
                HostCmd::ReadAll(reply) => {
                    let (mut s1, _s2) = actor.senders();
                    let result = match actor.session.read_all(&mut s1).await {
                        Ok(out) => Ok(read_json(out)),
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::ReadParam(id, reply) => {
                    let (mut s1, _s2) = actor.senders();
                    let result = match actor.session.read_param(&id, &mut s1).await {
                        Ok(v) => Ok(json!({
                            "id": id,
                            "value": v,
                            "illegal": actor.session.illegal.contains(&id),
                        })),
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::Write { id, value, reply } => {
                    let (mut s1, mut s2) = actor.senders();
                    let result = match actor.session.write_param(&id, value, &mut s1, &mut s2).await {
                        Ok(out) => {
                            actor.after_write(&out);
                            Ok(json!(out))
                        }
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::WriteGroup { group, values, reply } => {
                    let (mut s1, mut s2) = actor.senders();
                    let result = match actor.session.write_group(&group, &values, &mut s1, &mut s2).await {
                        Ok(out) => {
                            actor.after_batch(&out);
                            Ok(json!(out))
                        }
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::WriteServos { angles, reply } => {
                    let (mut s1, mut s2) = actor.senders();
                    let result = match actor.session.write_servos(&angles, &mut s1, &mut s2).await {
                        Ok(out) => {
                            actor.after_servos(&out);
                            Ok(json!(out))
                        }
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::Diff(reply) => {
                    let (mut s1, _s2) = actor.senders();
                    if let Err(e) = actor.session.read_all(&mut s1).await {
                        answer!(reply, Err(e));
                    }
                    let Some(pset) = actor.session.pset.as_ref() else {
                        answer!(reply, Err(OpsError::new(errors::STORE_WRITE_FAILED, "本地还没有参数集，请先新建")));
                    };
                    let entries: Vec<DiffEntry> =
                        session::paramset::diff(&actor.table, &pset.values, &actor.session.values);
                    let changed = entries.iter().filter(|e| e.kind != DiffKind::Same).count();
                    tracing::info!(target: "audit", changed, entries = entries.len(), "readback diff computed");
                    let out = json!({
                        "version": pset.pset_version,
                        "deviceVersion": actor.session.device_pset_ver,
                        "versionMismatch": actor.session.device_pset_ver != 0
                            && pset.pset_version != actor.session.device_pset_ver,
                        "changed": changed,
                        "entries": entries,
                        "illegal": actor.session.illegal,
                    });
                    answer!(reply, Ok(out));
                }
                HostCmd::AdoptDevice { ids, reply } => {
                    tracing::info!(target: "audit", count = ids.len(), ids = ?ids, "adopt device values");
                    if actor.session.pset.is_none() {
                        answer!(reply, Err(OpsError::new(errors::STORE_WRITE_FAILED, "本地还没有参数集，请先新建")));
                    }
                    let mut adopted = Vec::new();
                    for id in ids {
                        let Some(v) = actor.session.values.get(&id).copied() else { continue };
                        let Some(meta) = actor.table.params.iter().find(|p| p.id == id).cloned() else { continue };
                        if let Some(pset) = actor.session.pset.as_mut() {
                            pset.set_value(&meta, v, now_ms());
                        }
                        adopted.push(json!({ "id": id, "value": v }));
                    }
                    let result = match actor.persist_current() {
                        Ok(()) => Ok(json!({ "adopted": adopted })),
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::CreateSet { name, reply } => {
                    tracing::info!(target: "audit", action = "pset.create", name = %name, "parameter-set operation");
                    let Some(hello) = actor.session.hello.clone() else {
                        answer!(reply, Err(OpsError::new(errors::NOT_CONNECTED, "请先连接设备")));
                    };
                    if !hello.uid_valid {
                        answer!(reply, Err(OpsError::new(
                            errors::UNSUPPORTED_PARAM,
                            "设备 UID 无效（全 0 或全 FF），不允许归档"
                        )));
                    }
                    let business = if actor.business.is_empty() {
                        vec![actor.table.business_type.clone()]
                    } else {
                        actor.business.clone()
                    };
                    let set = ParamSet::from_defaults(&actor.table, name, hello.uid.clone(), business, now_ms());
                    actor.pset_dir = None;
                    let result = match actor.persist(&set) {
                        Ok(()) => {
                            let version = set.pset_version;
                            let name = set.name.clone();
                            actor.session.pset = Some(set);
                            Ok(json!({ "name": name, "version": version }))
                        }
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::RenameSet { name, reply } => {
                    tracing::info!(target: "audit", action = "pset.rename", name = %name, "parameter-set operation");
                    if actor.session.pset.is_none() {
                        answer!(reply, Err(OpsError::new(errors::STORE_WRITE_FAILED, "本地还没有参数集")));
                    }
                    let old_dir = actor.pset_dir.clone();
                    let uid = actor.session.pset.as_ref().map(|p| p.uid.clone()).unwrap_or_default();
                    if let Some(pset) = actor.session.pset.as_mut() {
                        pset.name = name.clone();
                        pset.updated_at_ms = now_ms();
                    }
                    let new_dir = actor.pset_root().join(format!("{}_{}", sanitize(&name), uid));
                    if let Some(old) = old_dir {
                        if old != new_dir && old.exists() {
                            if let Err(e) = std::fs::rename(&old, &new_dir) {
                                answer!(reply, Err(OpsError::new(
                                    errors::STORE_WRITE_FAILED,
                                    format!("重命名目录失败: {e}")
                                )));
                            }
                        }
                    }
                    actor.pset_dir = Some(new_dir);
                    let result = match actor.persist_current() {
                        Ok(()) => Ok(json!({ "name": name })),
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::ResetLocal(reply) => {
                    let uid = actor.session.hello.as_ref().map(|h| h.uid.clone()).unwrap_or_default();
                    let business = if actor.business.is_empty() {
                        vec![actor.table.business_type.clone()]
                    } else {
                        actor.business.clone()
                    };
                    let name = actor
                        .session
                        .pset
                        .as_ref()
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "默认".to_string());
                    let mut set = ParamSet::from_defaults(&actor.table, name, uid, business, now_ms());
                    // Rule 7: a local factory reset always starts at version 1.
                    set.pset_version = 1;
                    let result = match actor.persist(&set) {
                        Ok(()) => {
                            actor.session.pset = Some(set);
                            tracing::warn!(target: "audit", "local parameter set reset to defaults (version 1)");
                            Ok(json!({ "reset": true, "version": 1 }))
                        }
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::ReconcileVersion(reply) => {
                    let Some(_) = actor.session.pset.as_ref() else {
                        answer!(reply, Err(OpsError::new(errors::STORE_WRITE_FAILED, "本地还没有参数集")));
                    };
                    // Re-read right before comparing: telemetry pushes also update `session.values`,
                    // so a diff computed from stale/live values could flicker non-zero here.
                    let (mut s1, _s2) = actor.senders();
                    if let Err(e) = actor.session.read_all(&mut s1).await {
                        answer!(reply, Err(e));
                    }
                    let pset = actor.session.pset.as_ref().expect("checked above");
                    let entries = session::paramset::diff(&actor.table, &pset.values, &actor.session.values);
                    if entries.iter().any(|e| e.kind != DiffKind::Same) {
                        answer!(reply, Err(OpsError::new(
                            errors::STATE_NOT_ALLOWED,
                            "仍有回读差异，请先逐项采用后再对齐版本"
                        )));
                    }
                    let version = actor.session.device_pset_ver.max(1);
                    if let Some(pset) = actor.session.pset.as_mut() {
                        pset.pset_version = version;
                        pset.updated_at_ms = now_ms();
                    }
                    let result = match actor.persist_current() {
                        Ok(()) => {
                            tracing::info!(target: "audit", version, "parameter-set version reconciled to device");
                            Ok(json!({ "version": version }))
                        }
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::SetReportRate { hz, reply } => {
                    let (mut s1, _s2) = actor.senders();
                    let result = match actor.session.set_report_rate(hz, &mut s1).await {
                        Ok(actual) => {
                            tracing::info!(target: "audit", requested = hz, actual, "report rate changed");
                            Ok(json!({ "hz": actual }))
                        }
                        Err(e) => {
                            tracing::warn!(target: "audit", requested = hz, code = e.code, "report rate change failed");
                            Err(e)
                        }
                    };
                    answer!(reply, result);
                }
                HostCmd::ZeroCalib { mask, reply } => {
                    let (mut s1, _s2) = actor.senders();
                    let result = match actor.session.zero_calib(mask, &mut s1).await {
                        Ok(CalibReply::Done) => {
                            actor.emit(ServerEvent::Calib { result: 0, mask, timed_out: false });
                            tracing::info!(target: "audit", mask, status = "done", "zero calibration finished");
                            Ok(json!({ "status": "done" }))
                        }
                        Ok(CalibReply::InProgress) => {
                            actor.calib_deadline = Some((Instant::now() + Duration::from_secs(10), mask));
                            tracing::info!(target: "audit", mask, status = "in_progress", "zero calibration started");
                            Ok(json!({ "status": "in_progress", "timeoutMs": 10000 }))
                        }
                        Err(e) => {
                            tracing::warn!(target: "audit", mask, code = e.code, "zero calibration failed");
                            Err(e)
                        }
                    };
                    answer!(reply, result);
                }
                HostCmd::SaveFlash(reply) => {
                    let (mut s1, _s2) = actor.senders();
                    let result = match actor.session.save_flash(&mut s1).await {
                        Ok(()) => {
                            tracing::info!(target: "audit", "parameters saved to device flash");
                            Ok(json!({ "saved": true }))
                        }
                        Err(e) => {
                            tracing::warn!(target: "audit", code = e.code, "save to device flash failed");
                            Err(e)
                        }
                    };
                    answer!(reply, result);
                }
                HostCmd::Push(frame) => {
                    if matches!(frame.cmd, CMD_STATE | CMD_HEARTBEAT) {
                        // Serialize applying state pushes against stop ingress. If the stop wins
                        // this lock, an older state cannot overwrite it; if this push wins, it is
                        // applied before the newly enqueued stop and then superseded by that stop.
                        let safety_ref = actor.safety.clone();
                        let mut safety = safety_ref.state.lock().unwrap();
                        if queued_generation != safety.generation && !completes_stop {
                            continue;
                        }
                        actor.handle_push(frame);
                        if completes_stop {
                            Safety::complete_stops(&mut safety, stop_count);
                        }
                    } else {
                        actor.handle_push(frame);
                        if completes_stop {
                            actor.safety.complete_stops_count(stop_count);
                        }
                    }
                }
                HostCmd::LinkUp(up) => {
                    if !up {
                        actor.session.state = DeviceState::Disconnected;
                        actor.session.hello = None;
                        if let Ok(mut rt) = actor.device.lock() {
                            rt.sm.on_link_lost();
                        }
                        actor.last_state = DeviceState::Disconnected;
                        actor.safety.complete_stops_count(stop_count);
                    }
                }
                // ---- v1.3 actions (contract §2) -----------------------------------------
                // Every one of these runs here, on the actor thread, so a motion command can
                // never overlap another device request. The capability gate is not re-checked
                // here: `Session` consults `caps_allow` at the single send point (rule 1).
                HostCmd::Estop { source, reply } => {
                    let mut es = actor.estop_sender();
                    let result = actor.session.estop(&mut es).await;
                    let out = actor.finish_action(source, CMD_ESTOP, result);
                    actor.safety.complete_stops_count(stop_count);
                    answer!(reply, out);
                }
                HostCmd::MotorCtrl { motor_id, mode, target, timeout_ms, reply } => {
                    let (mut s1, _s2) = actor.senders();
                    let result = actor.session.motor_ctrl(motor_id, mode, target, timeout_ms, &mut s1).await;
                    let out = actor.finish_action("host", protocol::CMD_MOTOR_CTRL, result);
                    answer!(reply, out);
                }
                HostCmd::ServoCtrl { servo_id, angle_deg, duration_ms, reply } => {
                    let (mut s1, _s2) = actor.senders();
                    let result = actor.session.servo_ctrl(servo_id, angle_deg, duration_ms, &mut s1).await;
                    let out = actor.finish_action("host", protocol::CMD_SERVO_CTRL, result);
                    answer!(reply, out);
                }
                HostCmd::ChassisMove { mode, value, speed, timeout_ms, reply } => {
                    let (mut s1, _s2) = actor.senders();
                    let result = actor.session.chassis_move(mode, value, speed, timeout_ms, &mut s1).await;
                    let out = actor.finish_action("host", protocol::CMD_CHASSIS_MOVE, result);
                    answer!(reply, out);
                }
                HostCmd::SubscribeTelemetry { channels, report_hz, reply } => {
                    let (mut s1, mut s2) = actor.senders();
                    // The report rate goes through the existing `CMD_REPORT_RATE (0x20)`; no new
                    // parameter is invented for it (contract §2).
                    if let Some(hz) = report_hz {
                        if let Err(e) = actor.session.set_report_rate(hz, &mut s1).await {
                            answer!(reply, Err(e));
                        }
                    }
                    let result = match actor.session.subscribe_telemetry(&channels, &mut s2).await {
                        Ok(sub) => {
                            tracing::info!(
                                target: "audit",
                                channels = ?sub.channels,
                                report_hz = sub.report_hz,
                                epoch = sub.epoch,
                                "telemetry subscribe"
                            );
                            Ok(crate::v13::camelize(json!(sub)))
                        }
                        Err(e) => Err(e),
                    };
                    answer!(reply, result);
                }
                HostCmd::ProfileGet(reply) => {
                    let profile = actor.session.profile.clone();
                    answer!(reply, Ok(crate::v13::profile_view(&profile)));
                }
                HostCmd::Autotune { op, reply } => {
                    let result = actor.handle_autotune(op).await;
                    answer!(reply, result);
                }
            }
        }
    });

    HostHandle {
        tx,
        urgent,
        push_tx,
        critical_push_tx,
        safety_signal,
        safety,
        push_dropped,
        safety_push_coalesced,
        last_rx_ms,
        link_up,
        info,
    }
}

fn read_json(out: ReadOutcome) -> Json {
    json!(out)
}

/// Extend a wrapping u32 millisecond counter into a monotonic u64 timeline.
/// A backwards jump larger than half the range is treated as one wrap; smaller jitter is not.
fn unwrap_tick(last_raw: u32, wrap: u64, raw: u32) -> (u64, u64, u32) {
    let mut wrap = wrap;
    if raw < last_raw && last_raw.wrapping_sub(raw) > 0x8000_0000 {
        wrap = wrap.wrapping_add(1);
    }
    ((wrap << 32) + u64::from(raw), wrap, raw)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Lower-case hex, used by the debug-ring wire log (`target: "wire"`).
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

/// Command-line options for the simulated firmware (`serve --sim …`). Everything here exists to
/// reproduce hardware situations without hardware (`docs/hw-validation.md`).
#[derive(Debug, Clone, Default)]
pub struct SimOptions {
    /// `--persist <file>`: emulate flash behind SAVE / PSET_VERSION.
    pub persist: Option<PathBuf>,
    /// `--reboot`: load the persisted image at startup (power cycle).
    pub reboot: bool,
    /// `--reject PARAM:code`, repeated.
    pub reject: Vec<(String, u8)>,
    /// `--reject-nth N:code`.
    pub reject_nth: Option<(u32, u8)>,
    /// `--uid <24 hex>`.
    pub uid: Option<[u8; 12]>,
    /// `--name <名称>`.
    pub name: Option<String>,
    /// `--no-dedup`: report proto_ver 0x00FF and do not de-duplicate actions (plan B).
    pub no_dedup: bool,
    /// `--channels 1,2,3`: telemetry channels to emit (default 1,2).
    pub channels: Vec<u8>,
}

impl SimOptions {
    pub fn parse_reject_spec(spec: &str) -> Result<(String, u8), String> {
        transport::SimConfig::parse_reject(spec)
    }

    pub fn parse_reject_nth_spec(spec: &str) -> Result<(u32, u8), String> {
        transport::SimConfig::parse_reject_nth(spec)
    }

    /// `--uid` accepts exactly 24 hex digits (12 bytes).
    pub fn parse_uid(text: &str) -> Result<[u8; 12], String> {
        let hex = text.trim();
        if hex.len() != 24 {
            return Err("UID 必须是 24 个十六进制字符（12 字节）".into());
        }
        let mut uid = [0u8; 12];
        for (i, slot) in uid.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
                .map_err(|_| "UID 含非十六进制字符".to_string())?;
        }
        Ok(uid)
    }

    pub fn parse_channels(text: &str) -> Result<Vec<u8>, String> {
        text.split(',')
            .map(|part| {
                part.trim()
                    .parse::<u8>()
                    .map_err(|_| format!("通道号必须是 0–255：{part}"))
            })
            .collect()
    }
}

/// Build the simulated firmware configuration from the parameter table (`--sim`).
pub fn sim_config(table: &ModelTable, opts: &SimOptions) -> transport::SimConfig {
    let mut cfg = transport::SimConfig::new(
        opts.name.clone().unwrap_or_else(|| format!("{}-{}", table.model, table.business_type)),
    );
    for p in &table.params {
        let value = match p.dtype {
            pdef::DType::Uint8 | pdef::DType::Bool | pdef::DType::Enum => transport::SimParam::uint8(p.default),
            pdef::DType::Uint16 => transport::SimParam::uint16(p.default),
            _ => transport::SimParam::float32(p.default),
        };
        cfg.params.insert(p.id.clone(), value);
    }
    cfg.order = table.params.iter().map(|p| p.id.clone()).collect();
    cfg.dedup = !opts.no_dedup;
    if opts.no_dedup {
        cfg.proto_ver = transport::SimConfig::PROTO_NO_DEDUP;
    }
    cfg.persist = opts.persist.clone();
    cfg.reboot = opts.reboot;
    cfg.reject = opts.reject.clone();
    cfg.reject_nth = opts.reject_nth;
    if let Some(uid) = opts.uid {
        cfg.uid = uid;
    }
    if !opts.channels.is_empty() {
        cfg.telemetry_channels = opts.channels.clone();
    }
    cfg
}

/// Minimal handle for unit tests that only need the pipeline to have somewhere to push.
#[doc(hidden)]
pub fn spawn_for_tests() -> HostHandle {
    let (tx, rx) = mpsc::channel(HOST_COMMAND_QUEUE_CAPACITY);
    drop(rx);
    let table = ModelTable { model: "test".into(), business_type: "test".into(), params: Vec::new() };
    let (urgent, urgent_rx) = mpsc::channel(HOST_URGENT_QUEUE_CAPACITY);
    drop(urgent_rx);
    let (push_tx, push_rx) = mpsc::channel(HOST_PUSH_QUEUE_CAPACITY);
    drop(push_rx);
    let (critical_push_tx, critical_push_rx) = mpsc::channel(HOST_CRITICAL_PUSH_QUEUE_CAPACITY);
    drop(critical_push_rx);
    let (safety_signal, safety_rx) = watch::channel(0);
    drop(safety_rx);
    HostHandle {
        tx,
        urgent,
        push_tx,
        critical_push_tx,
        safety_signal,
        safety: Arc::new(Safety::default()),
        push_dropped: Arc::new(AtomicU64::new(0)),
        safety_push_coalesced: Arc::new(AtomicU64::new(0)),
        last_rx_ms: Arc::new(AtomicU64::new(now_ms())),
        link_up: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        info: Arc::new(HostInfo {
            table,
            model: "test".into(),
            business: Vec::new(),
            config_dir: PathBuf::new(),
            perf: Arc::new(RwLock::new(Performance::default())),
            maps: Arc::new(Maps::default()),
        }),
    }
}

/// Persisted performance thresholds (R15, AGENT_PROMPT §3.11).
pub fn perf_path(config_dir: &Path) -> PathBuf {
    config_dir.join("settings").join("performance.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{
        REASON_HOST_ESTOP, REASON_LIFT_SOFT_LIMIT, REASON_LIFT_STALL, REASON_LINK_WATCHDOG,
        REASON_LOCAL_ESTOP, REASON_NO_ENCODER_FB,
    };

    struct QueuedHost {
        handle: HostHandle,
        normal: mpsc::Receiver<Queued>,
        urgent: mpsc::Receiver<Queued>,
        telemetry: mpsc::Receiver<Queued>,
        critical: mpsc::Receiver<Queued>,
        _signal: watch::Receiver<u64>,
    }

    fn queued_host() -> QueuedHost {
        let (tx, normal) = mpsc::channel(HOST_COMMAND_QUEUE_CAPACITY);
        let (urgent_tx, urgent) = mpsc::channel(HOST_URGENT_QUEUE_CAPACITY);
        let (push_tx, telemetry) = mpsc::channel(HOST_PUSH_QUEUE_CAPACITY);
        let (critical_push_tx, critical) = mpsc::channel(HOST_CRITICAL_PUSH_QUEUE_CAPACITY);
        let (safety_signal, signal) = watch::channel(0);
        let handle = HostHandle {
            tx,
            urgent: urgent_tx,
            push_tx,
            critical_push_tx,
            safety_signal,
            ..spawn_for_tests()
        };
        QueuedHost { handle, normal, urgent, telemetry, critical, _signal: signal }
    }

    fn stop_command() -> HostCmd {
        HostCmd::Estop { source: "test", reply: oneshot::channel().0 }
    }

    fn state_frame(state: DeviceState, reason: u8) -> Frame {
        Frame::device(CMD_STATE, protocol::encode_state_report(protocol::StateReport {
            state: state.report_value(), reason,
        })).unwrap()
    }

    #[test]
    fn command_queues_reject_overload_without_creating_phantom_stops() {
        let mut queued = queued_host();
        for _ in 0..HOST_COMMAND_QUEUE_CAPACITY {
            queued.handle.enqueue(HostCmd::Status(oneshot::channel().0)).unwrap();
        }
        assert_eq!(queued.handle.enqueue(HostCmd::Status(oneshot::channel().0)).unwrap_err().code, errors::DEVICE_BUSY);
        assert_eq!(queued.normal.len(), HOST_COMMAND_QUEUE_CAPACITY);
        for _ in 0..HOST_URGENT_QUEUE_CAPACITY {
            queued.handle.enqueue(stop_command()).unwrap();
        }
        let generation = queued.handle.safety.generation();
        assert_eq!(generation, HOST_URGENT_QUEUE_CAPACITY as u64);
        assert_eq!(queued.handle.enqueue(stop_command()).unwrap_err().code, errors::DEVICE_BUSY);
        assert_eq!(queued.handle.safety.generation(), generation);
        assert_eq!(queued.urgent.len(), HOST_URGENT_QUEUE_CAPACITY);

        // Link loss still cancels in-flight work even when every explicit-stop slot is full.
        queued.handle.set_link(false).unwrap();
        assert_eq!(queued.handle.safety.generation(), generation + 1);
        let control = queued.handle.safety.take_control().unwrap();
        assert!(matches!(control.cmd, HostCmd::LinkUp(false)));
        queued.handle.safety.complete_stops_count(control.stop_count);
        while let Ok(stop) = queued.urgent.try_recv() {
            queued.handle.safety.complete_stops_count(stop.stop_count);
        }
        assert_eq!(queued.handle.safety.state.lock().unwrap().pending_stops, 0);
    }

    #[test]
    fn telemetry_cannot_fill_critical_or_safety_lanes() {
        let mut queued = queued_host();
        let telemetry = Frame::device(CMD_TELEMETRY, vec![0; 5]).unwrap();
        for _ in 0..HOST_PUSH_QUEUE_CAPACITY {
            assert_eq!(queued.handle.push(telemetry.clone()), PushAdmission::Queued);
        }
        assert_eq!(queued.handle.push(telemetry), PushAdmission::Dropped);
        assert_eq!(queued.handle.push_dropped(), 1);
        assert_eq!(queued.telemetry.len(), HOST_PUSH_QUEUE_CAPACITY);

        let state = state_frame(DeviceState::Idle, 0);
        assert_eq!(queued.handle.push(state.clone()), PushAdmission::Queued);
        assert_eq!(queued.critical.try_recv().unwrap().generation, 0);
        for _ in 0..HOST_CRITICAL_PUSH_QUEUE_CAPACITY {
            assert_eq!(queued.handle.push(state.clone()), PushAdmission::Queued);
        }
        assert_eq!(queued.handle.push(state), PushAdmission::Overloaded);
        assert!(!queued.handle.link_up());
        assert!(matches!(queued.handle.safety.take_control().unwrap().cmd, HostCmd::LinkUp(false)));
    }

    #[test]
    fn repeated_fault_reports_are_bounded_and_all_stop_counts_are_retired() {
        let queued = queued_host();
        for _ in 0..10_000 {
            assert_eq!(queued.handle.push(state_frame(DeviceState::Fault, REASON_LIFT_STALL)), PushAdmission::SafetyStopQueued);
        }
        let heartbeat = Frame::device(CMD_HEARTBEAT, protocol::encode_heartbeat(protocol::Heartbeat {
            state: DeviceState::Fault.report_value(),
        })).unwrap();
        queued.handle.push(heartbeat);
        assert_eq!(queued.handle.urgent_queue_len(), 1);
        assert_eq!(queued.handle.safety_push_coalesced(), 10_000);
        let control = queued.handle.safety.take_control().unwrap();
        assert_eq!(control.stop_count, 10_001);
        let HostCmd::Push(frame) = control.cmd else { panic!("expected the retained fault") };
        assert_eq!(frame.cmd, CMD_STATE, "a heartbeat must retain the STATE reason");
        queued.handle.safety.complete_stops_count(control.stop_count);
        let safety = queued.handle.safety.state.lock().unwrap();
        assert_eq!(safety.pending_stops, 0);
        assert!(safety.generation_before_pending_stops.is_none());
    }

    #[test]
    fn commands_arriving_during_coalesced_stops_keep_the_pre_stop_generation() {
        let mut queued = queued_host();
        queued.handle.set_link(false).unwrap();
        queued.handle.set_link(false).unwrap();
        queued.handle.push(state_frame(DeviceState::Fault, REASON_NO_ENCODER_FB));
        queued.handle.enqueue(HostCmd::SaveFlash(oneshot::channel().0)).unwrap();
        assert_eq!(queued.normal.try_recv().unwrap().generation, 0);
        while let Some(stop) = queued.handle.safety.take_control() {
            queued.handle.safety.complete_stops_count(stop.stop_count);
        }
        queued.handle.enqueue(HostCmd::SaveFlash(oneshot::channel().0)).unwrap();
        assert_eq!(queued.normal.try_recv().unwrap().generation, queued.handle.safety.generation());
    }

    #[test]
    fn closed_host_reports_not_connected_without_advancing_safety() {
        let handle = spawn_for_tests();
        assert_eq!(handle.enqueue(stop_command()).unwrap_err().code, errors::NOT_CONNECTED);
        assert_eq!(handle.safety.generation(), 0);
        assert_eq!(handle.set_link(false).unwrap_err().code, errors::NOT_CONNECTED);
    }

    #[test]
    fn fault_reason_is_handled_before_a_later_link_loss() {
        let queued = queued_host();
        queued.handle.push(state_frame(DeviceState::Fault, REASON_LIFT_STALL));
        queued.handle.set_link(false).unwrap();
        let first = queued.handle.safety.take_control().unwrap();
        let second = queued.handle.safety.take_control().unwrap();
        assert!(matches!(first.cmd, HostCmd::Push(_)));
        assert!(matches!(second.cmd, HostCmd::LinkUp(false)));
        queued.handle.safety.complete_stops_count(first.stop_count + second.stop_count);
        assert_eq!(queued.handle.safety.state.lock().unwrap().pending_stops, 0);
    }

    #[tokio::test]
    async fn telemetry_flushes_while_the_push_lane_stays_busy() {
        let client = Arc::new(Client::new(session::RetryPolicy::default(), false));
        let (bus, mut events) = broadcast::channel(128);
        let metrics = Arc::new(Metrics::default());
        let host = spawn(
            client,
            Arc::new(Mutex::new(DeviceRuntime::new())),
            bus,
            metrics.clone(),
            ModelTable { model: "test".into(), business_type: "test".into(), params: Vec::new() },
            Arc::new(Gate::from_rules(Vec::new())),
            PathBuf::new(),
            "test".into(),
            Vec::new(),
            Arc::new(RwLock::new(Performance { telemetry_batch_ms: 10, ..Default::default() })),
            Arc::new(Maps::default()),
            Arc::new(RwLock::new(Arc::new(ActiveProfile::generic_v1_2()))),
        );
        let telemetry = protocol::Telemetry { ch: 2, ts_ms: 1, values: vec![1.0] };
        let frame = Frame::device(CMD_TELEMETRY, telemetry.encode().unwrap()).unwrap();
        let until = Instant::now() + Duration::from_millis(80);
        while Instant::now() < until {
            for _ in 0..64 {
                host.push(frame.clone());
            }
            tokio::task::yield_now().await;
        }
        host.status().await.unwrap();
        assert!(metrics.telemetry_samples.load(Ordering::Relaxed) > 0, "a busy push lane must not starve flushing");
        while let Ok(event) = events.try_recv() {
            if let ServerEvent::Telemetry { samples, .. } = event {
                assert!(samples.len() <= TELEMETRY_BATCH_CAPACITY);
            }
        }
        assert!(host.push_queue_len() <= host.push_queue_capacity());
    }

    /// Soft timeouts must not look like a latched estop: `0x07` leaves the device `IDLE` and
    /// needs no `ESTOP_RESET`, while explicit estops and the `0x10..0x12` faults stay latched.
    #[test]
    fn soft_watchdog_is_not_an_estop_but_faults_are() {
        assert!(!is_estop_reason(REASON_LINK_WATCHDOG));
        assert!(!is_estop_reason(0x09), "IDLE command timeout is not a fault latch");
        for reason in [
            REASON_HOST_ESTOP,
            REASON_LOCAL_ESTOP,
            REASON_NO_ENCODER_FB,
            REASON_LIFT_STALL,
            REASON_LIFT_SOFT_LIMIT,
        ] {
            assert!(is_estop_reason(reason), "0x{reason:02X} must raise the estop bar");
        }
    }

    #[test]
    fn telemetry_timestamp_wraps_into_a_monotonic_timeline() {
        // Normal forward ticks keep wrap = 0.
        let (t, w, last) = unwrap_tick(1000, 0, 1200);
        assert_eq!((t, w, last), (1200, 0, 1200));
        // A small backwards jitter is not a wrap.
        let (t, w, _) = unwrap_tick(1200, 0, 1190);
        assert_eq!((t, w), (1190, 0));
        // Crossing u32::MAX adds exactly one 2^32 epoch.
        let (t, w, last) = unwrap_tick(0xFFFF_FF00, 0, 0x0000_0100);
        assert_eq!(w, 1);
        assert_eq!(t, (1u64 << 32) + 0x100);
        assert_eq!(last, 0x100);
        // A second wrap keeps counting.
        let (t, w, _) = unwrap_tick(0xFFFF_FFF0, w, 0x20);
        assert_eq!(w, 2);
        assert_eq!(t, (2u64 << 32) + 0x20);
    }
}
