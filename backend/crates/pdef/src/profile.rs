//! Device profile — `config.sample/profiles/<device_model>.json` (appendix A v1.3).
//!
//! A *device profile* is keyed by the `device_model` string the device reports in the HELLO
//! v1.3 tail. It describes what that model can physically do: which motion commands its
//! capability bits promise, how far the gate may let each one go, which telemetry channels it
//! pushes, which parameters are shared tuning versus per-car calibration, and how the
//! auto-tuner must drive it.
//!
//! Three rules keep this list from becoming a second protocol:
//!
//! * the **wire** stays authoritative — `caps` here is only what the host *expects*; the bits
//!   from HELLO decide what the UI offers, this file only ever narrows them;
//! * **bluetooth module ≠ device model** — `BT24`/`HC-05` describe the radio
//!   (`config.sample/telemetry/<module>.json` keeps serving v1.2 links), `device_model`
//!   describes the car;
//! * everything here is a **limit**, never a grant: the effective range for `0x32..0x34` is the
//!   intersection of this profile and the existing `gate` rules, taking the stricter side.
//!
//! Files are sealed by `bt-debugd seal` (`_header` = `BTDV` + `payload_len` + CRC32, R14 — the
//! same `store::MAGIC` envelope as `pdef/`, `reason/` and `telemetry/`, so `profiles/` is opened
//! by the existing sealer) and
//! loaded through [`ActiveProfile::load_checked`]. A missing, tampered or invalid profile
//! falls back to [`ActiveProfile::generic_v1_2`] — a v1.2-shaped profile with `caps = 0`, which
//! offers no motion at all rather than guessing.
//!
//! JSON keys are the field names below (`snake_case`); the canonical shape is reproduced in
//! `docs/ws_v13_contract.md` §4.

use errors::PARAM_TABLE_INVALID;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Bumped when a key changes meaning; a profile from the future is refused, not guessed.
pub const PROFILE_SCHEMA_VERSION: u32 = 1;

/// Default ACK wait for `0x32..0x34` (appendix A v1.3 §2). Independent of the device-side
/// `timeout_ms` in the request payload, which caps how long the device itself may move.
pub const DEFAULT_ACTION_TIMEOUT_MS: u32 = 250;

/// Default "the car actually moved" threshold for the third latency segment, in mm/s.
pub const DEFAULT_TELEM_MOTION_THRESHOLD: f32 = 1.0;

/// Conservative ceilings applied to a device that advertises motion caps but has no profile
/// file of its own (appendix A v1.3 §3): open loop at most ±20 %, speed at most 200 mm/s.
pub const UNKNOWN_MODEL_MAX_OPEN_LOOP_PCT: f32 = 20.0;
pub const UNKNOWN_MODEL_MAX_SPEED_MMPS: f32 = 200.0;
/// Same idea for the `0x34` **rotation** speed, which shares the wire `speed` field with the
/// translation speed but is a different quantity (deg/s). Symmetric, so an unknown machine is
/// never *accelerated* by the conservative fallback.
pub const UNKNOWN_MODEL_MAX_TURN_DPS: f32 = 45.0;

/// A closed interval; `min == max` pins a value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LimitRange {
    pub min: f32,
    pub max: f32,
}

impl LimitRange {
    pub const fn new(min: f32, max: f32) -> Self {
        Self { min, max }
    }

    pub fn is_sane(&self) -> bool {
        self.min.is_finite() && self.max.is_finite() && self.min <= self.max
    }

    /// Clamp into `self`, then require the result to be inside `other` as well — the
    /// "intersection, stricter wins" rule used against the `gate` limits.
    pub fn intersect(&self, other: &Self) -> Self {
        Self { min: self.min.max(other.min), max: self.max.min(other.max) }
    }

    pub fn clamp(&self, value: f32) -> f32 {
        value.clamp(self.min, self.max)
    }

