//! Validation layer (R1, R2, R32, V1; AC-01, AC-02, AC-41, AC-42).
//!
//! Upstream (device → host) values are **never dropped**: an out-of-range or unsupported
//! value is marked "非法" (2001), the raw value keeps flowing and the curve is drawn in the
//! warning colour. Downstream (host → device) values are always rejected before a frame is
//! sent, in this order (docs/gate-rules.md §5):
//!
//! 1. gate rule (3002) — narrower than the table, evaluated first
//! 2. parameter table: existence (2004), read-only (2007), range (2002), step/wire type (2007)
//! 3. device state permission (2003)
//!
//! Frame-format errors stay in the compatibility layer (1xxx) and never reach this crate.

use device::{DeviceState, permissions};
use gate::{Gate, StateName, ValueMap, WriteContext};
use pdef::{Access, DType, ModelTable, ParamMeta};
use protocol::ValueType;
use std::collections::HashMap;

pub use errors::{
    DOWNSTREAM_OUT_OF_RANGE, ILLEGAL_VALUE, STATE_NOT_ALLOWED, UNSUPPORTED_PARAM, UPSTREAM_OUT_OF_RANGE,
};

/// The one parameter a faulted device accepts: writing `1` clears the latched estop / fault.
pub const ESTOP_RESET_PARAM: &str = "ESTOP_RESET";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub code: u16,
    pub param_id: String,
    pub message: String,
}

impl Violation {
    pub fn new(code: u16, param_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code, param_id: param_id.into(), message: message.into() }
    }
}

/// Downstream check input. `values` holds the current values of the other parameters for
/// gate `compare` rules; the new value is inserted under `param_id` by the caller.
pub struct WriteRequest<'a> {
    pub param_id: &'a str,
    pub value: f64,
    /// Type byte carried by the SET frame, when the value came from the wire.
    pub wire_type: Option<ValueType>,
    pub state: DeviceState,
    /// Current device value, when known (gate `max_delta`).
    pub current: Option<f64>,
    pub values: &'a HashMap<String, f64>,
}

/// Downstream: reject or accept. On success returns the table row that authorised the write.
pub fn check_write<'a>(
    table: &'a ModelTable,
    gate: Option<&Gate>,
    req: &WriteRequest<'_>,
) -> Result<&'a ParamMeta, Violation> {
    let param = table
        .params
        .iter()
        .find(|p| p.id == req.param_id)
        .ok_or_else(|| Violation::new(UNSUPPORTED_PARAM, req.param_id, format!("参数 {} 不在参数表中", req.param_id)))?;

    if !req.value.is_finite() {
        return Err(Violation::new(ILLEGAL_VALUE, &param.id, format!("值 {} 不是有限数", req.value)));
    }

    // 1. gate block
    if let Some(gate) = gate {
        let ctx = WriteContext {
            param,
            value: req.value,
            current: req.current,
            state: StateName::from_report(req.state.report_value()),
            values: req.values,
        };
        if let Err(v) = gate.check_write(&ctx) {
            return Err(Violation::new(
                v.code(),
                &param.id,
                format!("门禁规则 {} 拒绝（{}:{}:{}）: {}", v.rule_id, v.file.display(), v.line, v.column, v.detail),
            ));
        }
    }

    // 2. parameter table
    if param.access == Access::R {
        return Err(Violation::new(ILLEGAL_VALUE, &param.id, format!("参数 {} 为只读", param.id)));
    }
    if let Some(wire) = req.wire_type {
        if !wire_type_matches(param.dtype, wire) {
            return Err(Violation::new(
                ILLEGAL_VALUE,
                &param.id,
                format!("参数 {} 的类型为 {:?}，帧内类型为 {:?}", param.id, param.dtype, wire),
            ));
        }
    }
    if req.value < param.min || req.value > param.max {
        return Err(Violation::new(
            DOWNSTREAM_OUT_OF_RANGE,
            &param.id,
            format!("值 {} 超出 [{} , {}]，已拒绝，设备保持原值", req.value, param.min, param.max),
        ));
    }
    if param.step > 0.0 {
        let ratio = (req.value - param.min) / param.step;
        if (ratio - ratio.round()).abs() > 1e-6 * ratio.abs().max(1.0) {
            return Err(Violation::new(
                ILLEGAL_VALUE,
                &param.id,
                format!("值 {} 不是步进 {}（起点 {}）的整数倍", req.value, param.step, param.min),
            ));
        }
    }

    // 3. device state permission
    //
    // `fault` is read-only except for the explicit latch reset: the firmware refuses every
    // motion command until `ESTOP_RESET = 1`, so leaving this write blocked would make a
    // `0x10..0x12` fault impossible to clear from the host. The exception is fault-only —
    // self-test / calibrating / disconnected stay fully closed.
    let perms = permissions(req.state);
    let estop_reset_in_fault =
        param.id == ESTOP_RESET_PARAM && req.state == DeviceState::Fault;
    if !perms.write && !estop_reset_in_fault {
        return Err(Violation::new(
            STATE_NOT_ALLOWED,
            &param.id,
            format!("当前状态「{}」不允许写参数", req.state.label()),
        ));
    }

    Ok(param)
}

