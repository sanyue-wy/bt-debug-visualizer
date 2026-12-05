//! Download orchestration: HELLO, single write + readback, group download with partial effect,
//! full readback, report rate, calibration and flash save (R12, R25, R33; AC-13–AC-16, AC-19,
//! AC-25, AC-26, AC-41, AC-42, AC-44).
//!
//! The partial-effect rules (appendix A §4, AGENT_PROMPT §3.7):
//! - a host write changes the device RAM value only when the device answers `Accepted`;
//! - the local value follows the **readback**, never the request;
//! - timeout / reject / link loss leave both sides unchanged and are recorded as "未生效";
//! - a group stops at the first failure (the earlier items stay effective) and never re-sends
//!   the items that already succeeded;
//! - only a fully applied group whose readback matches bumps the parameter-set version.

use crate::assoc::{CallReport, Client, ClientError, RequestClass, RetryPolicy};
use crate::paramset::{is_trigger_param, ChangeEntry, ChangeResult, ParamSet};
use device::DeviceState;
use gate::Gate;
use pdef::{Access, ActiveProfile, DType, LimitRange, ModelTable, ParamMeta, TelemetryFieldKind};
use protocol::{
    encode_chassis_move, encode_estop, encode_get, encode_list_request, encode_motor_ctrl,
    encode_pset_version, encode_report_rate, encode_servo_ctrl, encode_set, encode_zero_calib,
    parse_chassis_move_response, parse_get_response, parse_list_response, parse_motor_ctrl_response,
    parse_report_rate, parse_servo_ctrl_response, parse_set_response, ChassisMove, Frame, HelloCaps,
    HelloInfo, MotorCtrl, ParamId, ResultCode, ServoCtrl, Telemetry, Value, ValueType, CMD_CHASSIS_MOVE,
    CMD_ESTOP, CMD_GET, CMD_HELLO, CMD_LIST, CMD_MOTOR_CTRL, CMD_PING, CMD_PSET_VERSION,
    CMD_REPORT_RATE, CMD_SAVE, CMD_SERVO_CTRL, CMD_SET, CMD_TELEMETRY, CMD_ZERO_CALIB, PROTO_VER_V1_3,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Highest protocol version this host speaks: `0x0100` = v1.2 appendix, `0x0103` = v1.3.
/// A device reporting anything above this is refused (1005); anything at or below is accepted,
/// and older devices simply get no `0x31..0x34` (see [`Session::supports_motion`]).
pub const SUPPORTED_PROTO_VER: u16 = PROTO_VER_V1_3;
/// HELLO `proto_ver` at or above this means the firmware de-duplicates actions by (cmd, seq).
pub const PROTO_ACTION_DEDUP: u16 = 0x0100;
/// AC-14 / R25: at most 16 parameters per group download.
pub const MAX_BATCH: usize = 16;
/// Servo debug module: fixed angle slots `SERVO1_ANGLE` … `SERVO8_ANGLE` in the pdef.
pub const MAX_SERVOS: u8 = 8;

/// `0x31`: gap between estop re-sends while no answer arrives (appendix A v1.3 §3).
pub const ESTOP_RETRY_MS: u64 = 100;
/// `0x31`: total transmissions, i.e. initial send + 4 re-sends.
pub const ESTOP_MAX_ATTEMPTS: u8 = 5;
/// v1.3 `CMD_PING` keepalive cadence when the car is idle (appendix A v1.3 §2 says 2000 ms).
///
/// Tightened to **700 ms** against the firmware: `Example_Car` runs a 1500 ms command-gap
/// watchdog that stops the car when no valid frame arrives. At 1000 ms a single lost PING left a
/// 2000 ms gap and the device stopped itself (`reason 0x07 通信超时保护停车`) between commands. At
/// 700 ms one lost PING still leaves only 1400 ms, inside the 1500 ms window, while the cadence
/// stays above the 400 ms motion rate and does not weaken the stop deadline.
pub const PING_INTERVAL_IDLE_MS: u32 = 700;
/// v1.3 `CMD_PING` keepalive cadence while an action is moving (appendix A v1.3 §2).
pub const PING_INTERVAL_MOTION_MS: u32 = 400;
/// One `CMD_PING` round-trip budget; a missing pong only skips that RTT sample.
pub const PING_TIMEOUT_MS: u64 = 500;
/// Samples kept per telemetry channel (frontend waveform + AutoTuner step response).
pub const TELEMETRY_WINDOW_CAP: usize = 512;

/// v1.3 telemetry channel numbers (WS contract §1, appendix A v1.3 §4).
pub const TELEM_CH_DIAG: u8 = 0x10; // 实测速度 measured_v_mmps (chassis motion)
pub const TELEM_CH_MOTOR: u8 = 0x11; // 电机 实测
pub const TELEM_CH_SERVO: u8 = 0x12; // 舵机/升降 servo_cur_deg

/// Dual-speed `CMD_PING` scheduler.
///
/// Deliberately its **own** clock: the watchdog feed and the pure RTT share one PING, but this
/// timer never merges with an action's ACK wait (appendix A v1.3 §2). The action layer only
/// *reads* [`Keepalive::last_rtt_ms`]; it never touches the schedule.
#[derive(Debug, Clone, Default)]
pub struct Keepalive {
    /// `true` while a non-stop motion action is in flight → 400 ms cadence, else 700 ms.
    pub motion: bool,
    /// Pure `PING` round trip of the most recent answered keepalive.
    pub last_rtt_ms: Option<u64>,
    next_due: Option<Instant>,
}

impl Keepalive {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current cadence: idle 700 ms, motion 400 ms.
    pub fn interval_ms(&self) -> u32 {
        if self.motion {
            PING_INTERVAL_MOTION_MS
        } else {
            PING_INTERVAL_IDLE_MS
        }
    }

    /// A PING is due once the schedule is armed and its deadline has passed.
    pub fn is_due(&self, now: Instant) -> bool {
        self.next_due.is_some_and(|d| now >= d)
    }

    /// Switch cadence; a pending deadline is kept (the next [`Keepalive::schedule_after`] uses
    /// the new interval).
    pub fn set_motion(&mut self, active: bool) {
        self.motion = active;
    }

    /// Switch cadence and, when *entering* motion, re-arm the schedule with the motion period.
    ///
    /// The pending deadline was computed with the idle period; at 700 ms it is still shorter than
    /// the firmware's 1500 ms command-gap watchdog, so a short motion burst cannot be stopped
    /// before the first keepalive PING goes out.
    pub fn set_motion_at(&mut self, active: bool, now: Instant) {
        let entering = active && !self.motion;
        self.motion = active;
        if entering {
            self.next_due = Some(now + Duration::from_millis(self.interval_ms() as u64));
        }
    }

    /// Arm/restart the schedule one interval ahead of `now`.
    pub fn schedule_after(&mut self, now: Instant) {
        self.next_due = Some(now + Duration::from_millis(self.interval_ms() as u64));
    }

    /// One answered PING: record the RTT (the same PING also fed the firmware watchdog).
    pub fn on_pong(&mut self, rtt_ms: u64) {
        self.last_rtt_ms = Some(rtt_ms);
    }
}

/// One buffered `0x41` sample. `at` is the host ingest instant, used to correlate a sample with
/// an action's `t_ack` for the third latency segment.
#[derive(Debug, Clone)]
struct TelemetrySample {
    ts_ms: u32,
    at: Instant,
    values: Vec<f32>,
}

/// Parameter ID for a 1-based servo slot. The range is the UI/protocol contract; the pdef and
/// firmware decide which slots actually exist.
pub fn servo_param_id(index: u8) -> Option<String> {
    (1..=MAX_SERVOS).contains(&index).then(|| format!("SERVO{index}_ANGLE"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct OpsError {
    pub code: u16,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param_id: Option<String>,
}

impl OpsError {
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), param_id: None }
    }

    pub fn param(code: u16, id: &str, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), param_id: Some(id.to_string()) }
    }
}

fn client_error(e: ClientError) -> OpsError {
    OpsError::new(e.error_code().unwrap_or(0), e.to_string())
}