    pub fn contains(&self, value: f32) -> bool {
        value >= self.min && value <= self.max
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MotorKind {
    /// One of the driven wheels (`0x32` `mode` 0/1/3).
    Wheel,
    /// The lift axis (`0x32` `mode` 0/2 on `Example_Car`, position in mm).
    Lift,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MotorLimits {
    /// `mode = 1`: mm/s.
    pub speed_mmps: LimitRange,
    /// `mode = 2`: mm of travel (lift only; `0..0` for wheels).
    pub position_mm: LimitRange,
    /// `mode = 3`: percent, open loop.
    pub open_loop_pct: LimitRange,
}

impl MotorLimits {
    /// The unknown-model ceiling: open loop ±20 %, speed ±200 mm/s, no position moves.
    pub fn conservative() -> Self {
        Self {
            speed_mmps: LimitRange::new(-UNKNOWN_MODEL_MAX_SPEED_MMPS, UNKNOWN_MODEL_MAX_SPEED_MMPS),
            position_mm: LimitRange::new(0.0, 0.0),
            open_loop_pct: LimitRange::new(-UNKNOWN_MODEL_MAX_OPEN_LOOP_PCT, UNKNOWN_MODEL_MAX_OPEN_LOOP_PCT),
        }
    }
}

/// One `0x32` target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MotorProfile {
    /// `motor_id` on the wire.
    pub id: u8,
    pub name: String,
    pub kind: MotorKind,
    /// Accepted `mode` bytes; the device rejects the rest with `OutOfRange`.
    pub modes: Vec<u8>,
    /// Unit of `target` for `mode = 1`, for display only (`mm/s`).
    pub unit: String,
    pub limits: MotorLimits,
    /// Encoder counts per revolution, when the axis has one.
    #[serde(default)]
    pub encoder_cpr: Option<u32>,
    /// Wheel polarity bit index inside `INV_MASK`, when applicable.
    #[serde(default)]
    pub inv_bit: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ServoProfile {
    /// `servo_id` on the wire (`0` = bucket on Example_Car).
    pub id: u8,
    pub name: String,
    /// Always `deg` on the wire; the UI may display something else.
    pub unit: String,
    /// Requested angles outside this range are refused before sending.
    pub request_deg: LimitRange,
    /// Firmware clamp; the device answers with `clamped_deg` and the UI must mirror it.
    pub soft_limit_deg: LimitRange,
    /// Mechanical centre / calibration angle (`BUCKET_ZERO` for the bucket).
    pub home_deg: f32,
    /// Longest accepted `duration_ms`.
    pub max_duration_ms: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChassisKind {
    Diff,
    Mecanum,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChassisProfile {
    pub kind: ChassisKind,
    /// Accepted `0x34` `mode` bytes (`(0).stop` is always accepted).
    pub modes: Vec<u8>,
    /// `mode = 1`, forward/backward travel in mm.
    pub max_distance_mm: f32,
    /// `mode = 2`, turn in place, degrees.
    pub max_turn_deg: f32,
    /// `mode = 3`, strafe, mm (mecanum only).
    pub max_strafe_mm: f32,
    /// `speed` field of `0x34` for **translation** modes (`1` travel / `3` strafe), mm/s.
    pub speed_mmps: LimitRange,
    /// Hard ceiling mirrored from `CHASSIS_V_MAX`.
    pub max_speed_mmps: f32,
    /// `speed` field of `0x34` for the **rotation** mode (`2`), in **deg/s**.
    ///
    /// One wire field carries two physical quantities, so the envelope has to be declared per
    /// motion family: on `Example_Car` `mode = 1` takes mm/s (floor 30 / ceiling 400) while
    /// `mode = 2` takes deg/s (floor 5 / ceiling 90). `None` means the profile does not declare
    /// the rotation envelope — a non-zero rotation speed is then refused rather than sent with
    /// the translation envelope applied (which is exactly the silent mismatch this field exists
    /// to remove). Ignored for the generic fallback, which uses
    /// [`UNKNOWN_MODEL_MAX_TURN_DPS`].
    #[serde(default)]
    pub rotate_speed_dps: Option<LimitRange>,
}

/// Parameter groupings used when pushing a template from one car to another: `shared` rows are
/// the tuning group (safe to broadcast), `per_unit_calib` rows are this car's calibration and
/// are unchecked by default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ParamGroups {
    #[serde(default)]
    pub shared: Vec<String>,
    #[serde(default)]
    pub per_unit_calib: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AutotuneActuator {
    /// Wheels: needs the car off the ground.
    Chassis,
    /// Lift: needs home position, mid-travel start and a soft-limit guard.
    Lift,
}

/// What the operator must confirm before an auto-tune run, and what the run must guard.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AutotunePreconditions {
    /// Chassis runs: the operator confirms the wheels are off the ground.
    pub wheels_off_ground: bool,
    /// Lift runs: the axis has been homed.
    pub homed: bool,
    /// Lift runs: the run starts from the middle of the travel, room in both directions.
    pub start_mid_travel: bool,
    /// Abort (and ESTOP) once the accumulated travel reaches the soft limit.
    pub soft_limit_guard: bool,
}

/// `kp`/`ki`/`kd` parameter IDs of one controller loop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ParamTriple {
    pub kp: String,
    pub ki: String,
    pub kd: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AutotuneProfile {
    pub enabled: bool,
    pub actuator: AutotuneActuator,
    /// `0x32` target the steps are sent to (`4` = lift on Example_Car).
    pub motor_id: u8,
    /// Step amplitudes, applied alternating in sign; from the profile, never derived from range.
    pub step_sizes: Vec<f32>,
    /// How long each step is applied.
    pub step_hold_ms: u32,
    /// Settle time after a step before fitting.
    pub settle_ms: u32,
    /// Abort threshold for one round, percent.
    pub max_overshoot_pct: f32,
    /// Velocity loop written first, then the position loop (lift).
    pub speed_loop: ParamTriple,
    pub position_loop: ParamTriple,
    /// Lift travel mirrored from the soft limits, in mm; `None` for chassis runs.
    #[serde(default)]
    pub soft_limit_mm: Option<f32>,
    pub max_rounds: u32,
    pub preconditions: AutotunePreconditions,
}

impl AutotuneProfile {
    /// Auto-tune off, pointing at nothing — used by the generic fallback.
    pub fn disabled() -> Self {
        let triple = || ParamTriple { kp: String::new(), ki: String::new(), kd: String::new() };
        Self {
            enabled: false,
            actuator: AutotuneActuator::Lift,
            motor_id: 0,
            step_sizes: Vec::new(),
            step_hold_ms: 0,
            settle_ms: 0,
            max_overshoot_pct: 50.0,
            speed_loop: triple(),
            position_loop: triple(),
            soft_limit_mm: None,
            max_rounds: 0,
            preconditions: AutotunePreconditions {
                wheels_off_ground: false,
                homed: false,
                start_mid_travel: false,
                soft_limit_guard: true,
            },
        }
    }
}

/// What a telemetry value *is*, so the UI can colour it and the error can be derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryFieldKind {
    /// Plain measurement.
    Value,
    /// Commanded value.
    Setpoint,
    /// Sensor feedback for a setpoint.
    Measured,
    /// Free-running counter, sent mod 2^24.
    Counter,
    /// Derived host-side (e.g. `setpoint - measured`).
    Derived,
}

/// One fixed slot inside a channel payload; `key` is the JSON key the frontend reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TelemetryFieldDef {
    pub key: String,
    pub label: String,
    /// Wire unit: always `mm`, `mm/s`, `deg`, `mm/s²`, `ms`, `%`.
    pub unit: String,
    /// Display unit the UI converts to (e.g. `cm`); `mm` when absent.
    #[serde(default)]
    pub display_unit: Option<String>,
    pub kind: TelemetryFieldKind,
    /// `Some(2^24)` for wrapped counters.
    #[serde(default)]
    pub wrap_mod: Option<u32>,
    /// Significant decimals for the readout.
    #[serde(default)]
    pub decimals: Option<u8>,
}

/// A `CMD_TELEMETRY (0x41)` channel definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TelemetryChannelDef {
    /// Channel byte on the wire (`0x01`/`0x02` for v1.2, `0x10`/`0x11`/`0x12` for v1.3).
    pub ch: u8,
    /// Stable slug used by the UI store (`diag`, `motor`, `servo`).
    pub name: String,
    pub label: String,
    /// Report rate: `Some(n)` = `max(1, rate / n)`; `None` with `fixed_hz` = fixed rate.
    #[serde(default)]
    pub rate_divisor: Option<u32>,
    /// Fixed report rate in Hz (v1.3 `0x12` = 10 Hz).
    #[serde(default)]
    pub fixed_hz: Option<f32>,
    /// Fields in wire order — the decoder maps them by position.
    pub fields: Vec<TelemetryFieldDef>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// The profile the host actually runs against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ActiveProfile {
    pub profile_version: u32,
    /// `device_model` from the HELLO tail (`""` for the generic fallback).
    pub device_model: String,
    pub display_name: String,
    /// Protocol version this profile is written against (`0x0103`).
    pub proto_ver: u16,
    /// Capability bits the *device* is expected to report; the HELLO bits are authoritative.
    pub caps: u32,
    /// Business types whose existing `pdef` tables describe this device's parameters.
    pub business_types: Vec<String>,
    /// ACK wait for `0x32..0x34`, ms (appendix A v1.3 §2 default 250).
    #[serde(default = "default_action_timeout_ms")]
    pub action_timeout_ms: u32,
    /// |measured| above this counts as "the car moved", mm/s (third latency segment).
    #[serde(default = "default_telem_motion_threshold")]
    pub telem_motion_threshold: f32,
    /// Empty = keep using the bluetooth module's `telemetry/<module>.json` table.
    #[serde(default)]
    pub telemetry_channels: Vec<TelemetryChannelDef>,
    #[serde(default)]
    pub motors: Vec<MotorProfile>,
    #[serde(default)]
    pub servos: Vec<ServoProfile>,
    pub chassis: ChassisProfile,
    #[serde(default)]
    pub params: ParamGroups,
    pub autotune: AutotuneProfile,
}

fn default_action_timeout_ms() -> u32 {
    DEFAULT_ACTION_TIMEOUT_MS
}

fn default_telem_motion_threshold() -> f32 {
    DEFAULT_TELEM_MOTION_THRESHOLD
}

/// A single validation complaint; `field` is a JSON path-ish location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileIssue {
    pub field: String,
    pub message: String,
}