/// L2 has no bool/string types in appendix A v1.0: bool travels as uint8 0/1, enum as an
/// integer, string parameters cannot be written yet (TODO(T5): confirm with the firmware).
pub fn wire_type_matches(dtype: DType, wire: ValueType) -> bool {
    match dtype {
        DType::Float32 | DType::Float64 => matches!(wire, ValueType::Float32),
        DType::Int32 => matches!(wire, ValueType::Int32),
        DType::Uint8 | DType::Bool => matches!(wire, ValueType::Uint8),
        DType::Uint16 => matches!(wire, ValueType::Uint16),
        DType::Enum => matches!(
            wire,
            ValueType::Int8 | ValueType::Int16 | ValueType::Int32 | ValueType::Uint8 | ValueType::Uint16 | ValueType::Uint32
        ),
        DType::String => false,
    }
}

/// Result of an upstream check: always valid to use, plus zero or more "非法" markers.
#[derive(Debug, Clone)]
pub struct UpstreamCheck<'a> {
    pub param: Option<&'a ParamMeta>,
    pub illegal: bool,
    pub violations: Vec<Violation>,
    pub raw_value: f64,
}

impl UpstreamCheck<'_> {
    /// Marker handed to the UI/plot layer; `None` when the sample is clean.
    pub fn marker(&self) -> Option<&Violation> {
        self.violations.first()
    }
}

/// Upstream: never blocks. Out-of-range / unsupported / gate-flagged values are marked and
/// passed through with the original value (V1, AC-01).
pub fn check_upstream<'a>(
    table: &'a ModelTable,
    gate: Option<&Gate>,
    param_id: &str,
    value: f64,
    state: DeviceState,
    values: &ValueMap,
) -> UpstreamCheck<'a> {
    let mut violations = Vec::new();
    let param = table.params.iter().find(|p| p.id == param_id);
    let Some(param) = param else {
        violations.push(Violation::new(
            UNSUPPORTED_PARAM,
            param_id,
            format!("参数 {param_id} 不在参数表中，按非法值标记后放行"),
        ));
        return UpstreamCheck { param: None, illegal: true, violations, raw_value: value };
    };

    if !value.is_finite() {
        violations.push(Violation::new(UPSTREAM_OUT_OF_RANGE, &param.id, format!("值 {value} 不是有限数")));
    } else if value < param.min || value > param.max {
        violations.push(Violation::new(
            UPSTREAM_OUT_OF_RANGE,
            &param.id,
            format!("值 {value} 超出 [{} , {}]，已标记后放行", param.min, param.max),
        ));
    }

    if let Some(gate) = gate {
        for hit in gate.check_read(param, value, StateName::from_report(state.report_value()), values) {
            violations.push(Violation::new(
                UPSTREAM_OUT_OF_RANGE,
                &param.id,
                format!("门禁规则 {}（{}:{}:{}）: {}", hit.rule_id, hit.file.display(), hit.line, hit.column, hit.detail),
            ));
        }
    }

    let illegal = !violations.is_empty();
    UpstreamCheck { param: Some(param), illegal, violations, raw_value: value }
}

