//! `0x32..0x34` motion limiting (T1): the allowed magnitude of a v1.3 action is the
//! **intersection of the device profile and the gate envelope** — the stricter side wins, and
//! an empty intersection refuses the action. Spec: `docs/ws_v13_contract.md` §4 铁律 5.
//!
//! Inputs:
//!
//! * the negotiated [`ActiveProfile`] (from `config/profiles/<device_model>.json`);
//! * the **gate envelope** `gate` — the magnitude range the existing gate rules impose on that
//!   motion. The caller derives it from the loaded `config/gate/{general,model/<模块>,device}`
//!   layer (today those files carry no motion magnitudes, so the envelope is the profile bound
//!   alone); threading it through here keeps "Profile ∩ gate" in one place, so tightening the
//!   gate files later needs no change to this module.
//!
//! Capability gating is deliberately **not** done here: `protocol::caps_allow` is the single
//! send-point check (Wave‑1 铁律), and this module only computes the magnitude envelope. An
//! unknown `device_model` (the `generic_v1_2` fallback) is bounded by
//! [`MotorLimits::conservative`] — ±20 % open loop, ±200 mm/s speed — and still intersected
//! with `gate`.
//!
//! Two invariants hold whatever the profile and ranges say:
//!
//! * `mode = 0` (stop) is never limited — see [`is_never_limited`];
//! * `CMD_ESTOP (0x31)` is not a `0x32..0x34` action, so it never reaches this module.

use errors::{DOWNSTREAM_OUT_OF_RANGE, GATE_RULE_VIOLATION};
use pdef::{
    ActiveProfile, ChassisKind, LimitRange, MotorLimits, UNKNOWN_MODEL_MAX_SPEED_MMPS, UNKNOWN_MODEL_MAX_TURN_DPS,
};

/// `mode = 0` on `0x32`/`0x34`: stop. Never refused; the allowed magnitude is pinned to 0.
pub const MODE_STOP: u8 = 0;

/// The range returned for a stop: the target is fixed at 0, so `clamp` collapses anything to 0.
const STOP_RANGE: LimitRange = LimitRange::new(0.0, 0.0);

/// Which action a refusal is about, so the caller can write an accurate log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionTarget {
    /// `0x32` `motor.ctrl` for `motor_id`.
    Motor(u8),
    /// `0x33` `servo.ctrl` for `servo_id`.
    Servo(u8),
    /// `0x34` `chassis.move` (no per-target id).
    Chassis,
}

/// Why the gate refused a moving action. `code()` maps every variant to an **existing** error
/// code (`docs/error-codes.md`); the gate never invents one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionDenied {
    /// The id is not defined by this profile (and the profile is not the generic fallback).
    UnknownTarget { target: MotionTarget },
    /// The `mode` byte is not accepted by this target (wheel `mode = 2`, diff chassis
    /// `mode = 3`, …).
    ModeNotAccepted { target: MotionTarget, mode: u8 },
    /// Profile and gate have no overlap: the action cannot run inside both at once.
    NoIntersection { target: MotionTarget, mode: u8 },
    /// This `mode` moves, but the profile declares no **speed envelope** for it — the quantity
    /// the wire `speed` field carries is undefined for this mode on this machine (`0x34` reuses
    /// one field for mm/s and deg/s). Sending the translation envelope to a rotation mode is a
    /// silent unit mismatch, so the action is refused instead.
    SpeedNotDeclared { target: MotionTarget, mode: u8 },
    /// A **moving** `mode` (`1`/`2`/`3`) with `value == 0`: the firmware answers `1 (Range)` —
    /// both `ChassisMotion_MoveStraight` and `ChassisMotion_Turn` treat a zero target as invalid.
    /// Stop is `mode = 0`; refusing here keeps that off the wire.
    ZeroMovingValue { target: MotionTarget, mode: u8 },
}

impl MotionDenied {
    pub fn code(&self) -> u16 {
        match self {
            // The host refuses to send a value/mode the device will not accept (2002).
            MotionDenied::UnknownTarget { .. }
            | MotionDenied::ModeNotAccepted { .. }
            | MotionDenied::SpeedNotDeclared { .. }
            | MotionDenied::ZeroMovingValue { .. } => DOWNSTREAM_OUT_OF_RANGE,
            // "违背门禁规则，操作被拒绝" (contract §4 铁律 5: 无交集即拒绝) — 3002.
            MotionDenied::NoIntersection { .. } => GATE_RULE_VIOLATION,
        }
    }