impl std::fmt::Display for ProfileIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    #[error("{0}：设备 Profile 未封存或已损坏；请运行 `bt-debugd seal <文件>` 后重启（回退 generic_v1_2）")]
    Seal(String),
    #[error("{path}: 设备 Profile 解析失败: {source}")]
    Parse { path: String, source: serde_json::Error },
    #[error("{path}: 设备 Profile 校验失败: {first}")]
    Invalid { path: String, first: String, issues: Vec<ProfileIssue> },
    #[error("device_model {model:?}: 不是合法机型名（含分隔符/超长/空），拒绝用作文件名（回退 generic_v1_2）")]
    UnsafeModel { model: String },
}

impl ProfileError {
    pub fn code(&self) -> u16 {
        PARAM_TABLE_INVALID
    }

    pub fn issues(&self) -> &[ProfileIssue] {
        match self {
            Self::Invalid { issues, .. } => issues,
            _ => &[],
        }
    }
}

/// `device_model` is a wire string: it also becomes a file name, so it must not escape
/// `config/profiles/`. Visible ASCII, ≤ 32 bytes, no separator or `..`.
pub fn is_safe_model_name(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 32
        && model.bytes().all(|b| (0x20..=0x7E).contains(&b))
        && !model.contains(['/', '\\', ':'])
        && model != "."
        && model != ".."
        && model.split('.').all(|part| !part.is_empty())
}

/// `config/profiles/<device_model>.json`, or `None` for an unusable model string.
pub fn profile_path(config_dir: &Path, device_model: &str) -> Option<PathBuf> {
    is_safe_model_name(device_model).then(|| config_dir.join("profiles").join(format!("{device_model}.json")))
}