fn protocol_error(e: protocol::ProtocolError) -> OpsError {
    OpsError::new(e.code(), e.to_string())
}

/// Turn a `gate::motion` refusal into the WS error the UI shows. The code comes from the gate
/// layer itself (2002 downstream range / mode, 3002 gate violation), so the frontend table needs
/// no new entry (contract §4 铁律 5; 严禁新造码).
fn motion_refused(denied: gate::motion::MotionDenied) -> OpsError {
    OpsError::new(denied.code(), denied.to_string())
}

/// Failure modes of the single-item LIST sweep (appendix A v1.2 §7).
enum SweepError {
    Client(ClientError),
    /// The firmware does not implement the v1.2 LIST layout (first request rejected).
    Unsupported,
    Rejected(u16, ResultCode),
    Format,
    /// `total` changed between two replies of the same sweep.
    TotalChanged,
    IndexMismatch(u16),
}

impl SweepError {
    fn into_ops(self) -> OpsError {
        match self {
            SweepError::Client(e) => client_error(e),
            SweepError::Unsupported => OpsError::new(errors::UNSUPPORTED_PARAM, "设备不支持 LIST"),
            SweepError::Rejected(index, result) => OpsError::new(
                crate::assoc::result_error_code(result).unwrap_or(errors::ILLEGAL_VALUE),
                format!("LIST 第 {index} 项被拒绝（result {}）", result.byte()),
            ),
            SweepError::Format => OpsError::new(errors::L2_FRAME_FORMAT, "LIST 应答格式错误"),
            SweepError::TotalChanged => {
                OpsError::new(errors::L2_FRAME_FORMAT, "LIST total 不一致，重试后仍失败")
            }
            SweepError::IndexMismatch(index) => OpsError::new(
                errors::L2_FRAME_FORMAT,
                format!("LIST 第 {index} 项 index 与请求不一致"),
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteOutcome {
    pub param_id: String,
    pub requested: f64,
    pub previous: Option<f64>,
    /// Value now believed to be on the device (readback when available).
    pub device_value: Option<f64>,
    pub readback: Option<f64>,
    /// Readback matched, or an ACK-only pulse was accepted (readback is None; not completion).
    pub readback_ok: bool,
    pub result: ChangeResult,
    pub code: Option<u16>,
    pub message: String,
    pub elapsed_ms: u64,
}

impl WriteOutcome {
    fn ok(&self) -> bool {
        self.result == ChangeResult::Applied && self.readback_ok
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchOutcome {
    pub group: Option<String>,
    pub items: Vec<WriteOutcome>,
    pub applied: usize,
    pub failed: usize,
    pub partial: bool,
    pub stopped_at: Option<String>,
    pub version_bumped: bool,
    pub pset_version: u32,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServoOutcome {
    pub servos: Vec<WriteOutcome>,
    pub applied: usize,
    pub failed: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadOutcome {
    pub values: BTreeMap<String, f64>,
    /// Parameters flagged "非法" upstream (2001); their raw value is still present.
    pub illegal: Vec<String>,
    pub source: &'static str,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloReport {
    pub proto_ver: u16,
    pub state: DeviceState,
    pub uid: String,
    pub uid_valid: bool,
    pub fw_ver: u16,
    pub pset_ver: u32,
    pub rate: u8,
    /// v1.3 capability bitmap from the HELLO tail; `0` for v1.2 firmware and for every
    /// malformed tail (the host then stays on `generic_v1_2`).
    pub caps: u32,
    /// `device_model` from the HELLO tail; empty when the tail was absent or rejected.
    pub device_model: String,
    /// `true` when `caps`/`device_model` are the fallback rather than what the device sent.
    pub caps_fallback: bool,
    /// Why the tail was rejected (`None` when it decoded), for the audit log and the UI hint.
    pub caps_warning: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibReply {
    /// Device finished immediately.
    Done,
    /// Device answered `6 进行中`; the completion arrives as a 0x43 push (≤10 s).
    InProgress,
}

// ---------------------------------------------------------------------------
// v1.3 actions (0x31..0x34) — Wave 1 signature lock, implemented in Wave 2 (T2)
// ---------------------------------------------------------------------------

/// Three-segment latency of one action: `t_sent → t_ack → t_telem`.
///
/// The third segment is measured from the first telemetry sample whose `measured` magnitude
/// exceeds [`ActiveProfile::telem_motion_threshold`]; channels without a measurement field
/// leave it `None`. The pure `PING` RTT is kept separate — it is never mixed into these
/// timers (appendix A v1.3 §2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionLatency {
    pub sent_to_ack_ms: Option<u64>,
    pub ack_to_motion_ms: Option<u64>,
    pub sent_to_motion_ms: Option<u64>,
    /// Round trip of the `PING` that fed the watchdog around this action.
    pub ping_rtt_ms: Option<u64>,
}

/// `result` byte used when no answer arrived at all (no device value was transmitted).
pub const NO_RESULT_BYTE: u8 = 0xFF;

/// Outcome of one `0x31..0x34` action.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionOutcome {
    pub cmd: u8,
    pub seq: u8,
    /// Raw result byte (`0 = OK`, appendix A v1.3 §2).
    pub result: u8,
    pub ok: bool,
    /// `0x31` only: 1 = acknowledged first try, up to 5 (100 ms apart).
    pub attempts: u8,
    /// Non-idempotent action that was never acknowledged: it **may** have executed, so the
    /// host reports it as unknown instead of "未生效" and never re-sends (max_attempts = 1).
    pub unconfirmed: bool,
    /// `0x32`: which motor the device echoed back (present on `OutOfRange` too).
    pub motor_id: Option<u8>,
    pub mode: Option<u8>,
    /// `0x33`: the angle the firmware actually applied after its safety clamp.
    pub clamped_deg: Option<f32>,
    pub latency: ActionLatency,
    pub message: Option<String>,
}

impl ActionOutcome {
    /// The device acknowledged the action.
    pub fn accepted(cmd: u8, seq: u8, latency: ActionLatency) -> Self {
        Self {
            cmd,
            seq,
            result: ResultCode::Accepted.byte(),
            ok: true,
            attempts: 1,
            unconfirmed: false,
            motor_id: None,
            mode: None,
            clamped_deg: None,
            latency,
            message: None,
        }
    }

    /// The device answered, but refused (`OutOfRange`, `StateNotAllowed`, …).
    pub fn rejected(cmd: u8, seq: u8, result: ResultCode, message: impl Into<String>, latency: ActionLatency) -> Self {
        Self {
            cmd,
            seq,
            result: result.byte(),
            ok: false,
            attempts: 1,
            unconfirmed: false,
            motor_id: None,
            mode: None,
            clamped_deg: None,
            latency,
            message: Some(message.into()),
        }
    }

    /// Non-idempotent action that timed out: outcome unknown.
    pub fn unacknowledged(cmd: u8, seq: u8, latency: ActionLatency) -> Self {
        Self {
            cmd,
            seq,
            result: NO_RESULT_BYTE,
            ok: false,
            attempts: 1,
            unconfirmed: true,
            motor_id: None,
            mode: None,
            clamped_deg: None,
            latency,
            message: None,
        }
    }
}

/// Live telemetry subscription (`0x41`). The host keeps a window per channel; the device keeps
/// pushing at the rate set by `CMD_REPORT_RATE (0x20)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySubscription {
    /// Channels the UI asked for, in request order.
    pub channels: Vec<u8>,
    pub report_hz: u8,
    /// Monotonic id; a re-subscribe bumps it so stale samples can be discarded.
    pub epoch: u64,
}

pub struct Session {
    pub client: Arc<Client>,
    pub table: ModelTable,
    pub gate: Option<Arc<Gate>>,
    pub state: DeviceState,
    /// Last known device RAM values (from GET/LIST/SET readback).
    pub values: BTreeMap<String, f64>,
    pub illegal: HashSet<String>,
    pub hello: Option<HelloReport>,
    pub pset: Option<ParamSet>,
    /// Parameter-set version reported by the device in HELLO (0 = none).
    pub device_pset_ver: u32,
    pub report_hz: u8,
    /// v1.3 tail from the HELLO handshake. `HelloCaps::default()` (caps = 0, fallback) until a
    /// HELLO with a usable tail arrives, so every capability question fails closed.
    pub hello_caps: HelloCaps,
    /// Profile the session runs against: the device-model profile once matched, otherwise
    /// [`ActiveProfile::generic_v1_2`]. Wave 3 fills this from the matched profile.
    pub profile: ActiveProfile,
    /// Host-side `0x41` window: one bounded deque per channel, written on the push path and
    /// read by [`Session::telemetry_window`].
    telemetry: HashMap<u8, VecDeque<TelemetrySample>>,
    /// Subscription epoch; bumped by [`Session::subscribe_telemetry`] so stale samples drop.
    telemetry_epoch: u64,
    /// Dual-speed `PING` scheduler (watchdog + pure RTT), kept apart from action ACK timing.
    pub keepalive: Keepalive,
}

impl Session {
    pub fn new(client: Arc<Client>, table: ModelTable, gate: Option<Arc<Gate>>) -> Self {
        Self {
            client,
            table,
            gate,
            state: DeviceState::Disconnected,
            values: BTreeMap::new(),
            illegal: HashSet::new(),
            hello: None,
            pset: None,
            device_pset_ver: 0,
            report_hz: 50,
            hello_caps: HelloCaps::default(),
            profile: ActiveProfile::generic_v1_2(),
            telemetry: HashMap::new(),
            telemetry_epoch: 0,
            keepalive: Keepalive::new(),
        }
    }

    /// May the host send `cmd` to *this* device? Consulted at the single send point so a v1.2
    /// device (or one whose tail was rejected) can never receive `0x31..0x34`.
    pub fn supports(&self, cmd: u8) -> bool {
        self.hello_caps.supports_command(cmd)
    }

    /// `true` when the device advertises at least one motion command (`0x32..0x34`).
    pub fn supports_motion(&self) -> bool {
        [CMD_MOTOR_CTRL, CMD_SERVO_CTRL, CMD_CHASSIS_MOVE].iter().any(|cmd| self.supports(*cmd))
    }

    pub fn param(&self, id: &str) -> Result<&ParamMeta, OpsError> {
        self.table
            .params
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| OpsError::param(errors::UNSUPPORTED_PARAM, id, format!("参数 {id} 不在参数表中")))
    }

    /// Build the value map used by gate `compare` rules.
    fn gate_values(&self) -> HashMap<String, f64> {
        self.values.iter().map(|(k, v)| (k.clone(), *v)).collect()
    }

    fn check_write(&self, id: &str, value: f64, wire: Option<ValueType>) -> Result<&ParamMeta, OpsError> {
        let req = validate::WriteRequest {
            param_id: id,
            value,
            wire_type: wire,
            state: self.state,
            current: self.values.get(id).copied(),
            values: &self.gate_values(),
        };
        validate::check_write(&self.table, self.gate.as_deref(), &req).map_err(|v| OpsError {
            code: v.code,
            message: v.message,
            param_id: Some(v.param_id),
        })
    }

    fn check_upstream(&mut self, id: &str, value: f64) {
        let values = self.gate_values();
        let check = validate::check_upstream(
            &self.table,
            self.gate.as_deref(),
            id,
            value,
            self.state,
            &values,
        );
        if check.illegal {
            self.illegal.insert(id.to_string());
            if let Some(v) = check.marker() {
                tracing::warn!(
                    target: "audit",
                    code = v.code,
                    param = id,
                    value,
                    "upstream value marked illegal and passed through: {}",
                    v.message
                );
            }
        } else {
            self.illegal.remove(id);
        }
    }

    /// HELLO handshake and identity/version bookkeeping.
    pub async fn hello<F>(&mut self, send: &mut F) -> Result<HelloReport, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let frame = self
            .client
            .call(CMD_HELLO, Vec::new(), RequestClass::Read, &mut *send)
            .await
            .map_err(client_error)?;
        if let Some(code) = crate::assoc::result_error_code(frame.result.unwrap_or(ResultCode::Busy)) {
            return Err(OpsError::new(code, format!("HELLO 被拒绝（result {:?}）", frame.result)));
        }
        // v1.3 keeps the 22 v1.2 payload bytes untouched and appends `caps | model_len | model`.
        // A rejected tail is a warning, never a refusal: it just means no motion commands.
        let (info, caps) =
            HelloInfo::decode_with_tail(&frame).map_err(|e| OpsError::new(e.code(), format!("HELLO 格式错误: {e}")))?;
        if info.proto_ver > SUPPORTED_PROTO_VER {
            return Err(OpsError::new(
                errors::PROTOCOL_VERSION_MISMATCH,
                format!("协议版本不匹配：设备 {:#06x}，上位机最高支持 {SUPPORTED_PROTO_VER:#06x}", info.proto_ver),
            ));
        }
        // Plan A vs plan B is decided by proto_ver only (never fw_ver): appendix A v1.2 §6.
        let dedup = info.proto_ver >= PROTO_ACTION_DEDUP;
        self.client.set_action_dedup(dedup);
        if !dedup {
            tracing::warn!(
                target: "audit",
                proto_ver = format_args!("{:#06x}", info.proto_ver),
                "firmware does not de-duplicate actions; actions will not be retried (plan B)"
            );
        }
        let (state, err) = DeviceState::from_report(info.state);
        if let Some(e) = err {
            tracing::error!(
                target: "audit",
                code = e.code,
                "undefined device state {} treated as fault (2006)",
                info.state
            );
        }
        let uid = protocol::uid_hex(&info.uid);
        let uid_valid = protocol::uid_is_valid(&info.uid);
        if let Some(warning) = caps.warning {
            tracing::warn!(
                target: "audit",
                proto_ver = format_args!("{:#06x}", info.proto_ver),
                "HELLO 尾部不可用（{warning}）；按 caps=0 回退 generic_v1_2，连接继续"
            );
        } else if info.proto_ver >= PROTO_VER_V1_3 {
            tracing::info!(
                target: "audit",
                caps = format_args!("{:#010x}", caps.caps),
                device_model = %caps.device_model,
                "HELLO v1.3 尾部已解析"
            );
        }
        self.state = state;
        self.device_pset_ver = info.pset_ver;
        self.report_hz = info.rate;
        let caps_warning = caps.warning.map(|w| w.to_string());
        let caps_fallback = caps.is_fallback();
        self.hello_caps = caps.clone();
        let report = HelloReport {
            proto_ver: info.proto_ver,
            state,
            uid,
            uid_valid,
            fw_ver: info.fw_ver,
            pset_ver: info.pset_ver,
            rate: info.rate,
            caps: caps.caps,
            device_model: caps.device_model,
            caps_fallback,
            caps_warning,
        };
        self.hello = Some(report.clone());
        Ok(report)
    }

    fn decode_value(&mut self, id: &str, value: Value) -> f64 {
        let raw = value.as_f64();
        if is_trigger_param(id) {
            // A sampled pulse level is not a reusable parameter target. Old retained values
            // are unsafe too, including when a device reports an activated latch by LIST.
            self.values.remove(id);
            if let Some(pset) = self.pset.as_mut() {
                pset.values.remove(id);
            }
        } else {
            self.values.insert(id.to_string(), raw);
        }
        self.check_upstream(id, raw);
        raw
    }

    /// GET one parameter.
    pub async fn read_param<F>(&mut self, id: &str, send: &mut F) -> Result<f64, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let pid = ParamId::new(id).map_err(protocol_error)?;
        let frame = self
            .client
            .call(CMD_GET, encode_get(&pid), RequestClass::Read, &mut *send)
            .await
            .map_err(client_error)?;
        let (rid, value) = self.expect_value(frame, id)?;
        Ok(self.decode_value(rid.as_str(), value))
    }

    fn expect_value(&self, frame: Frame, id: &str) -> Result<(ParamId, Value), OpsError> {
        if let Some(result) = frame.result {
            if result != ResultCode::Accepted {
                let code = crate::assoc::result_error_code(result).unwrap_or(errors::ILLEGAL_VALUE);
                return Err(OpsError::param(code, id, format!("设备拒绝：result {}", result.byte())));
            }
        }
        parse_get_response(&frame.payload).map_err(|e| OpsError::param(e.code(), id, e.to_string()))
    }

    /// Read the whole set by sweeping LIST index 0..total-1 (one item per request, appendix A
    /// v1.2 §7). A firmware that rejects the first LIST request falls back to per-parameter GET;
    /// an inconsistent `total` restarts the sweep once and then fails with 1007.
    pub async fn read_all<F>(&mut self, send: &mut F) -> Result<ReadOutcome, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let started = Instant::now();
        let mut source = "list";
        let mut seen: HashSet<String> = HashSet::new();
        let mut list_used = false;
        for attempt in 0..2u8 {
            match self.list_sweep(send).await {
                Ok(ids) => {
                    seen = ids;
                    list_used = true;
                    break;
                }
                Err(SweepError::Unsupported) => {
                    tracing::info!(
                        target: "audit",
                        "LIST not supported by firmware; falling back to GET"
                    );
                    break;
                }
                Err(SweepError::Client(ClientError::LinkDown)) => {
                    return Err(client_error(ClientError::LinkDown));
                }
                Err(SweepError::Client(e)) => {
                    tracing::info!(target: "audit", "LIST failed ({}); falling back to GET", e);
                    break;
                }
                Err(SweepError::TotalChanged) if attempt == 0 => {
                    tracing::warn!(
                        target: "audit",
                        "LIST total changed during the sweep; restarting once from index 0"
                    );
                    continue;
                }
                Err(e) => return Err(e.into_ops()),
            }
        }
        if !list_used {
            source = "get";
            self.read_all_by_get(send).await?;
            seen.extend(self.table.params.iter().map(|p| p.id.clone()));
        }
        // Any table row missing from the LIST answer is fetched individually so readback diffs
        // never treat unknown values as "only local" (degraded path, `list+get`).
        let missing: Vec<String> = self
            .table
            .params
            .iter()
            .filter(|p| !seen.contains(&p.id))
            .map(|p| p.id.clone())
            .collect();
        if !missing.is_empty() {
            source = if seen.is_empty() { "get" } else { "list+get" };
            for id in missing {
                match self.read_param(&id, send).await {
                    Ok(_) => {}
                    Err(e) if e.code == errors::UNSUPPORTED_PARAM => {
                        tracing::info!(target: "audit", param = %id, "firmware does not implement this table row; skipped");
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(ReadOutcome {
            values: self.values.clone(),
            illegal: self.illegal.iter().cloned().collect(),
            source,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// LIST sweep: index 0 gives `total`; every further item is requested serially. A reply whose
    /// index does not match the request is discarded and re-requested (treated as a timeout).
    async fn list_sweep<F>(&mut self, send: &mut F) -> Result<HashSet<String>, SweepError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let mut seen = HashSet::new();
        let mut total: Option<u16> = None;
        let mut index: u16 = 0;
        let mut mismatches = 0u8;
        loop {
            let frame = self
                .client
                .call(CMD_LIST, encode_list_request(index), RequestClass::Read, &mut *send)
                .await
                .map_err(SweepError::Client)?;
            let result = frame.result.unwrap_or(ResultCode::Busy);
            if result != ResultCode::Accepted {
                if total.is_none() {
                    return Err(SweepError::Unsupported);
                }
                return Err(SweepError::Rejected(index, result));
            }
            let item = parse_list_response(&frame.payload).map_err(|_| SweepError::Format)?;
            match total {
                Some(t) if item.total != t => return Err(SweepError::TotalChanged),
                Some(_) => {}
                None => {
                    total = Some(item.total);
                    if item.total == 0 {
                        return Ok(seen);
                    }
                }
            }
            if item.index != index {
                mismatches += 1;
                if mismatches >= 2 {
                    return Err(SweepError::IndexMismatch(index));
                }
                tracing::debug!(
                    target: "audit",
                    requested = index,
                    answered = item.index,
                    "LIST index mismatch; discarding the reply and re-requesting"
                );
                continue;
            }
            seen.insert(item.id.as_str().to_string());
            self.decode_value(item.id.as_str(), item.value);
            if index + 1 >= total.unwrap() {
                return Ok(seen);
            }
            index += 1;
            mismatches = 0;
        }
    }

    async fn read_all_by_get<F>(&mut self, send: &mut F) -> Result<(), OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let ids: Vec<String> = self.table.params.iter().map(|p| p.id.clone()).collect();
        for id in ids {
            match self.read_param(&id, send).await {
                Ok(_) => {}
                // A host table may list optional/overlay rows a given firmware does not implement
                // (e.g. servo slots that are not wired). That must not abort the full read.
                Err(e) if e.code == errors::UNSUPPORTED_PARAM => {
                    tracing::info!(target: "audit", param = %id, "firmware does not implement this table row; skipped");
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Single write: validate → SET → readback → record. Known pulses are ACK-only actions:
    /// never retry or retain them, and an ACK does not establish physical completion.
    pub async fn write_param<F1, F2>(
        &mut self,
        id: &str,
        value: f64,
        send: &mut F1,
        read_send: &mut F2,
    ) -> Result<WriteOutcome, OpsError>
    where
        F1: FnMut(&[u8]) -> Result<(), String>,
        F2: FnMut(&[u8]) -> Result<(), String>,
    {
        let started = Instant::now();
        let meta = self.check_write(id, value, None)?.clone();
        let wire = crate::paramset::wire_type_for(meta.dtype)
            .ok_or_else(|| OpsError::param(errors::ILLEGAL_VALUE, id, "该数据类型无法通过 L2 下发"))?;
        let encoded = Value::from_f64_for_type(wire, value)
            .map_err(|e| OpsError::param(errors::ILLEGAL_VALUE, id, e.to_string()))?;
        let pid = ParamId::new(id).map_err(protocol_error)?;
        let trigger = is_trigger_param(id);
        if trigger {
            // A previous host may have retained an activated pulse. It is neither a target
            // to restore nor evidence that this invocation ran.
            self.values.remove(id);
            if let Some(pset) = self.pset.as_mut() {
                pset.values.remove(id);
            }
        }
        let previous = self.pset.as_ref().and_then(|p| p.value(id)).or_else(|| self.values.get(id).copied());

        let response = if trigger {
            // Like motion, a lost ACK must never replay a side effect, even when HELLO
            // advertises generic action de-duplication. Retain the configured ACK timeout.
            let policy = RetryPolicy { max_attempts: 1, ..self.client.policy() };
            self.client
                .call_with_policy(CMD_SET, encode_set(&pid, encoded), RequestClass::Action, policy, &mut *send)
                .await
                .result
        } else {
            self.client.call(CMD_SET, encode_set(&pid, encoded), RequestClass::Write, &mut *send).await
        };

        let mut outcome = match response {
            Ok(frame) => match frame.result.unwrap_or(ResultCode::Busy) {
                ResultCode::Accepted if trigger => WriteOutcome {
                    param_id: id.to_string(),
                    requested: value,
                    previous,
                    device_value: None,
                    readback: None,
                    readback_ok: true,
                    result: ChangeResult::Applied,
                    code: None,
                    message: "设备已接收触发请求（仅 ACK，不表示复位/对零已完成）；请检查设备状态".into(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                },
                ResultCode::Accepted => {
                    let readback = self.read_param(id, read_send).await.ok();
                    let readback_ok = readback.map(|r| same_value(meta.dtype, value, r)).unwrap_or(false);
                    WriteOutcome {
                        param_id: id.to_string(),
                        requested: value,
                        previous,
                        device_value: readback.or_else(|| self.values.get(id).copied()),
                        readback,
                        readback_ok,
                        result: if readback_ok { ChangeResult::Applied } else { ChangeResult::ReadbackMismatch },
                        code: None,
                        message: if readback_ok {
                            "已下发并回读一致".into()
                        } else {
                            "设备已接受，但回读与请求不一致（以设备值为准）".into()
                        },
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    }
                }
                other => {
                    let code = other.error_code();
                    WriteOutcome {
                        param_id: id.to_string(),
                        requested: value,
                        previous,
                        device_value: self.values.get(id).copied(),
                        readback: None,
                        readback_ok: false,
                        result: ChangeResult::Rejected,
                        code,
                        message: format!("设备拒绝：result {}（{}）", other.byte(), other.label()),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    }
                }
            },
            Err(e) => WriteOutcome {
                param_id: id.to_string(),
                requested: value,
                previous,
                device_value: self.values.get(id).copied(),
                readback: None,
                readback_ok: false,
                result: ChangeResult::Timeout,
                code: e.error_code(),
                message: if trigger && matches!(e, ClientError::Timeout { .. } | ClientError::OutcomeUnknown { .. }) {
                    "触发请求应答超时，执行结果未知；未自动重试，请检查设备状态后再操作".into()
                } else {
                    e.to_string()
                },
                elapsed_ms: started.elapsed().as_millis() as u64,
            },
        };
        outcome.elapsed_ms = started.elapsed().as_millis() as u64;

        // Only retained values follow readback; a pulse lives in the audit log, not values.
        if !trigger && outcome.readback_ok {
            if let Some(pset) = self.pset.as_mut() {
                pset.set_value(&meta, outcome.readback.unwrap_or(value), now_ms());
            }
        }
        if outcome.result != ChangeResult::Applied || !outcome.readback_ok {
            tracing::warn!(
                target: "audit",
                code = outcome.code,
                param = id,
                requested = value,
                readback = outcome.readback,
                message = %outcome.message,
                "write not confirmed"
            );
        }
        if let Some(pset) = self.pset.as_mut() {
            pset.record(ChangeEntry {
                at_ms: now_ms(),
                param_id: id.to_string(),
                old_value: previous,
                new_value: value,
                result: outcome.result.clone(),
                code: outcome.code,
                batch: None,
            });
        }
        Ok(outcome)
    }

    /// Group download (AC-14, R25): ≤16 retained values; known pulses are always omitted.
    /// Stop at the first failure, never resend the successful prefix; bump the version only
    /// when a nonempty retained group applied and read back equal.
    pub async fn write_group<F1, F2>(
        &mut self,
        group: &str,
        values: &BTreeMap<String, f64>,
        send: &mut F1,
        read_send: &mut F2,
    ) -> Result<BatchOutcome, OpsError>
    where
        F1: FnMut(&[u8]) -> Result<(), String>,
        F2: FnMut(&[u8]) -> Result<(), String>,
    {
        let ordered = self.table_order(values);
        if ordered.len() > MAX_BATCH {
            return Err(OpsError::new(
                errors::DOWNSTREAM_OUT_OF_RANGE,
                format!("一次最多下发 {MAX_BATCH} 项，当前 {} 项", ordered.len()),
            ));
        }
        if ordered.len() > 1 {
            if let Some(pset) = self.pset.as_ref() {
                if !pset.may_download_group(self.device_pset_ver) {
                    return Err(OpsError::new(
                        errors::STATE_NOT_ALLOWED,
                        format!(
                            "设备参数集版本 {} 与本地版本 {} 不一致，请先处理回读差异（AC-12）",
                            self.device_pset_ver, pset.pset_version
                        ),
                    ));
                }
            }
        }
        let started = Instant::now();
        let mut items = Vec::new();
        let mut stopped_at = None;
        for (id, value) in &ordered {
            let outcome = self.write_param(id, *value, send, read_send).await?;
            let ok = outcome.ok();
            items.push(outcome);
            if !ok {
                stopped_at = Some(id.clone());
                break;
            }
        }
        let all_ok = stopped_at.is_none();
        let applied = items.iter().filter(|i| i.ok()).count();
        let failed = items.len() - applied;

        let mut version_bumped = false;
        let mut pset_version = self.pset.as_ref().map(|p| p.pset_version).unwrap_or(0);
        if all_ok && !items.is_empty() && self.pset.is_some() {
            // Rule: bump, then write 0x21. If the device does not take the new version, keep
            // both sides on the old one so rule 6 (version equality) still holds.
            let candidate = pset_version.saturating_add(1);
            let frame = self
                .client
                .call(CMD_PSET_VERSION, encode_pset_version(candidate), RequestClass::Write, &mut *send)
                .await;
            match frame {
                Ok(f) if f.result == Some(ResultCode::Accepted) => {
                    if let Some(pset) = self.pset.as_mut() {
                        pset.pset_version = candidate;
                        pset.updated_at_ms = now_ms();
                    }
                    self.device_pset_ver = candidate;
                    pset_version = candidate;
                    version_bumped = true;
                }
                Ok(f) => {
                    tracing::warn!(
                        target: "audit",
                        result = f.result.map(|r| r.byte()),
                        "parameter-set version write rejected; version kept"
                    );
                }
                Err(e) => {
                    tracing::warn!(target: "audit", "parameter-set version write failed: {e}; version kept");
                }
            }
        }
        let partial = !items.is_empty() && !all_ok;
        if let Some(pset) = self.pset.as_mut() {
            for item in &items {
                if let Some(last) = pset.change_log.last_mut() {
                    if last.param_id == item.param_id && last.batch.is_none() {
                        last.batch = Some(format!("group:{group}"));
                    }
                }
            }
        }
        Ok(BatchOutcome {
            group: Some(group.to_string()),
            applied,
            failed,
            partial,
            stopped_at,
            version_bumped,
            pset_version,
            items,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Servo debug batch (≤ [`MAX_SERVOS`]): write each `SERVOn_ANGLE` in index order and keep
    /// going after a rejection so the operator sees every slot's result. Angles are action-style
    /// RAM values, so the parameter-set version is deliberately **not** bumped.
    pub async fn write_servos<F1, F2>(
        &mut self,
        angles: &[(u8, f64)],
        send: &mut F1,
        read_send: &mut F2,
    ) -> Result<ServoOutcome, OpsError>
    where
        F1: FnMut(&[u8]) -> Result<(), String>,
        F2: FnMut(&[u8]) -> Result<(), String>,
    {
        if angles.is_empty() {
            return Err(OpsError::new(errors::ILLEGAL_VALUE, "至少选择一个舵机"));
        }
        if angles.len() > MAX_SERVOS as usize {
            return Err(OpsError::new(
                errors::ILLEGAL_VALUE,
                format!("一次最多下发 {MAX_SERVOS} 个舵机，当前 {} 个", angles.len()),
            ));
        }
        // Validate the whole batch before touching the wire: a bad index or out-of-range angle
        // must not leave the earlier servos moved.
        let mut seen = HashSet::new();
        for (index, angle) in angles {
            let id = servo_param_id(*index).ok_or_else(|| {
                OpsError::new(errors::ILLEGAL_VALUE, format!("舵机编号 {index} 超出 1–{MAX_SERVOS}"))
            })?;
            if !seen.insert(*index) {
                return Err(OpsError::new(errors::ILLEGAL_VALUE, format!("舵机 {index} 重复")));
            }
            if !angle.is_finite() {
                return Err(OpsError::param(errors::ILLEGAL_VALUE, &id, "角度必须是有限数值"));
            }
            self.check_write(&id, *angle, None)?;
        }

        let started = Instant::now();
        let mut servos = Vec::with_capacity(angles.len());
        for (index, angle) in angles {
            let id = servo_param_id(*index).expect("validated above");
            servos.push(self.write_param(&id, *angle, send, read_send).await?);
        }
        let applied = servos.iter().filter(|o| o.ok()).count();
        let failed = servos.len() - applied;
        Ok(ServoOutcome {
            servos,
            applied,
            failed,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Apply selected readback-diff rows (AC-12).
    pub async fn apply_diff<F1, F2>(
        &mut self,
        values: &BTreeMap<String, f64>,
        send: &mut F1,
        read_send: &mut F2,
    ) -> Result<BatchOutcome, OpsError>
    where
        F1: FnMut(&[u8]) -> Result<(), String>,
        F2: FnMut(&[u8]) -> Result<(), String>,
    {
        self.write_group("diff", values, send, read_send).await
    }

    /// Report rate (R33, AC-44): 1–100 Hz, the response echoes the effective value.
    pub async fn set_report_rate<F>(&mut self, hz: u8, send: &mut F) -> Result<u8, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if !(1..=100).contains(&hz) {
            return Err(OpsError::new(errors::DOWNSTREAM_OUT_OF_RANGE, format!("上报频率 {hz} Hz 超出 1–100")));
        }
        if !validate::read_allowed(self.state) {
            return Err(OpsError::new(errors::STATE_NOT_ALLOWED, "当前状态不允许修改上报频率"));
        }
        let frame = self
            .client
            .call(CMD_REPORT_RATE, encode_report_rate(hz), RequestClass::Write, &mut *send)
            .await
            .map_err(client_error)?;
        if frame.result != Some(ResultCode::Accepted) {
            let code = frame.result.and_then(|r| r.error_code()).unwrap_or(errors::ILLEGAL_VALUE);
            return Err(OpsError::new(code, format!("设备拒绝上报频率：result {:?}", frame.result)));
        }
        let actual = parse_report_rate(&frame.payload).map_err(protocol_error)?;
        self.report_hz = actual;
        Ok(actual)
    }

    /// Calibration (action class: no automatic retry unless the firmware de-dups by seq).
    pub async fn zero_calib<F>(&mut self, mask: u8, send: &mut F) -> Result<CalibReply, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if mask == 0 || mask & !0x07 != 0 {
            return Err(OpsError::new(errors::ILLEGAL_VALUE, format!("校准掩码 {mask:#04x} 非法（bit0..2）")));
        }
        let permitted = device::permissions(self.state);
        if !permitted.write {
            return Err(OpsError::new(errors::STATE_NOT_ALLOWED, "当前状态不允许零偏校准"));
        }
        let frame = self
            .client
            .call(CMD_ZERO_CALIB, encode_zero_calib(mask), RequestClass::Action, &mut *send)
            .await
            .map_err(client_error)?;
        match frame.result.unwrap_or(ResultCode::Busy) {
            ResultCode::Accepted => Ok(CalibReply::Done),
            ResultCode::InProgress => Ok(CalibReply::InProgress),
            other => Err(OpsError::new(
                other.error_code().unwrap_or(errors::ILLEGAL_VALUE),
                format!("设备拒绝校准：result {}", other.byte()),
            )),
        }
    }

    /// Save persistable parameters to device Flash (action class).
    pub async fn save_flash<F>(&mut self, send: &mut F) -> Result<(), OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let frame = self
            .client
            .call(CMD_SAVE, Vec::new(), RequestClass::Action, &mut *send)
            .await
            .map_err(client_error)?;
        match frame.result.unwrap_or(ResultCode::Busy) {
            ResultCode::Accepted => Ok(()),
            other => Err(OpsError::new(
                other.error_code().unwrap_or(errors::ILLEGAL_VALUE),
                format!("保存到 Flash 失败：result {}", other.byte()),
            )),
        }
    }

    /// Write the parameter-set version directly (used when creating a set on a fresh device).
    pub async fn write_pset_version<F>(&mut self, version: u32, send: &mut F) -> Result<(), OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let frame = self
            .client
            .call(CMD_PSET_VERSION, encode_pset_version(version), RequestClass::Write, &mut *send)
            .await
            .map_err(client_error)?;
        if frame.result != Some(ResultCode::Accepted) {
            let code = frame.result.and_then(|r| r.error_code()).unwrap_or(errors::ILLEGAL_VALUE);
            return Err(OpsError::new(code, format!("写参数集版本被拒绝：result {:?}", frame.result)));
        }
        self.device_pset_ver = version;
        if let Some(pset) = self.pset.as_mut() {
            pset.pset_version = version;
            pset.updated_at_ms = now_ms();
        }
        Ok(())
    }

    // -- v1.3 actions: signatures frozen in Wave 1, bodies written by T2 (Wave 2) --------

    /// Capability gate for `0x31..0x34`: fail closed before any byte leaves the host.
    fn action_caps_gate(&self, cmd: u8) -> Result<(), OpsError> {
        if self.supports(cmd) {
            Ok(())
        } else {
            Err(OpsError::new(
                errors::UNSUPPORTED_PARAM,
                format!("设备未声明 {cmd:#04X} 的能力位（HELLO caps 不含 required_caps），拒绝下发"),
            ))
        }
    }

    /// ACK wait for a non-idempotent `0x32..0x34`: the profile's value, never a literal.
    fn action_policy(&self) -> RetryPolicy {
        RetryPolicy {
            timeout: Duration::from_millis(self.profile.action_timeout_ms.max(1) as u64),
            max_attempts: 1,
        }
    }

    /// Timed single-shot send of one `0x32..0x34` payload (class `Action`, `max_attempts = 1`):
    /// returns the client report plus the latency snapshot at the ACK (or at the timeout).
    async fn timed_action<F>(
        &self,
        cmd: u8,
        payload: Vec<u8>,
        measure_ch: Option<u8>,
        send: &mut F,
    ) -> (CallReport, ActionLatency)
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let policy = self.action_policy();
        let t_sent = Instant::now();
        let report = self
            .client
            .call_with_policy(cmd, payload, RequestClass::Action, policy, send)
            .await;
        let t_ack = Instant::now();
        let latency = if report.result.is_ok() {
            self.make_latency(measure_ch, t_sent, Some(t_ack))
        } else {
            self.make_latency(measure_ch, t_sent, None)
        };
        (report, latency)
    }

    /// The telemetry channel that carries an action's `measured` value, `None` when the profile
    /// declares no such field ("无测量通道仅前两段").
    fn measured_field_index(&self, ch: u8) -> Option<usize> {
        let def = self.profile.telemetry_channel(ch)?;
        def.fields.iter().position(|f| f.kind == TelemetryFieldKind::Measured)
    }

    /// First buffered sample on `ch`, observed between `t_sent` and `t_ack`, whose `measured`
    /// magnitude exceeds `profile.telem_motion_threshold` — the third latency segment.
    ///
    /// The scan is deliberately non-blocking: the action returns synchronously at the ACK, so
    /// only frames already ingested during the call can be used. Movement that only starts after
    /// the ACK is observed by the AutoTuner's own `on_telemetry` feed, not here.
    fn first_motion_instant(&self, ch: u8, t_sent: Instant, t_ack: Instant) -> Option<Instant> {
        let idx = self.measured_field_index(ch)?;
        let thr = self.profile.telem_motion_threshold;
        let buf = self.telemetry.get(&ch)?;
        buf.iter()
            .filter(|s| s.at >= t_sent && s.at <= t_ack)
            .find(|s| s.values.get(idx).is_some_and(|v| v.abs() > thr))
            .map(|s| s.at)
    }

    /// Snapshot the three-segment latency at the ACK (`t_ack = None` when nothing was answered).
    /// The pure `PING` RTT rides alongside, never merged into these timers.
    fn make_latency(&self, measure_ch: Option<u8>, t_sent: Instant, t_ack: Option<Instant>) -> ActionLatency {
        let mut lat = ActionLatency { ping_rtt_ms: self.keepalive.last_rtt_ms, ..Default::default() };
        if let Some(t_ack) = t_ack {
            let s2a = t_ack.saturating_duration_since(t_sent).as_millis() as u64;
            lat.sent_to_ack_ms = Some(s2a);
            if let Some(ch) = measure_ch {
                if let Some(at) = self.first_motion_instant(ch, t_sent, t_ack) {
                    let s2m = at.saturating_duration_since(t_sent).as_millis() as u64;
                    lat.sent_to_motion_ms = Some(s2m);
                    lat.ack_to_motion_ms = Some(s2m.saturating_sub(s2a));
                }
            }
        }
        lat
    }

    /// The gate-side motion envelope. The loaded `config/gate/*` layers carry no motion
    /// magnitudes yet (`gate::motion` module docs), so the envelope is unbounded and the profile
    /// bound alone applies — but every refusal and the conservative unknown-model ceilings live
    /// in `gate::motion`, so tightening the gate files later needs no change here.
    fn motion_gate_envelope(&self) -> LimitRange {
        LimitRange::new(f32::NEG_INFINITY, f32::INFINITY)
    }

    /// `0x32` clamp: `Profile ∩ gate` (stricter wins), fail-closed.
    ///
    /// `gate::motion::effective_motor_limit` refuses an id the profile does not define, a `mode`
    /// the axis does not accept, and an empty intersection — the raw target is never passed
    /// through for an unrecognised mode or an unknown model (contract §4 rule 5).
    fn clamp_motor(&self, id: u8, mode: u8, target: f32) -> Result<f32, OpsError> {
        gate::motion::effective_motor_limit(&self.profile, id, mode, self.motion_gate_envelope())
            .map(|range| range.clamp(target))
            .map_err(motion_refused)
    }

    /// `0x33`: refuse an angle outside the profile's `request_deg` before sending.
    ///
    /// A servo the profile does not declare is refused rather than clamped: with no declared
    /// window there is no safe angle to guess (contract §4 rule 5).
    fn servo_request_angle(&self, id: u8, angle: f32) -> Result<f32, OpsError> {
        gate::motion::effective_servo_limit(&self.profile, id, self.motion_gate_envelope())
            .map(|range| range.clamp(angle))
            .map_err(motion_refused)
    }

    /// `0x34` magnitude clamp (forward/turn/strafe), fail-closed like `clamp_motor`.
    ///
    /// An unknown model is bounded by the conservative ±200 magnitude and is assumed
    /// differential, so `mode = 3` (strafe) is refused rather than guessed.
    fn clamp_chassis_value(&self, mode: u8, value: f32) -> Result<f32, OpsError> {
        let clamped = gate::motion::effective_chassis_limit(&self.profile, mode, self.motion_gate_envelope())
            .map(|range| range.clamp(value))
            .map_err(motion_refused)?;
        // A moving mode with a zero target is refused by the firmware (`1 Range`) — refuse it
        // here rather than spend a wire round-trip on a guaranteed rejection.
        match gate::motion::refuse_zero_moving_value(mode, clamped) {
            Some(denied) => Err(motion_refused(denied)),
            None => Ok(clamped),
        }
    }

    /// `0x34` speed clamp: by `mode`, since the wire reuses one `speed` field for **mm/s**
    /// (translation) and **deg/s** (rotation) — a mode whose envelope the profile does not
    /// declare is refused rather than clamped with the wrong unit (contract §4 rule 5).
    fn clamp_chassis_speed(&self, mode: u8, speed: f32) -> Result<f32, OpsError> {
        gate::motion::effective_chassis_speed_limit(&self.profile, mode, self.motion_gate_envelope())
            .map(|range| range.clamp(speed))
            .map_err(motion_refused)
    }

    /// A successful motion action arms the 400 ms PING cadence; a stop/estop returns to 700 ms.
    fn note_motion(&mut self, active: bool) {
        self.keepalive.set_motion_at(active, Instant::now());
    }

    /// `CMD_ESTOP (0x31)`: idempotent safety stop.
    ///
    /// Contract: jump the queue (ahead of any queued motion frame), clear pending motion
    /// requests, re-send every 100 ms up to 5 times, and answer `Ok` even when the device
    /// stays silent — the UI must show "已发送" rather than a failure. Never blocked by the
    /// capability gate: ESTOP is allowed whenever `CAP_ESTOP` is advertised, and the button
    /// is simply greyed out when it is not.
    pub async fn estop<F>(&mut self, send: &mut F) -> Result<ActionOutcome, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        self.action_caps_gate(CMD_ESTOP)?;
        // Idempotent → class `Write` always retries; the schedule is 100 ms × 5, independent of
        // the action ACK timer.
        let policy = RetryPolicy {
            timeout: Duration::from_millis(ESTOP_RETRY_MS),
            max_attempts: ESTOP_MAX_ATTEMPTS,
        };
        let t_sent = Instant::now();
        let report = self
            .client
            .call_with_policy(CMD_ESTOP, encode_estop(), RequestClass::Write, policy, send)
            .await;
        let t_ack = Instant::now();
        // ESTOP halts motion: the device goes idle, clears its watchdog → back to idle cadence.
        self.keepalive.set_motion(false);
        let latency = if report.result.is_ok() {
            self.make_latency(None, t_sent, Some(t_ack))
        } else {
            self.make_latency(None, t_sent, None)
        };
        let mut outcome = match report.result {
            Ok(frame) => {
                let result = frame.result.unwrap_or(ResultCode::Accepted);
                if result == ResultCode::Accepted {
                    ActionOutcome::accepted(CMD_ESTOP, report.seq, latency)
                } else {
                    ActionOutcome::rejected(CMD_ESTOP, report.seq, result, "设备拒绝急停", latency)
                }
            }
            // Never an error: the UI must show "已发送" even when the device stays silent.
            Err(_) => ActionOutcome::unacknowledged(CMD_ESTOP, report.seq, latency),
        };
        outcome.attempts = report.attempts;
        Ok(outcome)
    }

    /// `CMD_MOTOR_CTRL (0x32)`: one motor/wheel/lift target.
    ///
    /// Non-idempotent (`max_attempts = 1`, ACK timeout = `profile.action_timeout_ms`): a
    /// timeout returns [`ActionOutcome::unacknowledged`], never a silent retry. Limits are the
    /// intersection of the profile and the `gate` rules, and the caps bit must be advertised.
    pub async fn motor_ctrl<F>(&mut self, id: u8, mode: u8, target: f32, timeout_ms: u16, send: &mut F) -> Result<ActionOutcome, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        self.action_caps_gate(CMD_MOTOR_CTRL)?;
        let clamped = self.clamp_motor(id, mode, target)?;
        let payload = encode_motor_ctrl(MotorCtrl { motor_id: id, mode, target: clamped, timeout_ms });
        let (report, latency) = self.timed_action(CMD_MOTOR_CTRL, payload, Some(TELEM_CH_MOTOR), send).await;
        let mut outcome = match report.result {
            Ok(frame) => {
                let result = frame.result.unwrap_or(ResultCode::Accepted);
                let mut o = if result == ResultCode::Accepted {
                    self.note_motion(mode != 0);
                    ActionOutcome::accepted(CMD_MOTOR_CTRL, report.seq, latency)
                } else {
                    ActionOutcome::rejected(CMD_MOTOR_CTRL, report.seq, result, "设备拒绝电机指令", latency)
                };
                if let Ok(ack) = parse_motor_ctrl_response(&frame.payload) {
                    o.motor_id = Some(ack.motor_id);
                    o.mode = Some(ack.mode);
                }
                o
            }
            Err(_) => ActionOutcome::unacknowledged(CMD_MOTOR_CTRL, report.seq, latency),
        };
        outcome.attempts = report.attempts;
        Ok(outcome)
    }

    /// `CMD_SERVO_CTRL (0x33)`: bucket/low-latency servo move.
    ///
    /// The answer carries `clamped_deg`; the UI must adopt the clamped value, not the request.
    /// v1.2 links keep using [`Session::write_servos`] instead (dual-mode, see ServoView.vue).
    pub async fn servo_ctrl<F>(&mut self, id: u8, angle_deg: f32, duration_ms: u16, send: &mut F) -> Result<ActionOutcome, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        self.action_caps_gate(CMD_SERVO_CTRL)?;
        let angle = self.servo_request_angle(id, angle_deg)?;
        let payload = encode_servo_ctrl(ServoCtrl { servo_id: id, angle_deg: angle, duration_ms });
        let (report, latency) = self.timed_action(CMD_SERVO_CTRL, payload, Some(TELEM_CH_SERVO), send).await;
        let mut outcome = match report.result {
            Ok(frame) => {
                let result = frame.result.unwrap_or(ResultCode::Accepted);
                let mut o = if result == ResultCode::Accepted {
                    self.note_motion(true);
                    ActionOutcome::accepted(CMD_SERVO_CTRL, report.seq, latency)
                } else {
                    ActionOutcome::rejected(CMD_SERVO_CTRL, report.seq, result, "设备拒绝舵机指令", latency)
                };
                // The UI adopts the firmware-clamped angle; fall back to the request clamp.
                o.clamped_deg = parse_servo_ctrl_response(&frame.payload)
                    .ok()
                    .map(|a| a.clamped_deg)
                    .or(Some(angle));
                o
            }
            Err(_) => ActionOutcome::unacknowledged(CMD_SERVO_CTRL, report.seq, latency),
        };
        outcome.attempts = report.attempts;
        Ok(outcome)
    }

    /// `CMD_CHASSIS_MOVE (0x34)`: stop / forward / turn / strafe.
    ///
    /// Non-idempotent. A new command interrupts the previous one; `mode = 0` disarms the
    /// device watchdog.
    pub async fn chassis_move<F>(&mut self, mode: u8, value: f32, speed: f32, timeout_ms: u16, send: &mut F) -> Result<ActionOutcome, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        self.action_caps_gate(CMD_CHASSIS_MOVE)?;
        let value = self.clamp_chassis_value(mode, value)?;
        let speed = self.clamp_chassis_speed(mode, speed)?;
        let payload = encode_chassis_move(ChassisMove { mode, value, speed, timeout_ms });
        let (report, latency) = self.timed_action(CMD_CHASSIS_MOVE, payload, Some(TELEM_CH_DIAG), send).await;
        let mut outcome = match report.result {
            Ok(frame) => {
                let result = frame.result.unwrap_or(ResultCode::Accepted);
                let mut o = if result == ResultCode::Accepted {
                    self.note_motion(mode != 0);
                    ActionOutcome::accepted(CMD_CHASSIS_MOVE, report.seq, latency)
                } else {
                    ActionOutcome::rejected(CMD_CHASSIS_MOVE, report.seq, result, "设备拒绝底盘指令", latency)
                };
                o.mode = parse_chassis_move_response(&frame.payload).ok().map(|a| a.mode);
                o
            }
            Err(_) => ActionOutcome::unacknowledged(CMD_CHASSIS_MOVE, report.seq, latency),
        };
        outcome.attempts = report.attempts;
        Ok(outcome)
    }

    /// Subscribe the host to the given `0x41` telemetry channels and return the handle.
    ///
    /// The subscription is host-side bookkeeping (which channels to keep and forward, and at
    /// what rate); the device keeps pushing per `CMD_REPORT_RATE (0x20)`. The rate is the
    /// session's current `report_hz`; a re-subscribe bumps `epoch` so stale samples can drop.
    pub async fn subscribe_telemetry<F>(&mut self, channels: &[u8], send: &mut F) -> Result<TelemetrySubscription, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if channels.is_empty() {
            return Err(OpsError::new(errors::ILLEGAL_VALUE, "至少订阅一个遥测通道"));
        }
        let hz = self.report_hz.max(1);
        let policy = self.client.policy();
        let report = self
            .client
            .call_with_policy(CMD_REPORT_RATE, encode_report_rate(hz), RequestClass::Write, policy, send)
            .await;
        match report.result {
            Ok(frame) => {
                let result = frame.result.unwrap_or(ResultCode::Accepted);
                if result != ResultCode::Accepted {
                    return Err(OpsError::new(
                        crate::assoc::result_error_code(result).unwrap_or(errors::ILLEGAL_VALUE),
                        "设置遥测上报率被设备拒绝",
                    ));
                }
            }
            Err(e) => {
                return Err(OpsError::new(e.error_code().unwrap_or(errors::ILLEGAL_VALUE), e.to_string()));
            }
        }
        self.telemetry_epoch = self.telemetry_epoch.wrapping_add(1);
        Ok(TelemetrySubscription {
            channels: channels.to_vec(),
            report_hz: hz,
            epoch: self.telemetry_epoch,
        })
    }

    /// Ingest one `0x41` sample into the channel's bounded window (push path).
    pub fn on_telemetry(&mut self, ch: u8, ts_ms: u32, values: &[f32]) {
        let buf = self.telemetry.entry(ch).or_default();
        if buf.len() >= TELEMETRY_WINDOW_CAP {
            buf.pop_front();
        }
        buf.push_back(TelemetrySample { ts_ms, at: Instant::now(), values: values.to_vec() });
    }

    /// Push-path entry point: route a decoded device frame into the telemetry window.
    pub fn on_frame(&mut self, frame: &Frame) {
        if frame.cmd == CMD_TELEMETRY {
            if let Ok(t) = Telemetry::decode(&frame.payload) {
                self.on_telemetry(t.ch, t.ts_ms, &t.values);
            }
        }
    }

    /// Latest samples of one telemetry channel, oldest → newest, capped at `limit`.
    ///
    /// Consumed by the single-motor waveform (frontend) and by the auto-tuner's step response.
    /// Empty when the channel was never seen.
    pub fn telemetry_window(&self, ch: u8, limit: usize) -> Vec<(u32, Vec<f32>)> {
        let Some(buf) = self.telemetry.get(&ch) else {
            return Vec::new();
        };
        let skip = buf.len().saturating_sub(limit);
        buf.iter().skip(skip).map(|s| (s.ts_ms, s.values.clone())).collect()
    }

    /// Current `CMD_PING` cadence in ms (idle 2000 / motion 400). Never the action ACK timer.
    pub fn ping_interval_ms(&self) -> u32 {
        self.keepalive.interval_ms()
    }

    /// True when the dual-speed `PING` is due at `now`.
    pub fn ping_due(&self, now: Instant) -> bool {
        self.keepalive.is_due(now)
    }

    /// Keepalive PING: watchdog feed and pure RTT reuse the same PING, on its own schedule.
    ///
    /// Called from the host's periodic tick with the current time; returns the RTT when a PING
    /// went out and was answered, `None` when nothing was due or the pong never came. This never
    /// touches an action's ACK timing (appendix A v1.3 §2).
    pub async fn keepalive_ping<F>(&mut self, now: Instant, send: &mut F) -> Result<Option<u64>, OpsError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        if !self.keepalive.is_due(now) {
            return Ok(None);
        }
        let policy = RetryPolicy { timeout: Duration::from_millis(PING_TIMEOUT_MS), max_attempts: 1 };
        let t0 = Instant::now();
        let report = self
            .client
            .call_with_policy(CMD_PING, Vec::new(), RequestClass::Read, policy, send)
            .await;
        self.keepalive.schedule_after(now);
        match report.result {
            Ok(_) => {
                let rtt = t0.elapsed().as_millis() as u64;
                self.keepalive.on_pong(rtt);
                Ok(Some(rtt))
            }
            Err(_) => Ok(None),
        }
    }

    /// Parse a SET response echo (golden frame) when a caller needs the exact device value.
    pub fn parse_set_echo(frame: &Frame) -> Result<(ParamId, Value), protocol::ProtocolError> {
        parse_set_response(frame)
    }

    /// Order reusable batch values by table declaration (unknown ids last, alphabetically).
    /// Exclude known pulses even from legacy/imported maps and tables missing those rows.
    fn table_order(&self, values: &BTreeMap<String, f64>) -> Vec<(String, f64)> {
        let mut out = Vec::with_capacity(values.len());
        for p in self.table.params.iter().filter(|p| !is_trigger_param(&p.id)) {
            if let Some(v) = values.get(&p.id) {
                out.push((p.id.clone(), *v));
            }
        }
        for (id, v) in values {
            if !is_trigger_param(id) && !self.table.params.iter().any(|p| &p.id == id) {
                out.push((id.clone(), *v));
            }
        }
        out
    }

    /// Snapshot for the UI.
    pub fn values_snapshot(&self) -> BTreeMap<String, f64> {
        self.values.clone()
    }

    /// The table's group names in declaration order.
    pub fn groups(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for p in &self.table.params {
            if seen.insert(p.group.clone()) {
                out.push(p.group.clone());
            }
        }
        out
    }

    /// IDs of one group, capped at [`MAX_BATCH`].
    pub fn group_ids(&self, group: &str) -> Vec<String> {
        self.table
            .params
            .iter()
            .filter(|p| p.group == group && p.access == Access::Rw)
            .take(MAX_BATCH)
            .map(|p| p.id.clone())
            .collect()
    }
}

/// Compare at the wire resolution: float32 is compared after rounding.
pub fn same_value(dtype: DType, requested: f64, readback: f64) -> bool {
    match dtype {
        DType::Float32 => (requested as f32) == (readback as f32),
        _ => requested == readback,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "ops_tests.rs"]
mod tests;