/// Convenience for the state machine: may the host read in this state?
pub fn read_allowed(state: DeviceState) -> bool {
    permissions(state).read
}

#[cfg(test)]
mod tests {
    use super::*;
    use gate::{GateRule, OnViolation, RuleKind, Target};
    use pdef::{OutOfRange, Persistence};

    fn param(id: &str, dtype: DType, min: f64, max: f64, step: f64, access: Access) -> ParamMeta {
        ParamMeta {
            id: id.into(),
            display_name: id.into(),
            group: "g".into(),
            dtype,
            unit: String::new(),
            min,
            max,
            step,
            default: min,
            persistence: Persistence::Ram,
            out_of_range: OutOfRange::Block,
            access,
            param_set_version: 1,
            description: String::new(),
            condition: String::new(),
            migrate: None,
        }
    }

    fn table() -> ModelTable {
        ModelTable {
            model: "JDY-31".into(),
            business_type: "test".into(),
            params: vec![
                param("POS_KP", DType::Float32, 0.0, 10.0, 0.01, Access::Rw),
                param("MODE", DType::Uint8, 0.0, 3.0, 1.0, Access::Rw),
                param("HW_REV", DType::Uint16, 0.0, 65535.0, 1.0, Access::R),
                param(ESTOP_RESET_PARAM, DType::Uint8, 0.0, 1.0, 1.0, Access::Rw),
            ],
        }
    }

    fn req<'a>(id: &'a str, value: f64, state: DeviceState, values: &'a HashMap<String, f64>) -> WriteRequest<'a> {
        WriteRequest { param_id: id, value, wire_type: None, state, current: None, values }
    }

    #[test]
    fn downstream_accepts_valid_value_in_idle_and_running() {
        let t = table();
        let values = HashMap::new();
        for state in [DeviceState::Idle, DeviceState::Running] {
            assert!(check_write(&t, None, &req("POS_KP", 2.4, state, &values)).is_ok());
        }
    }

    #[test]
    fn downstream_rejects_unknown_readonly_out_of_range_and_bad_step() {
        let t = table();
        let values = HashMap::new();
        let codes = |id, value| check_write(&t, None, &req(id, value, DeviceState::Idle, &values)).unwrap_err().code;
        assert_eq!(codes("NOPE", 1.0), UNSUPPORTED_PARAM);
        assert_eq!(codes("HW_REV", 1.0), ILLEGAL_VALUE);
        assert_eq!(codes("POS_KP", 10.5), DOWNSTREAM_OUT_OF_RANGE);
        assert_eq!(codes("POS_KP", -0.5), DOWNSTREAM_OUT_OF_RANGE);
        assert_eq!(codes("POS_KP", 2.345), ILLEGAL_VALUE);
        assert_eq!(codes("POS_KP", f64::NAN), ILLEGAL_VALUE);
        // 只读参数即使值合法也拒绝
        assert!(check_write(&t, None, &req("HW_REV", 0.0, DeviceState::Idle, &values)).is_err());
    }

    #[test]
    fn state_permission_is_checked_after_the_table() {
        let t = table();
        let values = HashMap::new();
        let err = check_write(&t, None, &req("POS_KP", 2.0, DeviceState::Fault, &values)).unwrap_err();
        assert_eq!(err.code, STATE_NOT_ALLOWED);
        let err = check_write(&t, None, &req("POS_KP", 2.0, DeviceState::Calibrating, &values)).unwrap_err();
        assert_eq!(err.code, STATE_NOT_ALLOWED);
        // 范围错误先于状态错误报出
        let err = check_write(&t, None, &req("POS_KP", 20.0, DeviceState::Fault, &values)).unwrap_err();
        assert_eq!(err.code, DOWNSTREAM_OUT_OF_RANGE);
        // AC-42: 故障中仍允许读
        assert!(read_allowed(DeviceState::Fault));
        assert!(!read_allowed(DeviceState::Disconnected));
    }