    /// The action the refusal is about.
    pub fn target(&self) -> MotionTarget {
        match self {
            MotionDenied::UnknownTarget { target }
            | MotionDenied::ModeNotAccepted { target, .. }
            | MotionDenied::NoIntersection { target, .. }
            | MotionDenied::SpeedNotDeclared { target, .. }
            | MotionDenied::ZeroMovingValue { target, .. } => *target,
        }
    }
}

/// Why a motion command was refused, in the operator's words. The host puts this straight into
/// the WS error payload, so it names the actuator and the mode rather than an internal variant.
impl std::fmt::Display for MotionDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MotionDenied::UnknownTarget { target } => {
                write!(f, "该机型未定义执行器 {target:?}，拒绝下发运动指令")
            }
            MotionDenied::ModeNotAccepted { target, mode } => {
                write!(f, "执行器 {target:?} 不接受模式 {mode}，拒绝下发")
            }
            MotionDenied::NoIntersection { target, mode } => {
                write!(f, "Profile 与门禁在 {target:?} 模式 {mode} 上无交集，拒绝下发")
            }
            MotionDenied::SpeedNotDeclared { target, mode } => {
                write!(
                    f,
                    "该机型未声明 {target:?} 模式 {mode} 的速度区间（0x34 的 speed 在 mode 2 下是 deg/s，\
                     在 mode 1/3 下是 mm/s），拒绝下发"
                )
            }
            MotionDenied::ZeroMovingValue { target, mode } => {
                write!(
                    f,
                    "{target:?} 模式 {mode} 的目标为 0（固件对运动指令的 0 目标回 Range）；不动的语义请用停止 (mode 0)"
                )
            }
        }
    }
}

/// `true` when `mode` must never be refused by the limiter: `mode = 0` (stop). `CMD_ESTOP
/// (0x31)` is not a magnitude command, so it is never routed here at all.
pub const fn is_never_limited(mode: u8) -> bool {
    mode == MODE_STOP
}

fn intersect_or_refuse(
    base: LimitRange,
    gate: LimitRange,
    target: MotionTarget,
    mode: u8,
) -> Result<LimitRange, MotionDenied> {
    let merged = base.intersect(&gate);
    if merged.min > merged.max {
        return Err(MotionDenied::NoIntersection { target, mode });
    }
    Ok(merged)
}

/// Allowed magnitude for `0x32` `motor.ctrl`, intersected with the gate envelope.
///
/// * `mode = 0` → stop, always `Ok` (magnitude pinned to 0);
/// * a wheel never accepts `mode = 2` (only the lift has a position loop);
/// * a matched model uses its own [`MotorProfile`](pdef::MotorProfile) limits;
/// * an unknown model (the `generic_v1_2` fallback) is bounded by
///   [`MotorLimits::conservative`] (±20 % open loop, ±200 mm/s speed) and **still** intersected
///   with `gate`.
pub fn effective_motor_limit(
    profile: &ActiveProfile,
    motor_id: u8,
    mode: u8,
    gate: LimitRange,
) -> Result<LimitRange, MotionDenied> {
    let target = MotionTarget::Motor(motor_id);
    if mode == MODE_STOP {
        return Ok(STOP_RANGE);
    }
    let refuse_mode = || MotionDenied::ModeNotAccepted { target, mode };
    let base = match profile.motor(motor_id) {
        Some(motor) => {
            if !motor.modes.contains(&mode) {
                return Err(refuse_mode());
            }
            match mode {
                1 => motor.limits.speed_mmps,
                2 => motor.limits.position_mm,
                3 => motor.limits.open_loop_pct,
                _ => return Err(refuse_mode()),
            }
        }
        // Unknown model: conservative ceilings, wheel modes. Position (`mode = 2`) needs a known
        // axis length, so it is never guessed.
        None if profile.is_generic() => {
            let conservative = MotorLimits::conservative();
            match mode {
                1 => conservative.speed_mmps,
                3 => conservative.open_loop_pct,
                _ => return Err(refuse_mode()),
            }
        }
        None => return Err(MotionDenied::UnknownTarget { target }),
    };
    intersect_or_refuse(base, gate, target, mode)
}