impl ActiveProfile {
    /// Accept either a bare profile or the sealed dual-slot shape `{_header, payload}` (R7).
    pub fn from_json_str(text: &str) -> Result<Self, ProfileError> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|e| ProfileError::Parse {
            path: "<str>".into(),
            source: e,
        })?;
        let body = value.get("payload").cloned().unwrap_or(value);
        serde_json::from_value(body).map_err(|e| ProfileError::Parse { path: "<str>".into(), source: e })
    }

    /// Read a **sealed** profile file (R14). Unsealed or tampered files are refused here, so
    /// the caller can fall back to [`Self::generic_v1_2`] instead of trusting edited limits.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ProfileError> {
        let path = path.as_ref();
        let (payload, _) = store::load_sealed(path).map_err(|e| ProfileError::Seal(format!("{}: {e}", path.display())))?;
        serde_json::from_value(payload).map_err(|e| ProfileError::Parse { path: path.display().to_string(), source: e })
    }

    /// `load` + `validate`: what the host calls before using a profile.
    pub fn load_checked(path: impl AsRef<Path>) -> Result<Self, ProfileError> {
        let path = path.as_ref();
        let profile = Self::load(path)?;
        if let Err(issues) = profile.validate() {
            let first = issues.first().map(ToString::to_string).unwrap_or_default();
            return Err(ProfileError::Invalid { path: path.display().to_string(), first, issues });
        }
        Ok(profile)
    }

    /// Load the profile for `device_model` from `config_dir`, falling back to
    /// [`Self::generic_v1_2`] whenever the file cannot be trusted.
    ///
    /// Returns the profile the host should run against plus the reason it fell back
    /// (`None` means the model's sealed profile loaded **and** validated). Every failure
    /// path — an unsafe `device_model` (separator / `..` / too long), a missing file, an
    /// unsealed or tampered file, or a payload that fails [`Self::validate`] — returns the
    /// conservative fallback rather than guessing a motion range. The caller must keep the
    /// second element only for the load log; it never re-enables motion.
    pub fn load_for(config_dir: &Path, device_model: &str) -> (Self, Option<ProfileError>) {
        let Some(path) = profile_path(config_dir, device_model) else {
            return (Self::generic_v1_2(), Some(ProfileError::UnsafeModel { model: device_model.to_string() }));
        };
        match Self::load_checked(&path) {
            Ok(profile) => (profile, None),
            Err(error) => (Self::generic_v1_2(), Some(error)),
        }
    }

    /// The v1.2 fallback: no caps, no motion, module telemetry table, no auto-tune.
    ///
    /// Used when the tail was malformed, when the device is v1.2, or when the profile file is
    /// missing/tampered — the host must never guess a motion range.
    pub fn generic_v1_2() -> Self {
        Self {
            profile_version: PROFILE_SCHEMA_VERSION,
            device_model: String::new(),
            display_name: "通用 v1.2（保守回退）".to_string(),
            proto_ver: 0x0100,
            caps: 0,
            business_types: Vec::new(),
            action_timeout_ms: DEFAULT_ACTION_TIMEOUT_MS,
            telem_motion_threshold: DEFAULT_TELEM_MOTION_THRESHOLD,
            telemetry_channels: Vec::new(),
            motors: Vec::new(),
            servos: Vec::new(),
            chassis: ChassisProfile {
                kind: ChassisKind::Diff,
                modes: Vec::new(),
                max_distance_mm: 0.0,
                max_turn_deg: 0.0,
                max_strafe_mm: 0.0,
                speed_mmps: LimitRange::new(0.0, 0.0),
                max_speed_mmps: 0.0,
                rotate_speed_dps: None,
            },
            params: ParamGroups::default(),
            autotune: AutotuneProfile::disabled(),
        }
    }

    /// True when this is the fallback profile (nothing device-specific is known).
    pub fn is_generic(&self) -> bool {
        self.device_model.is_empty() && self.caps == 0
    }

    pub fn motor(&self, id: u8) -> Option<&MotorProfile> {
        self.motors.iter().find(|m| m.id == id)
    }

    pub fn servo(&self, id: u8) -> Option<&ServoProfile> {
        self.servos.iter().find(|s| s.id == id)
    }

    pub fn telemetry_channel(&self, ch: u8) -> Option<&TelemetryChannelDef> {
        self.telemetry_channels.iter().find(|c| c.ch == ch)
    }

    /// Effective limits for one `0x32` mode: the profile range intersected with the runtime
    /// (gate) range — stricter wins, both sides must accept.
    pub fn effective_limits(&self, motor_id: u8, mode: u8, gate: LimitRange) -> Option<LimitRange> {
        let motor = self.motor(motor_id)?;
        if !motor.modes.contains(&mode) {
            return None;
        }
        let base = match mode {
            1 => motor.limits.speed_mmps,
            2 => motor.limits.position_mm,
            3 => motor.limits.open_loop_pct,
            // mode 0 is "stop": no magnitude to clamp.
            _ => return None,
        };
        let merged = base.intersect(&gate);
        (merged.min <= merged.max).then_some(merged)
    }

    /// Structural self-consistency; the loader refuses a profile that fails this.
    pub fn validate(&self) -> Result<(), Vec<ProfileIssue>> {
        let mut issues = Vec::new();
        let mut bad = |field: &str, message: String| issues.push(ProfileIssue { field: field.to_string(), message });

        if self.profile_version != PROFILE_SCHEMA_VERSION {
            bad("profile_version", format!("期望 {PROFILE_SCHEMA_VERSION}，得到 {}", self.profile_version));
        }
        if !self.device_model.is_empty() && !is_safe_model_name(&self.device_model) {
            bad("device_model", format!("不是合法的机型名: {:?}", self.device_model));
        }
        if !(50..=2000).contains(&self.action_timeout_ms) {
            bad("action_timeout_ms", format!("{} 超出 50..=2000 ms", self.action_timeout_ms));
        }
        if !(self.telem_motion_threshold.is_finite() && self.telem_motion_threshold > 0.0) {
            bad("telem_motion_threshold", format!("{} 必须为正数且有限", self.telem_motion_threshold));
        }
        if self.business_types.iter().any(|b| b.is_empty()) {
            bad("business_types", "业务类型不能为空字符串".into());
        }

        let mut seen_ch = std::collections::HashSet::new();
        for c in &self.telemetry_channels {
            if !seen_ch.insert(c.ch) {
                bad(&format!("telemetry_channels[0x{:02X}]", c.ch), "通道号重复".into());
            }
            if c.fields.is_empty() {
                bad(&format!("telemetry_channels[0x{:02X}].fields", c.ch), "通道没有任何字段".into());
            }
            if c.rate_divisor == Some(0) {
                bad(&format!("telemetry_channels[0x{:02X}].rate_divisor", c.ch), "除数不能为 0".into());
            }
            if c.rate_divisor.is_some() && c.fixed_hz.is_some() {
                bad(&format!("telemetry_channels[0x{:02X}]", c.ch), "rate_divisor 与 fixed_hz 只能二选一".into());
            }
            for (i, f) in c.fields.iter().enumerate() {
                if f.key.is_empty() {
                    bad(&format!("telemetry_channels[0x{:02X}].fields[{i}].key", c.ch), "字段名不能为空".into());
                }
                if f.kind == TelemetryFieldKind::Counter && f.wrap_mod.is_none() {
                    bad(&format!("telemetry_channels[0x{:02X}].fields[{i}]", c.ch), "计数字段必须声明 wrap_mod".into());
                }
            }
        }

        let mut seen_motor = std::collections::HashSet::new();
        for m in &self.motors {
            let path = format!("motors[id={}]", m.id);
            if !seen_motor.insert(m.id) {
                bad(&path, "motor_id 重复".into());
            }
            if m.modes.iter().any(|mode| !matches!(mode, 0..=3)) {
                bad(&format!("{path}.modes"), "模式只能是 0..=3".into());
            }
            if !matches!(m.kind, MotorKind::Lift) && m.modes.contains(&2) {
                bad(&format!("{path}.modes"), "非升降轴不允许位置模式 (mode=2)".into());
            }
            for (name, range) in [
                ("speed_mmps", m.limits.speed_mmps),
                ("position_mm", m.limits.position_mm),
                ("open_loop_pct", m.limits.open_loop_pct),
            ] {
                if !range.is_sane() {
                    bad(&format!("{path}.limits.{name}"), format!("区间非法: {range:?}"));
                }
            }
            if m.limits.open_loop_pct.max > 100.0 || m.limits.open_loop_pct.min < -100.0 {
                bad(&format!("{path}.limits.open_loop_pct"), "开环百分比必须落在 ±100 内".into());
            }
        }

        let mut seen_servo = std::collections::HashSet::new();
        for s in &self.servos {
            let path = format!("servos[id={}]", s.id);
            if !seen_servo.insert(s.id) {
                bad(&path, "servo_id 重复".into());
            }
            if !s.request_deg.is_sane() || !s.soft_limit_deg.is_sane() {
                bad(&format!("{path}.limits"), "角度区间非法".into());
                continue;
            }
            if s.soft_limit_deg.min < s.request_deg.min || s.soft_limit_deg.max > s.request_deg.max {
                bad(&format!("{path}.soft_limit_deg"), "软限位必须落在可请求范围内".into());
            }
            if !s.soft_limit_deg.contains(s.home_deg) {
                bad(&format!("{path}.home_deg"), format!("{} 不在软限位内", s.home_deg));
            }
        }

        let c = &self.chassis;
        if c.modes.iter().any(|mode| !matches!(mode, 0..=3)) {
            bad("chassis.modes", "模式只能是 0..=3".into());
        }
        if matches!(c.kind, ChassisKind::Diff) && c.modes.contains(&3) {
            bad("chassis.modes", "差速底盘不支持横移 (mode=3)".into());
        }
        if !c.speed_mmps.is_sane() || c.speed_mmps.min < 0.0 {
            bad("chassis.speed_mmps", format!("速度区间非法: {:?}", c.speed_mmps));
        }
        for (name, value) in [
            ("max_distance_mm", c.max_distance_mm),
            ("max_turn_deg", c.max_turn_deg),
            ("max_strafe_mm", c.max_strafe_mm),
            ("max_speed_mmps", c.max_speed_mmps),
        ] {
            if !(value.is_finite() && value >= 0.0) {
                bad(&format!("chassis.{name}"), format!("{value} 必须为非负有限值"));
            }
        }
        if c.max_speed_mmps > 0.0 && c.speed_mmps.min > c.max_speed_mmps {
            bad("chassis.speed_mmps", "速度下限高于 CHASSIS_V_MAX 上限".into());
        }
        // The rotation envelope is a different quantity (deg/s); it is only bounded by itself.
        if let Some(r) = c.rotate_speed_dps {
            if !r.is_sane() || r.min < 0.0 {
                bad("chassis.rotate_speed_dps", format!("角速度区间非法: {r:?}"));
            }
        }
        // A profile that accepts the turn mode but declares no rotation envelope would send the
        // translation envelope to a deg/s field — refuse the profile outright rather than let a
        // wrong unit reach the wire (see `gate::motion::effective_chassis_speed_limit`).
        if c.modes.contains(&2) && !self.is_generic() && c.rotate_speed_dps.is_none() {
            bad(
                "chassis.rotate_speed_dps",
                "底盘接受 mode=2（原地转向）但未声明角速度区间；0x34 的 speed 在 mode 2 下是 deg/s".into(),
            );
        }

        let overlap: Vec<&String> = self
            .params
            .shared
            .iter()
            .filter(|id| self.params.per_unit_calib.iter().any(|c| c == *id))
            .collect();
        if !overlap.is_empty() {
            bad("params", format!("参数同时出现在 shared 与 per_unit_calib: {overlap:?}"));
        }

        let a = &self.autotune;
        if a.enabled {
            if a.step_sizes.is_empty() {
                bad("autotune.step_sizes", "启用自动整定时必须给出阶跃幅度".into());
            }
            if a.step_sizes.iter().any(|v| !(v.is_finite() && *v > 0.0)) {
                bad("autotune.step_sizes", "阶跃幅度必须为正数".into());
            }
            if !(1.0..=100.0).contains(&a.max_overshoot_pct) {
                bad("autotune.max_overshoot_pct", format!("{} 超出 1..=100 %", a.max_overshoot_pct));
            }
            if a.max_rounds == 0 {
                bad("autotune.max_rounds", "至少允许一轮".into());
            }
            if a.speed_loop.kp.is_empty() && a.position_loop.kp.is_empty() {
                bad("autotune", "必须至少绑定一个控制环（speed_loop / position_loop）".into());
            }
            match a.actuator {
                AutotuneActuator::Chassis => {
                    if !a.preconditions.wheels_off_ground {
                        bad("autotune.preconditions.wheels_off_ground", "底盘整定必须确认车轮离地".into());
                    }
                }
                AutotuneActuator::Lift => {
                    if !a.preconditions.homed || !a.preconditions.start_mid_travel {
                        bad("autotune.preconditions", "升降整定必须已回零且从行程中部出发".into());
                    }
                    if a.soft_limit_mm.is_none() {
                        bad("autotune.soft_limit_mm", "升降整定必须给出软限位，否则无法急停保护".into());
                    }
                    // The guard must be reachable: a soft limit above the axis travel never fires,
                    // so the run would only ever be stopped by the axis hard limit (which the
                    // firmware answers with a rejection *and* a latched fault flag).
                    if let (Some(limit), Some(motor)) = (a.soft_limit_mm, self.motor(a.motor_id)) {
                        let travel = motor.limits.position_mm;
                        if travel.max > 0.0 && limit > travel.max {
                            bad(
                                "autotune.soft_limit_mm",
                                format!(
                                    "软限位 {limit} 超出该轴行程上限 {}（软限位保护永远不会触发）",
                                    travel.max
                                ),
                            );
                        }
                    }
                    if !a.preconditions.soft_limit_guard {
                        bad("autotune.preconditions.soft_limit_guard", "升降整定必须启用软限位保护".into());
                    }
                }
            }
            if self.motor(a.motor_id).is_none() {
                bad("autotune.motor_id", format!("{} 不在 motors 列表中", a.motor_id));
            }
        }

        if issues.is_empty() { Ok(()) } else { Err(issues) }
    }
}