    #[test]
    fn estop_reset_is_the_only_write_allowed_in_fault() {
        let t = table();
        let values = HashMap::new();
        assert!(
            check_write(&t, None, &req(ESTOP_RESET_PARAM, 1.0, DeviceState::Fault, &values)).is_ok(),
            "a fault latch must be clearable through the explicit reset"
        );
        assert_eq!(
            check_write(&t, None, &req("POS_KP", 2.0, DeviceState::Fault, &values)).unwrap_err().code,
            STATE_NOT_ALLOWED
        );
        // The exception is fault-only: other closed states stay closed for the reset as well.
        for state in [DeviceState::SelfTest, DeviceState::Calibrating, DeviceState::Disconnected] {
            assert_eq!(
                check_write(&t, None, &req(ESTOP_RESET_PARAM, 1.0, state, &values)).unwrap_err().code,
                STATE_NOT_ALLOWED,
                "{state:?}"
            );
        }
    }

    #[test]
    fn wire_type_mismatch_is_rejected() {
        let t = table();
        let values = HashMap::new();
        let mut request = req("POS_KP", 2.0, DeviceState::Idle, &values);
        request.wire_type = Some(ValueType::Uint16);
        assert_eq!(check_write(&t, None, &request).unwrap_err().code, ILLEGAL_VALUE);
        request.wire_type = Some(ValueType::Float32);
        assert!(check_write(&t, None, &request).is_ok());

        assert!(wire_type_matches(DType::Bool, ValueType::Uint8));
        assert!(wire_type_matches(DType::Enum, ValueType::Int32));
        assert!(!wire_type_matches(DType::String, ValueType::Uint8));
    }

    #[test]
    fn gate_runs_before_the_table_and_reports_3002() {
        let t = table();
        let values = HashMap::new();
        let gate = Gate::from_rules(vec![GateRule {
            id: "narrow".into(),
            target: Target::Param("POS_KP".into()),
            kind: RuleKind::Range { min: 0.0, max: 1.0, on_violation: OnViolation::Block },
        }]);
        let err = check_write(&t, Some(&gate), &req("POS_KP", 2.0, DeviceState::Idle, &values)).unwrap_err();
        assert_eq!(err.code, 3002);
        assert!(err.message.contains("narrow"), "{}", err.message);
        assert!(check_write(&t, Some(&gate), &req("POS_KP", 0.5, DeviceState::Idle, &values)).is_ok());
    }

    #[test]
    fn upstream_marks_but_never_drops() {
        let t = table();
        let values = HashMap::new();
        let clean = check_upstream(&t, None, "POS_KP", 2.4, DeviceState::Running, &values);
        assert!(!clean.illegal);
        assert!(clean.marker().is_none());
        assert_eq!(clean.raw_value, 2.4);

        let dirty = check_upstream(&t, None, "POS_KP", 42.0, DeviceState::Running, &values);
        assert!(dirty.illegal);
        assert_eq!(dirty.raw_value, 42.0);
        assert_eq!(dirty.marker().unwrap().code, UPSTREAM_OUT_OF_RANGE);

        let unknown = check_upstream(&t, None, "MYSTERY", 1.0, DeviceState::Running, &values);
        assert!(unknown.illegal);
        assert!(unknown.param.is_none());
        assert_eq!(unknown.marker().unwrap().code, UNSUPPORTED_PARAM);
    }

    #[test]
    fn upstream_gate_flags_are_merged_into_the_illegal_marker() {
        let t = table();
        let values = HashMap::new();
        let gate = Gate::from_rules(vec![GateRule {
            id: "telemetry-flag".into(),
            target: Target::All,
            kind: RuleKind::Range { min: 0.0, max: 1.0, on_violation: OnViolation::Flag },
        }]);
        let check = check_upstream(&t, Some(&gate), "POS_KP", 2.0, DeviceState::Running, &values);
        assert!(check.illegal);
        assert!(check.violations.iter().any(|v| v.message.contains("telemetry-flag")));
        assert_eq!(check.raw_value, 2.0);
    }
}