/// Allowed magnitude for `0x34` `chassis.move`, intersected with the gate envelope.
///
/// * `mode = 0` → stop, always `Ok`;
/// * `mode = 3` (strafe) is refused unless the chassis is mecanum — a differential base cannot
///   move sideways;
/// * a matched model uses its [`ChassisProfile`](pdef::ChassisProfile) travel/turn/strafe bounds;
/// * an unknown model assumes a differential base (no strafe) and a conservative ±200 magnitude,
///   still intersected with `gate`.
pub fn effective_chassis_limit(
    profile: &ActiveProfile,
    mode: u8,
    gate: LimitRange,
) -> Result<LimitRange, MotionDenied> {
    let target = MotionTarget::Chassis;
    if mode == MODE_STOP {
        return Ok(STOP_RANGE);
    }
    let refuse_mode = || MotionDenied::ModeNotAccepted { target, mode };

    let base = if profile.is_generic() {
        // No geometry: assume a differential base and a conservative ±200 magnitude.
        match mode {
            1 | 2 => LimitRange::new(-UNKNOWN_MODEL_MAX_SPEED_MMPS, UNKNOWN_MODEL_MAX_SPEED_MMPS),
            _ => return Err(refuse_mode()),
        }
    } else {
        let chassis = &profile.chassis;
        if mode == 3 && chassis.kind != ChassisKind::Mecanum {
            return Err(refuse_mode());
        }
        if !chassis.modes.contains(&mode) {
            return Err(refuse_mode());
        }
        match mode {
            1 => LimitRange::new(-chassis.max_distance_mm, chassis.max_distance_mm),
            2 => LimitRange::new(-chassis.max_turn_deg, chassis.max_turn_deg),
            3 => LimitRange::new(-chassis.max_strafe_mm, chassis.max_strafe_mm),
            _ => return Err(refuse_mode()),
        }
    };
    intersect_or_refuse(base, gate, target, mode)
}

/// A **moving** `0x34` mode with a zero target: the firmware refuses it (`1 Range`), so the host
/// does too instead of round-tripping a guaranteed rejection. `mode 0` (stop) is the command that
/// means "don't move"; its target is pinned to 0 by [`effective_chassis_limit`] and always passes.
pub fn refuse_zero_moving_value(mode: u8, value: f32) -> Option<MotionDenied> {
    (mode != MODE_STOP && value == 0.0)
        .then_some(MotionDenied::ZeroMovingValue { target: MotionTarget::Chassis, mode })
}

/// Allowed magnitude for the `0x34` **`speed`** field of a given `mode`, intersected with `gate`.
///
/// One wire field carries two physical quantities, so the envelope must be picked **by mode**:
/// translation modes (`1` travel / `3` strafe) take **mm/s**, the rotation mode (`2`) takes
/// **deg/s**. Applying the translation range to `mode = 2` is exactly how a request of `400`
/// (meaning mm/s) becomes `90` deg/s on the device with `result = 0` and no complaint.
///
/// * `mode = 0` → stop, the target is pinned to 0 so the speed is irrelevant;
/// * a matched model uses `chassis.speed_mmps` / `chassis.rotate_speed_dps` — and a mode that
///   moves but has no declared envelope is **refused** ([`MotionDenied::SpeedNotDeclared`]);
/// * an unknown model takes the symmetric conservative ceilings
///   ([`UNKNOWN_MODEL_MAX_SPEED_MMPS`] / [`UNKNOWN_MODEL_MAX_TURN_DPS`]) and is still intersected
///   with `gate`.
pub fn effective_chassis_speed_limit(
    profile: &ActiveProfile,
    mode: u8,
    gate: LimitRange,
) -> Result<LimitRange, MotionDenied> {
    let target = MotionTarget::Chassis;
    if mode == MODE_STOP {
        return Ok(STOP_RANGE);
    }
    let base = if profile.is_generic() {
        match mode {
            1 | 3 => LimitRange::new(-UNKNOWN_MODEL_MAX_SPEED_MMPS, UNKNOWN_MODEL_MAX_SPEED_MMPS),
            2 => LimitRange::new(-UNKNOWN_MODEL_MAX_TURN_DPS, UNKNOWN_MODEL_MAX_TURN_DPS),
            _ => return Err(MotionDenied::ModeNotAccepted { target, mode }),
        }
    } else {
        let chassis = &profile.chassis;
        if !chassis.modes.contains(&mode) {
            return Err(MotionDenied::ModeNotAccepted { target, mode });
        }
        match mode {
            1 | 3 => chassis.speed_mmps,
            2 => chassis.rotate_speed_dps.ok_or(MotionDenied::SpeedNotDeclared { target, mode })?,
            _ => return Err(MotionDenied::ModeNotAccepted { target, mode }),
        }
    };
    // A zero-width / non-positive envelope means "not declared": clamp-to-zero would look like a
    // working command that never moves, and passing it through unchanged is fail-open.
    if !base.is_sane() || base.max <= 0.0 {
        return Err(MotionDenied::SpeedNotDeclared { target, mode });
    }
    intersect_or_refuse(base, gate, target, mode)
}