impl Default for ActiveProfile {
    fn default() -> Self {
        Self::generic_v1_2()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Canonical shape of `config.sample/profiles/example_car_warman39.json` (payload slot).
    /// Kept in the test so the key names stay pinned to this module.
    pub(crate) const EXAMPLE_CAR_PAYLOAD: &str = r#"
    {
      "profile_version": 1,
      "device_model": "example_car_warman39",
      "display_name": "Example Car Warman39",
      "proto_ver": 259,
      "caps": 79,
      "business_types": ["car"],
      "action_timeout_ms": 250,
      "telem_motion_threshold": 1.0,
      "telemetry_channels": [
        {
          "ch": 16,
          "name": "diag",
          "label": "链路与底盘总览",
          "rate_divisor": 2,
          "fields": [
            { "key": "odom_x_mm", "label": "里程 X", "unit": "mm", "display_unit": "cm", "kind": "value", "decimals": 1 },
            { "key": "odom_y_mm", "label": "里程 Y", "unit": "mm", "display_unit": "cm", "kind": "value", "decimals": 1 },
            { "key": "yaw_deg", "label": "推算航向", "unit": "deg", "kind": "value", "decimals": 1 },
            { "key": "measured_v_mmps", "label": "实测速度", "unit": "mm/s", "kind": "measured", "decimals": 1 },
            { "key": "at8236_total_frames_mod24", "label": "编码器总帧", "unit": "cnt", "kind": "counter", "wrap_mod": 16777216 },
            { "key": "at8236_cmd_busy_mod24", "label": "编码器忙帧", "unit": "cnt", "kind": "counter", "wrap_mod": 16777216 },
            { "key": "tx_drops_mod24", "label": "发送丢帧", "unit": "cnt", "kind": "counter", "wrap_mod": 16777216 }
          ],
          "notes": "yaw_deg 为编码器里程计推算；计数值模 2^24"
        },
        {
          "ch": 17,
          "name": "motor",
          "label": "单电机闭环",
          "rate_divisor": 1,
          "fields": [
            { "key": "motor_id", "label": "电机", "unit": "", "kind": "value" },
            { "key": "target", "label": "目标", "unit": "mm/s", "kind": "setpoint", "decimals": 1 },
            { "key": "measured", "label": "实测", "unit": "mm/s", "kind": "measured", "decimals": 1 },
            { "key": "output_pct", "label": "输出", "unit": "%", "kind": "value", "decimals": 1 },
            { "key": "encoder_count_mod24", "label": "编码器计数", "unit": "cnt", "kind": "counter", "wrap_mod": 16777216 }
          ]
        },
        {
          "ch": 18,
          "name": "servo",
          "label": "舵机与升降",
          "fixed_hz": 10.0,
          "fields": [
            { "key": "servo_cur_deg", "label": "铲斗当前", "unit": "deg", "kind": "measured", "decimals": 1 },
            { "key": "servo_tgt_deg", "label": "铲斗目标", "unit": "deg", "kind": "setpoint", "decimals": 1 },
            { "key": "lift_pos_mm", "label": "升降位置", "unit": "mm", "display_unit": "cm", "kind": "measured", "decimals": 1 },
            { "key": "lift_tgt_mm", "label": "升降目标", "unit": "mm", "display_unit": "cm", "kind": "setpoint", "decimals": 1 }
          ]
        }
      ],
      "motors": [
        { "id": 0, "name": "左前轮", "kind": "wheel", "modes": [0, 1, 3], "unit": "mm/s",
          "limits": { "speed_mmps": { "min": -400.0, "max": 400.0 }, "position_mm": { "min": 0.0, "max": 0.0 }, "open_loop_pct": { "min": -100.0, "max": 100.0 } },
          "encoder_cpr": 330, "inv_bit": 0 },
        { "id": 1, "name": "左后轮", "kind": "wheel", "modes": [0, 1, 3], "unit": "mm/s",
          "limits": { "speed_mmps": { "min": -400.0, "max": 400.0 }, "position_mm": { "min": 0.0, "max": 0.0 }, "open_loop_pct": { "min": -100.0, "max": 100.0 } },
          "encoder_cpr": 330, "inv_bit": 1 },
        { "id": 2, "name": "右前轮", "kind": "wheel", "modes": [0, 1, 3], "unit": "mm/s",
          "limits": { "speed_mmps": { "min": -400.0, "max": 400.0 }, "position_mm": { "min": 0.0, "max": 0.0 }, "open_loop_pct": { "min": -100.0, "max": 100.0 } },
          "encoder_cpr": 330, "inv_bit": 2 },
        { "id": 3, "name": "右后轮", "kind": "wheel", "modes": [0, 1, 3], "unit": "mm/s",
          "limits": { "speed_mmps": { "min": -400.0, "max": 400.0 }, "position_mm": { "min": 0.0, "max": 0.0 }, "open_loop_pct": { "min": -100.0, "max": 100.0 } },
          "encoder_cpr": 330, "inv_bit": 3 },
        { "id": 4, "name": "升降", "kind": "lift", "modes": [0, 2], "unit": "mm/s",
          "limits": { "speed_mmps": { "min": -80.0, "max": 80.0 }, "position_mm": { "min": 0.0, "max": 253.0 }, "open_loop_pct": { "min": -30.0, "max": 30.0 } } }
      ],
      "servos": [
        { "id": 0, "name": "铲斗", "unit": "deg", "request_deg": { "min": 90.0, "max": 180.0 }, "soft_limit_deg": { "min": 90.0, "max": 180.0 }, "home_deg": 135.0, "max_duration_ms": 5000 }
      ],
      "chassis": { "kind": "diff", "modes": [0, 1, 2], "max_distance_mm": 2000.0, "max_turn_deg": 360.0, "max_strafe_mm": 0.0, "speed_mmps": { "min": 30.0, "max": 400.0 }, "max_speed_mmps": 400.0, "rotate_speed_dps": { "min": 5.0, "max": 90.0 } },
      "params": {
        "shared": ["LIFT_POS_KP", "LIFT_POS_KI", "LIFT_POS_KD", "LIFT_SPD_KP", "LIFT_SPD_KI", "LIFT_SPD_KD", "HEADING_KP", "CHASSIS_V_MAX", "CHASSIS_ACC", "WHEEL_DIA_MM", "ENC_CPR", "FB_GUARD_EN"],
        "per_unit_calib": ["INV_MASK", "WHEEL_MAP_ID", "BUCKET_ZERO"]
      },
      "autotune": {
        "enabled": true,
        "actuator": "lift",
        "motor_id": 4,
        "step_sizes": [30.0, 60.0],
        "step_hold_ms": 1500,
        "settle_ms": 800,
        "max_overshoot_pct": 50.0,
        "speed_loop": { "kp": "LIFT_SPD_KP", "ki": "LIFT_SPD_KI", "kd": "LIFT_SPD_KD" },
        "position_loop": { "kp": "LIFT_POS_KP", "ki": "LIFT_POS_KI", "kd": "LIFT_POS_KD" },
        "soft_limit_mm": 200.0,
        "max_rounds": 4,
        "preconditions": { "wheels_off_ground": false, "homed": true, "start_mid_travel": true, "soft_limit_guard": true }
      }
    }
    "#;

    fn example() -> ActiveProfile {
        let profile = ActiveProfile::from_json_str(EXAMPLE_CAR_PAYLOAD).expect("canonical profile parses");
        profile.validate().expect("canonical profile validates");
        profile
    }

    /// The shipped `config.sample/profiles/generic_v1_2.json` must be byte-for-byte the
    /// code fallback, so an unknown model and a matched-but-empty profile stay identical.
    #[test]
    fn generic_profile_file_matches_the_code_fallback() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.sample/profiles/generic_v1_2.json");
        let text = std::fs::read_to_string(&path).expect("config.sample/profiles/generic_v1_2.json is checked in");
        let from_file = ActiveProfile::from_json_str(&text).expect("sealed generic profile parses");
        assert_eq!(from_file, ActiveProfile::generic_v1_2());
    }

