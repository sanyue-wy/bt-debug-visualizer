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
use protocol::{Frame, CMD_CALIB_DONE, CMD_ESTOP, CMD_TELEMETRY};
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
use tokio::sync::{broadcast, mpsc, oneshot};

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
    FlushTelemetry,
    Tick,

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

/// Cloneable handle used by the server, pipeline and watchdog.
#[derive(Clone)]
pub struct HostHandle {
    tx: mpsc::UnboundedSender<HostCmd>,
    last_rx_ms: Arc<AtomicU64>,
    link_up: Arc<std::sync::atomic::AtomicBool>,
    info: Arc<HostInfo>,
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
    async fn ask(&self, make: impl FnOnce(oneshot::Sender<HostResult>) -> HostCmd) -> HostResult {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(make(tx)).is_err() {
            return Err(OpsError::new(errors::NOT_CONNECTED, "会话服务已停止"));
        }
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

    pub fn push(&self, frame: Frame) {
        let _ = self.tx.send(HostCmd::Push(frame));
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

    pub fn set_link(&self, up: bool) {
        self.link_up.store(up, Ordering::Relaxed);
        let _ = self.tx.send(HostCmd::LinkUp(up));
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
    last_rx_ms: Arc<AtomicU64>,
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
        let a = self.device.clone();
        let b = self.device.clone();
        let ma = self.metrics.clone();
        let mb = self.metrics.clone();
        (
            Box::new(move |w: &[u8]| {
                tracing::debug!(target: "wire", dir = "tx", hex = %hex(w), len = w.len(), "frame");
                let out = a.lock().unwrap().write(w).map_err(|e| e.to_string());
                // Count only bytes that actually reached the link, so `/metrics` (AC-23) shows
                // real TX volume; `bytes_rx` is counted in the pipeline for the same reason.
                if out.is_ok() {
                    Metrics::inc(&ma.bytes_tx, w.len() as u64);
                }
                out
            }) as WireSender,
            Box::new(move |w: &[u8]| {
                tracing::debug!(target: "wire", dir = "tx", hex = %hex(w), len = w.len(), "frame");
                let out = b.lock().unwrap().write(w).map_err(|e| e.to_string());
                if out.is_ok() {
                    Metrics::inc(&mb.bytes_tx, w.len() as u64);
                }
                out
            }) as WireSender,
        )
    }

    fn mark_rx(&self) {
        self.last_rx_ms.store(now_ms(), Ordering::Relaxed);
    }

    fn emit(&self, event: ServerEvent) {
        let _ = self.bus.send(event);
    }

    /// The `0x31` write path (contract §4 rule 3): highest priority at the transport, so an estop
    /// never waits behind queued motion frames.
    fn estop_sender(&self) -> impl FnMut(&[u8]) -> Result<(), String> {
        let dev = self.device.clone();
        let metrics = self.metrics.clone();
        move |w: &[u8]| {
            tracing::debug!(target: "wire", dir = "tx", estop = true, hex = %hex(w), len = w.len(), "frame");
            let out = dev.lock().unwrap().write_estop(w).map_err(|e| e.to_string());
            if out.is_ok() {
                Metrics::inc(&metrics.bytes_tx, w.len() as u64);
            }
            out
        }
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
            let Some(run) = self.autotune.as_mut() else { return };
            if run.pending.is_empty() {
                return;
            }
            let commands = std::mem::take(&mut run.pending);
            for cmd in commands {
                let accepted = self.exec_tune_command(&cmd).await;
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
            match store::load(&pair, store::SCHEMA_VERSION, None) {
                Ok(outcome) => match outcome.payload.map(serde_json::from_value::<ParamSet>) {
                    Some(Ok(set)) => {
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
                    Some(Err(e)) => {
                        tracing::error!(target: "audit", path = %dir.display(), "parameter set payload invalid: {e}")
                    }
                    None => {}
                },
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
        self.mark_rx();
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

/// `CMD_STATE` reason codes that mean a **latched** stop: an explicit estop (host `0x31` or the
/// local PB12 button) or a fault (`0x10..0x12`). Any of them raises the frontend estop bar with
/// `source = "device"`, because motion stays refused until `ESTOP_RESET = 1`.
///
/// `0x07` (link watchdog / motion timeout) is deliberately **not** here: the current firmware
/// treats it as a soft stop — the device goes `IDLE` without latching anything, so it must not be
/// shown as an estop that needs a reset. The state/reason banner still reports it.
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
    let (tx, mut rx) = mpsc::unbounded_channel();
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
        last_rx_ms: last_rx_ms.clone(),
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

    // 50 ms telemetry batching (appendix A §5.4): the actor drains its buffer on a timer.
    let flush_tx = tx.clone();
    tokio::spawn(async move {
        loop {
            let ms = perf.read().map(|p| p.telemetry_batch_ms).unwrap_or(50).clamp(10, 1000);
            tokio::time::sleep(Duration::from_millis(ms)).await;
            if flush_tx.send(HostCmd::FlushTelemetry).is_err() {
                break;
            }
        }
    });
    let tick_tx = tx.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if tick_tx.send(HostCmd::Tick).is_err() {
                break;
            }
        }
    });

    tokio::spawn(async move {
        // Commands pulled out of the channel to let a `0x31` estop jump ahead of them. They keep
        // their relative order and run immediately after the stop.
        let mut deferred: std::collections::VecDeque<HostCmd> = std::collections::VecDeque::new();
        loop {
            let cmd = match deferred.pop_front() {
                Some(cmd) => cmd,
                None => match rx.recv().await {
                    Some(cmd) => cmd,
                    None => break,
                },
            };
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
                    actor.handle_push(frame);
                }
                HostCmd::LinkUp(up) => {
                    if !up {
                        actor.session.state = DeviceState::Disconnected;
                        actor.session.hello = None;
                        if let Ok(mut rt) = actor.device.lock() {
                            rt.sm.on_link_lost();
                        }
                        actor.last_state = DeviceState::Disconnected;
                    }
                    actor.mark_rx();
                }
                // ---- v1.3 actions (contract §2) -----------------------------------------
                // Every one of these runs here, on the actor thread, so a motion command can
                // never overlap another device request. The capability gate is not re-checked
                // here: `Session` consults `caps_allow` at the single send point (rule 1).
                HostCmd::Estop { source, reply } => {
                    // Contract §4 rule 3: the stop must not sit behind commands that have not
                    // started. Queued **motion** commands are *discarded*, not replayed: replaying
                    // them would start the car again right after the operator asked it to stop.
                    // Each dropped caller gets an explicit rejection so no UI request is left
                    // waiting; read-only requests are kept in order and run after the stop.
                    fn keep(cmd: HostCmd, out: &mut std::collections::VecDeque<HostCmd>) {
                        match cmd {
                            HostCmd::MotorCtrl { reply, .. }
                            | HostCmd::ServoCtrl { reply, .. }
                            | HostCmd::ChassisMove { reply, .. } => {
                                let _ = reply.send(Err(OpsError::new(
                                    errors::DEVICE_BUSY,
                                    "急停已执行：排队中的运动指令被丢弃".to_string(),
                                )));
                            }
                            other => out.push_back(other),
                        }
                    }
                    let mut kept = std::collections::VecDeque::new();
                    while let Some(c) = deferred.pop_front() {
                        keep(c, &mut kept);
                    }
                    deferred = kept;
                    while let Ok(next) = rx.try_recv() {
                        keep(next, &mut deferred);
                    }
                    let mut es = actor.estop_sender();
                    let result = actor.session.estop(&mut es).await;
                    let out = actor.finish_action(source, CMD_ESTOP, result);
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
                HostCmd::FlushTelemetry => {
                    actor.flush_telemetry();
                    actor.pump_autotune().await;
                }
                HostCmd::Tick => {
                    actor.tick();
                    // Deadlines first (the tuner's step hold / settle window), then the
                    // dual-speed keepalive PING, whose cadence is independent of action ACKs.
                    if actor.autotune.is_some() {
                        if let Some(run) = actor.autotune.as_mut() {
                            // The tuner's clock must match the samples it is fed: telemetry carries the device's
                            // 32-bit uptime millis, not the host's epoch millis. Using `now_ms()`
                            // here made every sample look older than the step start, so the fit
                            // never saw a response ("样本不足"). `telemetry_tick` is that same
                            // device clock, unwrapped.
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
                }
            }
        }
    });

    HostHandle { tx, last_rx_ms, link_up, info }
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
    let (tx, rx) = mpsc::unbounded_channel();
    drop(rx);
    let table = ModelTable { model: "test".into(), business_type: "test".into(), params: Vec::new() };
    HostHandle {
        tx,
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
    use super::{is_estop_reason, unwrap_tick};
    use protocol::{
        REASON_HOST_ESTOP, REASON_LIFT_SOFT_LIMIT, REASON_LIFT_STALL, REASON_LINK_WATCHDOG,
        REASON_LOCAL_ESTOP, REASON_NO_ENCODER_FB,
    };

    /// Soft timeouts must not look like a latched estop: `0x07` leaves the device `IDLE` and
    /// needs no `ESTOP_RESET`, while explicit estops and the `0x10..0x12` faults stay latched.
    #[test]
    fn soft_watchdog_is_not_an_estop_but_faults_are() {
        assert!(!is_estop_reason(REASON_LINK_WATCHDOG));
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