/// Allowed angle for `0x33` `servo.ctrl`, intersected with the gate envelope.
///
/// The profile's `request_deg` is the accepted angle window (the firmware's `clamped_deg` still
/// mirrors `soft_limit_deg`); an unknown model has no servos and is refused.
pub fn effective_servo_limit(
    profile: &ActiveProfile,
    servo_id: u8,
    gate: LimitRange,
) -> Result<LimitRange, MotionDenied> {
    let target = MotionTarget::Servo(servo_id);
    let servo = profile.servo(servo_id).ok_or(MotionDenied::UnknownTarget { target })?;
    // `mode` is not a servo concept; the `0` here is a placeholder for the log line.
    intersect_or_refuse(servo.request_deg, gate, target, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The gate envelope when the loaded gate rules impose no extra magnitude.
    const GATE_OPEN: LimitRange = LimitRange::new(-10_000.0, 10_000.0);

    /// The shipped, sealed Example_Car profile — loaded exactly as the host loads it.
    fn example() -> ActiveProfile {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.sample/profiles/example_car_warman39.json");
        ActiveProfile::load(&path).expect("config.sample/profiles/example_car_warman39.json is checked in and sealed")
    }

    // ---- stop + estop invariant --------------------------------------------------------

    #[test]
    fn stop_is_never_limited() {
        assert!(is_never_limited(MODE_STOP));
        assert!(!is_never_limited(1));
        assert_eq!(effective_motor_limit(&example(), 0, 0, GATE_OPEN).unwrap(), STOP_RANGE);
        assert_eq!(effective_chassis_limit(&example(), 0, GATE_OPEN).unwrap(), STOP_RANGE);
    }

    // ---- motor (0x32) ------------------------------------------------------------------

    #[test]
    fn profile_and_gate_take_the_stricter_side() {
        let p = example();
        // Gate is stricter on the open loop, profile is stricter on speed.
        assert_eq!(
            effective_motor_limit(&p, 0, 3, LimitRange::new(-20.0, 20.0)).unwrap(),
            LimitRange::new(-20.0, 20.0)
        );
        assert_eq!(
            effective_motor_limit(&p, 0, 1, LimitRange::new(-1000.0, 1000.0)).unwrap(),
            LimitRange::new(-400.0, 400.0)
        );
    }

    #[test]
    fn empty_intersection_is_refused() {
        let p = example();
        let denied = effective_motor_limit(&p, 0, 1, LimitRange::new(500.0, 600.0)).unwrap_err();
        assert_eq!(denied.code(), GATE_RULE_VIOLATION);
        assert_eq!(denied.target(), MotionTarget::Motor(0));
    }

    #[test]
    fn a_wheel_never_accepts_a_position_mode() {
        let p = example();
        assert_eq!(
            effective_motor_limit(&p, 0, 2, GATE_OPEN).unwrap_err(),
            MotionDenied::ModeNotAccepted { target: MotionTarget::Motor(0), mode: 2 }
        );
        // The lift does accept it.
        assert!(effective_motor_limit(&p, 4, 2, LimitRange::new(0.0, 300.0)).is_ok());
    }

    #[test]
    fn unknown_model_uses_conservative_motor_limits_and_still_intersects_the_gate() {
        let generic = ActiveProfile::generic_v1_2();
        // Open loop: conservative ±20 %, gate ±15 % is stricter.
        assert_eq!(
            effective_motor_limit(&generic, 0, 3, LimitRange::new(-15.0, 15.0)).unwrap(),
            LimitRange::new(-15.0, 15.0)
        );
        // Speed: conservative ±200 mm/s is stricter than a wide gate.
        assert_eq!(
            effective_motor_limit(&generic, 0, 1, GATE_OPEN).unwrap(),
            LimitRange::new(-200.0, 200.0)
        );
        // A gate inside the conservative band passes untouched.
        assert_eq!(
            effective_motor_limit(&generic, 0, 1, LimitRange::new(-100.0, 100.0)).unwrap(),
            LimitRange::new(-100.0, 100.0)
        );
        // Position is never guessed for an unknown model.
        assert!(matches!(
            effective_motor_limit(&generic, 0, 2, GATE_OPEN),
            Err(MotionDenied::ModeNotAccepted { .. })
        ));
    }

    // ---- chassis (0x34) ----------------------------------------------------------------

    #[test]
    fn a_differential_chassis_refuses_to_strafe() {
        let p = example();
        assert!(matches!(
            effective_chassis_limit(&p, 3, GATE_OPEN),
            Err(MotionDenied::ModeNotAccepted { target: MotionTarget::Chassis, mode: 3 })
        ));
        // Forward/back and turn stay inside the profile travel bounds.
        assert_eq!(effective_chassis_limit(&p, 1, GATE_OPEN).unwrap(), LimitRange::new(-2000.0, 2000.0));
        assert_eq!(effective_chassis_limit(&p, 2, GATE_OPEN).unwrap(), LimitRange::new(-360.0, 360.0));
    }

    #[test]
    fn chassis_gate_and_profile_intersect() {
        let p = example();
        // gate stricter than the profile's ±2000 travel.
        assert_eq!(
            effective_chassis_limit(&p, 1, LimitRange::new(-500.0, 500.0)).unwrap(),
            LimitRange::new(-500.0, 500.0)
        );
        // disjoint → refused.
        let denied = effective_chassis_limit(&p, 1, LimitRange::new(3000.0, 4000.0)).unwrap_err();
        assert_eq!(denied.code(), GATE_RULE_VIOLATION);
    }

    #[test]
    fn unknown_chassis_assumes_differential_and_stays_conservative() {
        let generic = ActiveProfile::generic_v1_2();
        assert_eq!(
            effective_chassis_limit(&generic, 1, GATE_OPEN).unwrap(),
            LimitRange::new(-200.0, 200.0)
        );
        assert!(matches!(
            effective_chassis_limit(&generic, 3, GATE_OPEN),
            Err(MotionDenied::ModeNotAccepted { .. })
        ));
    }

    // ---- chassis speed: one field, two quantities --------------------------------------

    /// `0x34` reuses `speed` for mm/s (translation) and deg/s (rotation). The envelope must
    /// follow the mode, or a request of 400 mm/s silently becomes 90 deg/s on the device.
    #[test]
    fn chassis_speed_envelope_follows_the_mode_not_one_shared_range() {
        let p = example();
        assert_eq!(
            effective_chassis_speed_limit(&p, 1, GATE_OPEN).unwrap(),
            LimitRange::new(30.0, 400.0),
            "mode 1 (travel) takes the mm/s envelope, firmware floor included"
        );
        assert_eq!(
            effective_chassis_speed_limit(&p, 2, GATE_OPEN).unwrap(),
            LimitRange::new(5.0, 90.0),
            "mode 2 (turn in place) takes the deg/s envelope"
        );
        // The failure this replaced: 400 is a legal *translation* speed, so it used to pass
        // unchanged and the device clamped it to 90 with `result = 0`.
        assert_eq!(effective_chassis_speed_limit(&p, 2, GATE_OPEN).unwrap().clamp(400.0), 90.0);
        // Stop carries no speed.
        assert_eq!(effective_chassis_speed_limit(&p, 0, GATE_OPEN).unwrap(), STOP_RANGE);
        // The mode still has to be accepted at all.
        assert!(matches!(
            effective_chassis_speed_limit(&p, 3, GATE_OPEN),
            Err(MotionDenied::ModeNotAccepted { .. })
        ));
    }

    #[test]
    fn chassis_speed_intersects_the_gate_and_refuses_an_empty_overlap() {
        let p = example();
        assert_eq!(
            effective_chassis_speed_limit(&p, 1, LimitRange::new(-100.0, 100.0)).unwrap(),
            LimitRange::new(30.0, 100.0)
        );
        let denied = effective_chassis_speed_limit(&p, 1, LimitRange::new(-500.0, 20.0)).unwrap_err();
        assert_eq!(denied.code(), GATE_RULE_VIOLATION);
    }

    /// A profile that accepts `mode = 2` but declares no rotation envelope is refused, rather
    /// than sent the translation range into a deg/s field.
    #[test]
    fn undeclared_rotation_speed_is_refused_not_guessed() {
        let mut p = example();
        p.chassis.rotate_speed_dps = None;
        let denied = effective_chassis_speed_limit(&p, 2, GATE_OPEN).unwrap_err();
        assert_eq!(denied, MotionDenied::SpeedNotDeclared { target: MotionTarget::Chassis, mode: 2 });
        assert_eq!(denied.code(), DOWNSTREAM_OUT_OF_RANGE);
        // Translation is unaffected by the rotation field.
        assert!(effective_chassis_speed_limit(&p, 1, GATE_OPEN).is_ok());
    }

    #[test]
    fn a_moving_mode_with_a_zero_target_is_refused_like_the_firmware_does() {
        assert_eq!(
            refuse_zero_moving_value(1, 0.0),
            Some(MotionDenied::ZeroMovingValue { target: MotionTarget::Chassis, mode: 1 })
        );
        assert_eq!(
            refuse_zero_moving_value(2, 0.0),
            Some(MotionDenied::ZeroMovingValue { target: MotionTarget::Chassis, mode: 2 })
        );
        // Stop is the command that means "don't move".
        assert_eq!(refuse_zero_moving_value(0, 0.0), None);
        // Any real target passes.
        assert_eq!(refuse_zero_moving_value(1, -0.5), None);
    }

    #[test]
    fn unknown_chassis_rotation_speed_is_symmetric_and_conservative() {
        let generic = ActiveProfile::generic_v1_2();
        assert_eq!(
            effective_chassis_speed_limit(&generic, 2, GATE_OPEN).unwrap(),
            LimitRange::new(-UNKNOWN_MODEL_MAX_TURN_DPS, UNKNOWN_MODEL_MAX_TURN_DPS),
            "symmetric, so an unknown machine is never *accelerated* by the fallback"
        );
    }

    // ---- servo (0x33) ------------------------------------------------------------------

    #[test]
    fn servo_range_is_the_profile_request_window() {
        let p = example();
        // The calibrated mechanical travel (`SERVO_MIN_DEG`/`SERVO_MAX_DEG`), not 0..270.
        assert_eq!(effective_servo_limit(&p, 0, GATE_OPEN).unwrap(), LimitRange::new(90.0, 180.0));
        // A gate window wider than the request window gains nothing: the profile is the stricter side.
        assert_eq!(
            effective_servo_limit(&p, 0, LimitRange::new(0.0, 270.0)).unwrap(),
            LimitRange::new(90.0, 180.0)
        );
        // gate tighter than the request window.
        assert_eq!(
            effective_servo_limit(&p, 0, LimitRange::new(120.0, 150.0)).unwrap(),
            LimitRange::new(120.0, 150.0)
        );
        // unknown model has no servos.
        assert!(matches!(
            effective_servo_limit(&ActiveProfile::generic_v1_2(), 0, GATE_OPEN),
            Err(MotionDenied::UnknownTarget { target: MotionTarget::Servo(0) })
        ));
    }
}