    /// Write `payload` to `config_dir/profiles/<model>.json`, then seal it with the real
    /// `store` envelope so the loader sees a `BTDV` header + crc32.
    fn write_profile(config_dir: &Path, model: &str, payload: &str) -> PathBuf {
        let path = profile_path(config_dir, model).expect("test model names are safe");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = format!(
            "{{\"_header\":{{\"magic\":\"BTDV\",\"schema_version\":1,\"payload_len\":0,\"crc32\":0}},\"payload\":{payload}}}"
        );
        std::fs::write(&path, body).unwrap();
        store::seal_file(&path).unwrap();
        path
    }

    #[test]
    fn load_for_reads_a_sealed_profile() {
        let dir = tempfile::tempdir().unwrap();
        write_profile(dir.path(), "example_car_warman39", EXAMPLE_CAR_PAYLOAD);
        let (profile, error) = ActiveProfile::load_for(dir.path(), "example_car_warman39");
        assert!(error.is_none(), "{error:?}");
        assert_eq!(profile.device_model, "example_car_warman39");
        assert!(!profile.is_generic());
    }

    #[test]
    fn load_for_rejects_a_tampered_payload_and_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_profile(dir.path(), "example_car_warman39", EXAMPLE_CAR_PAYLOAD);
        // Hand-edit the payload without resealing: crc32 no longer matches the bytes.
        let text = std::fs::read_to_string(&path).unwrap();
        let tampered = text.replacen("\"caps\": 79", "\"caps\": 4095", 1);
        assert_ne!(tampered, text, "the marker must be present in the sealed payload");
        std::fs::write(&path, tampered).unwrap();
        let (profile, error) = ActiveProfile::load_for(dir.path(), "example_car_warman39");
        assert!(profile.is_generic() && profile.caps == 0);
        assert!(matches!(error, Some(ProfileError::Seal(_))), "{error:?}");
    }

    #[test]
    fn load_for_refuses_an_unsafe_model_name() {
        let dir = tempfile::tempdir().unwrap();
        let long = "x".repeat(33);
        for bad in ["../evil", "a/b", "a\\b", "c:d", "..", long.as_str()] {
            let (profile, error) = ActiveProfile::load_for(dir.path(), bad);
            assert!(profile.is_generic(), "{bad:?} must fall back");
            assert!(matches!(error, Some(ProfileError::UnsafeModel { .. })), "{bad:?}: {error:?}");
        }
    }

    #[test]
    fn load_for_falls_back_on_a_malformed_payload_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        // Sealed but structurally incomplete: the seal is fine, `validate`/parse is not.
        write_profile(dir.path(), "broken", "{\"profile_version\":1}");
        let (profile, error) = ActiveProfile::load_for(dir.path(), "broken");
        assert!(profile.is_generic());
        assert!(matches!(error, Some(ProfileError::Invalid { .. }) | Some(ProfileError::Parse { .. })), "{error:?}");

        // A missing file is also a silent, non-panicking fallback.
        let (missing, error) = ActiveProfile::load_for(dir.path(), "never_seen");
        assert!(missing.is_generic() && error.is_some());
        assert_eq!(missing, ActiveProfile::generic_v1_2());
    }

    #[test]
    fn canonical_example_car_profile_parses_and_validates() {
        let p = example();
        assert_eq!(p.device_model, "example_car_warman39");
        assert_eq!(p.proto_ver, 0x0103);
        assert_eq!(p.caps, 0x4F);
        assert_eq!(p.action_timeout_ms, DEFAULT_ACTION_TIMEOUT_MS);
        assert_eq!(p.motors.len(), 5);
        assert_eq!(p.motor(4).unwrap().kind, MotorKind::Lift);
        assert_eq!(p.servo(0).unwrap().home_deg, 135.0);
        assert!(!p.is_generic());
        assert_eq!(p.params.shared.len() + p.params.per_unit_calib.len(), 15);
        // No REPORT_HZ anywhere (appendix A v1.3 §5).
        let text = serde_json::to_string(&p).unwrap();
        assert!(!text.contains("REPORT_HZ"), "上报频率由 CMD_REPORT_RATE 控制");
        assert!(text.contains("LIFT_POS_KP") && text.contains("BUCKET_ZERO"));
    }

    #[test]
    fn profile_round_trips_through_serde() {
        let p = example();
        let text = serde_json::to_string(&p).unwrap();
        assert_eq!(ActiveProfile::from_json_str(&text).unwrap(), p);
    }

    #[test]
    fn sealed_dual_slot_shape_is_accepted() {
        let wrapped = format!(r#"{{"_header":{{"magic":"BTDV"}},"payload":{EXAMPLE_CAR_PAYLOAD}}}"#);
        let p = ActiveProfile::from_json_str(&wrapped).unwrap();
        assert_eq!(p.device_model, "example_car_warman39");
    }

    #[test]
    fn defaults_fill_in_the_optional_timeouts() {
        let minimal = EXAMPLE_CAR_PAYLOAD
            .replace(r#""action_timeout_ms": 250,"#, "")
            .replace(r#""telem_motion_threshold": 1.0,"#, "");
        let p = ActiveProfile::from_json_str(&minimal).unwrap();
        assert_eq!(p.action_timeout_ms, DEFAULT_ACTION_TIMEOUT_MS);
        assert_eq!(p.telem_motion_threshold, DEFAULT_TELEM_MOTION_THRESHOLD);
    }

    #[test]
    fn generic_fallback_offers_no_motion() {
        let g = ActiveProfile::generic_v1_2();
        assert!(g.is_generic());
        assert_eq!(g.caps, 0);
        assert_eq!(g.proto_ver, 0x0100);
        assert!(g.motors.is_empty() && g.servos.is_empty());
        assert!(g.chassis.modes.is_empty());
        assert!(g.telemetry_channels.is_empty(), "空表示继续使用蓝牙型号遥测表");
        assert!(!g.autotune.enabled);
        assert!(g.validate().is_ok());
        assert!(g.effective_limits(0, 1, LimitRange::new(-100.0, 100.0)).is_none());
        assert_eq!(ActiveProfile::default(), g);
    }

    #[test]
    fn effective_limits_take_the_stricter_side() {
        let p = example();
        // Gate is stricter on the open loop, profile is stricter on speed.
        assert_eq!(p.effective_limits(0, 3, LimitRange::new(-20.0, 20.0)).unwrap(), LimitRange::new(-20.0, 20.0));
        assert_eq!(p.effective_limits(0, 1, LimitRange::new(-1000.0, 1000.0)).unwrap(), LimitRange::new(-400.0, 400.0));
        // Disjoint ranges must collapse, not silently pick a side.
        let disjoint = p.effective_limits(0, 1, LimitRange::new(500.0, 600.0));
        assert!(disjoint.is_none(), "无交集时不得放行");
        // mode 2 is refused for a wheel.
        assert!(p.effective_limits(0, 2, LimitRange::new(0.0, 300.0)).is_none());
        // and accepted for the lift — where the profile is the stricter side: the lift travel is
        // pinned to the firmware's `LIFT_TRAVEL_MAX_MM`, so a gate range wider than that gains
        // nothing (out-of-range positions are refused *and* latch a fault flag on the device).
        assert_eq!(p.effective_limits(4, 2, LimitRange::new(0.0, 300.0)).unwrap(), LimitRange::new(0.0, 253.0));
    }

    #[test]
    fn conservative_limits_match_the_unknown_model_rule() {
        let l = MotorLimits::conservative();
        assert_eq!(l.open_loop_pct, LimitRange::new(-20.0, 20.0));
        assert_eq!(l.speed_mmps, LimitRange::new(-200.0, 200.0));
        assert_eq!(l.position_mm, LimitRange::new(0.0, 0.0));
    }

    #[test]
    fn validation_rejects_unsafe_profiles() {
        fn issues_of(mutate: impl FnOnce(&mut ActiveProfile)) -> Vec<ProfileIssue> {
            let mut p = example();
            mutate(&mut p);
            p.validate().expect_err("must be refused")
        }

        // Overlapping parameter groups.
        assert!(issues_of(|p| p.params.shared.push("BUCKET_ZERO".into())).iter().any(|i| i.field == "params"));
        // A wheel asking for the position loop.
        assert!(issues_of(|p| p.motors[0].modes = vec![0, 1, 2]).iter().any(|i| i.field == "motors[id=0].modes"));
        // Open loop beyond ±100 %.
        assert!(issues_of(|p| p.motors[0].limits.open_loop_pct = LimitRange::new(-150.0, 150.0))
            .iter()
            .any(|i| i.field.ends_with("open_loop_pct")));
        // A home angle outside the soft limits.
        assert!(issues_of(|p| p.servos[0].home_deg = 220.0).iter().any(|i| i.field == "servos[id=0].home_deg"));
        // A diff chassis claiming strafe.
        assert!(issues_of(|p| p.chassis.modes.push(3)).iter().any(|i| i.field == "chassis.modes"));
        // A counter field without wrap_mod.
        assert!(issues_of(|p| p.telemetry_channels[0].fields[4].wrap_mod = None).iter().any(|i| i.message.contains("wrap_mod")));
        // Auto-tune enabled without any guard.
        assert!(issues_of(|p| {
            let a = &mut p.autotune;
            a.preconditions = AutotunePreconditions { wheels_off_ground: false, homed: false, start_mid_travel: false, soft_limit_guard: false };
        })
        .iter()
        .any(|i| i.field.starts_with("autotune")));
        // Unknown profile schema version.
        assert!(issues_of(|p| p.profile_version = 99).iter().any(|i| i.field == "profile_version"));
        // Channels must not repeat.
        assert!(issues_of(|p| {
            let c = p.telemetry_channels[0].clone();
            p.telemetry_channels.push(c);
        })
        .iter()
        .any(|i| i.message == "通道号重复"));
    }

    #[test]
    fn model_names_stay_inside_the_profiles_directory() {
        assert!(is_safe_model_name("example_car_warman39"));
        assert!(is_safe_model_name("HC-05"));
        assert!(!is_safe_model_name(""));
        assert!(!is_safe_model_name(".."));
        assert!(!is_safe_model_name("../secrets"));
        assert!(!is_safe_model_name("a/b"));
        assert!(!is_safe_model_name("a\\b"));
        assert!(!is_safe_model_name("c:car"));
        assert!(!is_safe_model_name("车"));
        assert!(!is_safe_model_name(&"x".repeat(33)));

        let dir = Path::new("C:/cfg");
        assert_eq!(profile_path(dir, "example_car_warman39").unwrap(), dir.join("profiles/example_car_warman39.json"));
        assert!(profile_path(dir, "../evil").is_none());
    }

    #[test]
    fn malformed_json_is_a_parse_error_not_a_fallback_silence() {
        let err = ActiveProfile::from_json_str(r#"{"device_model": 5}"#).unwrap_err();
        assert!(matches!(err, ProfileError::Parse { .. }));
        assert_eq!(err.code(), errors::PARAM_TABLE_INVALID);
        assert!(err.issues().is_empty());
        // A missing required key is a parse error too: the host must notice, not guess.
        let without_autotune = EXAMPLE_CAR_PAYLOAD.replace("\"autotune\"", "\"autotune_disabled\"");
        assert!(ActiveProfile::from_json_str(&without_autotune).is_err());
    }
}
