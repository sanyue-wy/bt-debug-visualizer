//! Gate layer (T7): declarative rule files, general → model → device overlay, seal check.
//!
//! Specification: `docs/gate-rules.md`. Six rule types only, no expression language.
//! A lower layer may only tighten the layer above it; loosening is a fatal start-up error
//! (3005) naming file, line and column. Rule files carry a `_header` whose `crc32` covers the
//! canonical compact payload bytes; after any hand edit run `bt-debugd gate seal`.
//!
//! `GateError` is deliberately a wide, self-describing diagnostic (file paths, line/column,
//! rule ids) that start-up code prints verbatim, so `clippy::result_large_err` is silenced for
//! the crate rather than boxing the public error shape other crates depend on.
#![allow(clippy::result_large_err)]

use errors::{GATE_LOOSEN, GATE_RULE_PARSE, GATE_RULE_VIOLATION, GATE_SEAL_MISMATCH};
use pdef::{ModelTable, ParamMeta};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const HEADER_MAGIC: &str = "BTDG";
pub const SCHEMA_VERSION: u32 = 1;

/// `0x32..0x34` motion limiting: the intersection of the device profile and the gate envelope.
pub mod motion;
pub use motion::{
    effective_chassis_limit, effective_motor_limit, effective_servo_limit, is_never_limited, MotionDenied,
    MotionTarget, MODE_STOP,
};

// ---------------------------------------------------------------------------
// Rule model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GateLayer {
    General,
    Model,
    Device,
}

impl GateLayer {
    pub const fn label(self) -> &'static str {
        match self {
            GateLayer::General => "通用",
            GateLayer::Model => "型号",
            GateLayer::Device => "设备",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnViolation {
    Block,
    Flag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Read,
    Write,
    Both,
}

impl Direction {
    pub const fn includes(self, direction: Direction) -> bool {
        match self {
            Direction::Both => true,
            Direction::Read => matches!(direction, Direction::Read | Direction::Both),
            Direction::Write => matches!(direction, Direction::Write | Direction::Both),
        }
    }
    const fn as_str(self) -> &'static str {
        match self {
            Direction::Read => "read",
            Direction::Write => "write",
            Direction::Both => "both",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Le,
    Lt,
    Ge,
    Gt,
    Eq,
    Ne,
}

impl CompareOp {
    const fn as_str(self) -> &'static str {
        match self {
            CompareOp::Le => "<=",
            CompareOp::Lt => "<",
            CompareOp::Ge => ">=",
            CompareOp::Gt => ">",
            CompareOp::Eq => "==",
            CompareOp::Ne => "!=",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "<=" => CompareOp::Le,
            "<" => CompareOp::Lt,
            ">=" => CompareOp::Ge,
            ">" => CompareOp::Gt,
            "==" => CompareOp::Eq,
            "!=" => CompareOp::Ne,
            _ => return None,
        })
    }
    fn holds(self, a: f64, b: f64) -> bool {
        let tol = 1e-9 * a.abs().max(b.abs()).max(1.0);
        match self {
            CompareOp::Le => a <= b + tol,
            CompareOp::Lt => a < b - tol,
            CompareOp::Ge => a >= b - tol,
            CompareOp::Gt => a > b + tol,
            CompareOp::Eq => (a - b).abs() <= tol,
            CompareOp::Ne => (a - b).abs() > tol,
        }
    }
}

/// Seven device states plus the `any` wildcard used only in rule files (T7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StateName {
    Disconnected,
    Idle,
    SelfTest,
    Running,
    Calibrating,
    Sleep,
    Fault,
    Any,
}

impl StateName {
    pub const ALL: [StateName; 7] = [
        StateName::Disconnected,
        StateName::Idle,
        StateName::SelfTest,
        StateName::Running,
        StateName::Calibrating,
        StateName::Sleep,
        StateName::Fault,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            StateName::Disconnected => "disconnected",
            StateName::Idle => "idle",
            StateName::SelfTest => "self_test",
            StateName::Running => "running",
            StateName::Calibrating => "calibrating",
            StateName::Sleep => "sleep",
            StateName::Fault => "fault",
            StateName::Any => "any",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "disconnected" => StateName::Disconnected,
            "idle" => StateName::Idle,
            "self_test" => StateName::SelfTest,
            "running" => StateName::Running,
            "calibrating" => StateName::Calibrating,
            "sleep" => StateName::Sleep,
            "fault" => StateName::Fault,
            "any" => StateName::Any,
            _ => return None,
        })
    }

    /// Wire state byte from HELLO / state reports (appendix A §5.1); unknown → Fault (2006).
    pub const fn from_report(value: u8) -> Self {
        match value {
            0 => StateName::Disconnected,
            1 => StateName::Idle,
            2 => StateName::SelfTest,
            3 => StateName::Running,
            4 => StateName::Calibrating,
            5 => StateName::Sleep,
            _ => StateName::Fault,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Param(String),
    Group(String),
    All,
}

impl Target {
    pub fn matches(&self, param: &ParamMeta) -> bool {
        match self {
            Target::Param(id) => &param.id == id,
            Target::Group(group) => &param.group == group,
            Target::All => true,
        }
    }

    /// Without a parameter table only identical targets and `all` are known to overlap;
    /// with one, a parameter target also overlaps its group.
    fn overlaps(&self, other: &Target, table: Option<&ModelTable>) -> bool {
        match (self, other) {
            (Target::All, _) | (_, Target::All) => true,
            (Target::Param(a), Target::Param(b)) => a == b,
            (Target::Group(a), Target::Group(b)) => a == b,
            (Target::Param(id), Target::Group(group)) | (Target::Group(group), Target::Param(id)) => table
                .map(|t| t.params.iter().any(|p| &p.id == id && &p.group == group))
                .unwrap_or(false),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RuleKind {
    Range { min: f64, max: f64, on_violation: OnViolation },
    Step { step: f64 },
    Enum { values: Vec<f64> },
    States { allowed: BTreeSet<StateName>, direction: Direction },
    MaxDelta { max_delta: f64 },
    Compare { left: String, op: CompareOp, right: String },
}

impl RuleKind {
    pub const fn type_name(&self) -> &'static str {
        match self {
            RuleKind::Range { .. } => "range",
            RuleKind::Step { .. } => "step",
            RuleKind::Enum { .. } => "enum",
            RuleKind::States { .. } => "states",
            RuleKind::MaxDelta { .. } => "max_delta",
            RuleKind::Compare { .. } => "compare",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GateRule {
    pub id: String,
    pub target: Target,
    pub kind: RuleKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedRule {
    pub rule: GateRule,
    pub layer: GateLayer,
    pub file: PathBuf,
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Default, Clone)]
pub struct Gate {
    rules: Vec<LoadedRule>,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum GateError {
    #[error("{path}: 读取失败: {message}")]
    Io { path: PathBuf, message: String },
    #[error("{file}:{line}:{column}: {message}")]
    Parse { file: PathBuf, line: u32, column: u32, message: String },
    #[error("{file}: 校验和不匹配（头部 crc32={header:#010x} payload_len={header_len}，实际 crc32={actual:#010x} payload_len={actual_len}），请运行 `bt-debugd gate seal`")]
    SealMismatch { file: PathBuf, header: u32, header_len: usize, actual: u32, actual_len: usize },
    #[error("{file}:{line}:{column}: 规则 {rule_id} 试图放宽 {upper_file}:{upper_line}:{upper_column} 的 {kind} 规则（{detail}）")]
    Loosen {
        file: PathBuf,
        line: u32,
        column: u32,
        rule_id: String,
        upper_file: PathBuf,
        upper_line: u32,
        upper_column: u32,
        kind: &'static str,
        detail: String,
    },
    #[error("{file}:{line}:{column}: 规则 {rule_id}: {detail}")]
    RuleInvalid { file: PathBuf, line: u32, column: u32, rule_id: String, detail: String },
}

impl GateError {
    pub fn code(&self) -> u16 {
        match self {
            GateError::Parse { .. } | GateError::Io { .. } => GATE_RULE_PARSE,
            GateError::SealMismatch { .. } => GATE_SEAL_MISMATCH,
            GateError::Loosen { .. } => GATE_LOOSEN,
            GateError::RuleInvalid { .. } => GATE_RULE_VIOLATION,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateViolation {
    pub rule_id: String,
    pub layer: GateLayer,
    pub file: PathBuf,
    pub line: u32,
    pub column: u32,
    pub detail: String,
}

impl GateViolation {
    pub fn code(&self) -> u16 {
        GATE_RULE_VIOLATION
    }
}

// ---------------------------------------------------------------------------
// Raw (on-disk) shape
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(rename = "_header")]
    header: RawHeader,
    payload: RawPayload,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHeader {
    magic: String,
    schema_version: u32,
    payload_len: usize,
    crc32: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPayload {
    rules: Vec<RawRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    id: String,
    #[serde(rename = "type")]
    rtype: String,
    target: RawTarget,
    #[serde(default)]
    min: Option<f64>,
    #[serde(default)]
    max: Option<f64>,
    #[serde(default)]
    step: Option<f64>,
    #[serde(default)]
    values: Option<Vec<f64>>,
    #[serde(default)]
    allowed: Option<Vec<String>>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    max_delta: Option<f64>,
    #[serde(default)]
    left: Option<String>,
    #[serde(default)]
    op: Option<String>,
    #[serde(default)]
    right: Option<String>,
    #[serde(default)]
    on_violation: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTarget {
    #[serde(default)]
    param: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    all: Option<bool>,
}

#[derive(Debug)]
struct ParsedFile {
    rules: Vec<GateRule>,
    positions: Vec<(u32, u32)>,
    header: RawHeader,
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

impl Gate {
    /// Load `general.json`, `model/<model>.json` and the optional device file, in that order.
    /// A missing layer file means "no rules from this layer"; a malformed one refuses start.
    pub fn load(config_dir: &Path, model: &str, device_file: Option<&str>) -> Result<Self, GateError> {
        if let Some(name) = device_file {
            if name.contains(['/', '\\']) || name.contains("..") {
                return Err(GateError::RuleInvalid {
                    file: PathBuf::from("<device>"),
                    line: 1,
                    column: 1,
                    rule_id: String::new(),
                    detail: format!("设备文件名不合法: {name}"),
                });
            }
        }
        let mut rules = Vec::new();
        let general = config_dir.join("gate").join("general.json");
        if general.is_file() {
            rules.extend(load_layer(&general, GateLayer::General)?);
        }
        let model_path = config_dir.join("gate").join("model").join(format!("{model}.json"));
        if model_path.is_file() {
            rules.extend(load_layer(&model_path, GateLayer::Model)?);
        }
        if let Some(name) = device_file {
            let device_path = config_dir.join("gate").join("device").join(model).join(format!("{name}.json"));
            if device_path.is_file() {
                rules.extend(load_layer(&device_path, GateLayer::Device)?);
            }
        }
        Ok(Self { rules })
    }

    /// Rules supplied in memory (tests, validate-crate unit tests): `<memory>:1:1`.
    pub fn from_rules(rules: Vec<GateRule>) -> Self {
        let rules = rules
            .into_iter()
            .map(|rule| LoadedRule {
                rule,
                layer: GateLayer::General,
                file: PathBuf::from("<memory>"),
                line: 1,
                column: 1,
            })
            .collect();
        Self { rules }
    }

    pub fn rules(&self) -> &[LoadedRule] {
        &self.rules
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Structural checks against the parameter table: every target/compare operand must exist,
    /// and every lower-layer rule must be a tightening of the matching upper-layer rule.
    pub fn validate(&self, table: &ModelTable) -> Result<(), GateError> {
        self.validate_targets(table)?;
        self.check_tightening(Some(table))
    }

    /// Start-up check when no parameter table is available yet: rule structure was already
    /// validated while parsing, and loosening is checked for identical targets and `all`.
    pub fn validate_structural(&self) -> Result<(), GateError> {
        self.check_tightening(None)
    }

    fn validate_targets(&self, table: &ModelTable) -> Result<(), GateError> {
        for loaded in &self.rules {
            let rule = &loaded.rule;
            let invalid = |detail: String| GateError::RuleInvalid {
                file: loaded.file.clone(),
                line: loaded.line,
                column: loaded.column,
                rule_id: rule.id.clone(),
                detail,
            };
            match &rule.target {
                Target::Param(id) if !table.params.iter().any(|p| &p.id == id) => {
                    return Err(invalid(format!("目标参数 {id} 不在参数表中")));
                }
                Target::Group(group) if !table.params.iter().any(|p| &p.group == group) => {
                    return Err(invalid(format!("目标组 {group} 不在参数表中")));
                }
                _ => {}
            }
            if let RuleKind::Compare { left, right, .. } = &rule.kind {
                for id in [left, right] {
                    if !table.params.iter().any(|p| &p.id == id) {
                        return Err(invalid(format!("compare 操作数 {id} 不在参数表中，无法比较")));
                    }
                }
            }
            if let RuleKind::Enum { values, .. } = &rule.kind {
                if values.is_empty() {
                    return Err(invalid("enum.values 不能为空".into()));
                }
            }
            if let RuleKind::States { allowed, .. } = &rule.kind {
                if allowed.is_empty() {
                    return Err(invalid("states.allowed 不能为空".into()));
                }
            }
        }
        Ok(())
    }

    fn check_tightening(&self, table: Option<&ModelTable>) -> Result<(), GateError> {
        for (i, lower) in self.rules.iter().enumerate() {
            for upper in self.rules[..i].iter() {
                if upper.layer >= lower.layer {
                    continue;
                }
                if upper.rule.kind.type_name() != lower.rule.kind.type_name() {
                    continue;
                }
                if !lower.rule.target.overlaps(&upper.rule.target, table) {
                    continue;
                }
                if let Some(detail) = loosening(&upper.rule.kind, &lower.rule.kind) {
                    return Err(GateError::Loosen {
                        file: lower.file.clone(),
                        line: lower.line,
                        column: lower.column,
                        rule_id: lower.rule.id.clone(),
                        upper_file: upper.file.clone(),
                        upper_line: upper.line,
                        upper_column: upper.column,
                        kind: lower.rule.kind.type_name(),
                        detail,
                    });
                }
            }
        }
        Ok(())
    }
}

fn loosening(upper: &RuleKind, lower: &RuleKind) -> Option<String> {
    let tol = |a: f64, b: f64| 1e-9 * a.abs().max(b.abs()).max(1.0);
    match (upper, lower) {
        (
            RuleKind::Range { min: umin, max: umax, on_violation: uov },
            RuleKind::Range { min: lmin, max: lmax, on_violation: lov },
        ) => {
            if *lmin < *umin - tol(*lmin, *umin) || *lmax > *umax + tol(*lmax, *umax) {
                return Some(format!("区间 [{lmin}, {lmax}] 未包含在上层 [{umin}, {umax}] 内"));
            }
            if *uov == OnViolation::Block && *lov == OnViolation::Flag {
                return Some("on_violation 由 block 降为 flag".into());
            }
            None
        }
        (RuleKind::Step { step: upper }, RuleKind::Step { step: lower }) => {
            if *lower < *upper - tol(*lower, *upper) {
                return Some(format!("step {lower} 小于上层 {upper}"));
            }
            let ratio = lower / upper;
            if (ratio - ratio.round()).abs() > 1e-6 * ratio.abs().max(1.0) {
                return Some(format!("step {lower} 不是上层 {upper} 的整数倍"));
            }
            None
        }
        (RuleKind::Enum { values: upper }, RuleKind::Enum { values: lower }) => {
            for value in lower {
                if !upper.iter().any(|u| (u - value).abs() <= tol(*u, *value)) {
                    return Some(format!("枚举值 {value} 不在上层集合内"));
                }
            }
            None
        }
        (
            RuleKind::States { allowed: upper, direction: udir },
            RuleKind::States { allowed: lower, direction: ldir },
        ) => {
            for direction in [Direction::Read, Direction::Write] {
                if !udir.includes(direction) {
                    continue;
                }
                if !ldir.includes(direction) {
                    continue;
                }
                for state in lower {
                    if !upper.contains(state) {
                        return Some(format!("{} 方向的允许状态新增了 {}", direction.as_str(), state.as_str()));
                    }
                }
            }
            None
        }
        (RuleKind::MaxDelta { max_delta: upper }, RuleKind::MaxDelta { max_delta: lower }) => {
            if *lower > *upper + tol(*lower, *upper) {
                return Some(format!("max_delta {lower} 大于上层 {upper}"));
            }
            None
        }
        _ => None,
    }
}

/// Seal + rule checks for one file, without needing a parameter table (self-test, `gate verify`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub path: PathBuf,
    pub rule_count: usize,
    pub payload_len: usize,
    pub crc32: u32,
}

pub fn verify_file(path: &Path) -> Result<VerifyReport, GateError> {
    let parsed = parse_verified(path)?;
    Ok(VerifyReport {
        path: path.to_path_buf(),
        rule_count: parsed.rules.len(),
        payload_len: parsed.header.payload_len,
        crc32: parsed.header.crc32,
    })
}

fn parse_verified(path: &Path) -> Result<ParsedFile, GateError> {
    let parsed = parse_file(path)?;
    let canonical = canonical_payload(&parsed.rules);
    let actual = crc32fast::hash(canonical.as_bytes());
    if parsed.header.crc32 != actual || parsed.header.payload_len != canonical.len() {
        return Err(GateError::SealMismatch {
            file: path.to_path_buf(),
            header: parsed.header.crc32,
            header_len: parsed.header.payload_len,
            actual,
            actual_len: canonical.len(),
        });
    }
    Ok(parsed)
}

fn load_layer(path: &Path, layer: GateLayer) -> Result<Vec<LoadedRule>, GateError> {
    let parsed = parse_verified(path)?;
    Ok(parsed
        .rules
        .into_iter()
        .zip(parsed.positions)
        .map(|(rule, (line, column))| LoadedRule { rule, layer, file: path.to_path_buf(), line, column })
        .collect())
}

fn parse_file(path: &Path) -> Result<ParsedFile, GateError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| GateError::Io { path: path.to_path_buf(), message: e.to_string() })?;
    let raw: RawFile = serde_json::from_str(&text).map_err(|e| GateError::Parse {
        file: path.to_path_buf(),
        line: e.line() as u32,
        column: (e.column() as u32).max(1),
        message: e.to_string(),
    })?;
    if raw.header.magic != HEADER_MAGIC {
        return Err(GateError::Parse {
            file: path.to_path_buf(),
            line: 1,
            column: 1,
            message: format!("_header.magic 必须为 \"{HEADER_MAGIC}\"，实际为 \"{}\"", raw.header.magic),
        });
    }
    if raw.header.schema_version != SCHEMA_VERSION {
        return Err(GateError::Parse {
            file: path.to_path_buf(),
            line: 1,
            column: 1,
            message: format!(
                "_header.schema_version {} 不受支持（当前 {}）",
                raw.header.schema_version, SCHEMA_VERSION
            ),
        });
    }

    let mut rules = Vec::with_capacity(raw.payload.rules.len());
    let mut positions = Vec::with_capacity(raw.payload.rules.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for raw_rule in raw.payload.rules {
        let needle = format!("\"{}\"", raw_rule.id);
        let (line, column) = position_of(&text, &needle);
        if raw_rule.id.trim().is_empty() {
            return Err(GateError::RuleInvalid {
                file: path.to_path_buf(),
                line,
                column,
                rule_id: raw_rule.id,
                detail: "规则 id 不能为空".into(),
            });
        }
        if !seen.insert(raw_rule.id.clone()) {
            return Err(GateError::RuleInvalid {
                file: path.to_path_buf(),
                line,
                column,
                rule_id: raw_rule.id,
                detail: "同一文件内规则 id 重复".into(),
            });
        }
        let rule = build_rule(raw_rule, path, line, column)?;
        rules.push(rule);
        positions.push((line, column));
    }
    Ok(ParsedFile { rules, positions, header: raw.header })
}

fn build_rule(raw: RawRule, path: &Path, line: u32, column: u32) -> Result<GateRule, GateError> {
    let invalid = |detail: String| GateError::RuleInvalid {
        file: path.to_path_buf(),
        line,
        column,
        rule_id: raw.id.clone(),
        detail,
    };

    let target = match (&raw.target.param, &raw.target.group, raw.target.all) {
        (Some(param), None, None) if !param.is_empty() => Target::Param(param.clone()),
        (None, Some(group), None) if !group.is_empty() => Target::Group(group.clone()),
        (None, None, Some(true)) => Target::All,
        (None, None, Some(false)) => return Err(invalid("target.all 只能为 true".into())),
        _ => return Err(invalid("target 必须且只能包含 param、group、all 之一（all 必须为 true）".into())),
    };

    let forbid = |fields: &[(&str, bool)]| -> Result<(), GateError> {
        for (name, present) in fields {
            if *present {
                return Err(invalid(format!("{name} 不适用于 {} 规则", raw.rtype)));
            }
        }
        Ok(())
    };

    let kind = match raw.rtype.as_str() {
        "range" => {
            forbid(&[
                ("step", raw.step.is_some()),
                ("values", raw.values.is_some()),
                ("allowed", raw.allowed.is_some()),
                ("direction", raw.direction.is_some()),
                ("max_delta", raw.max_delta.is_some()),
                ("left", raw.left.is_some() || raw.op.is_some() || raw.right.is_some()),
            ])?;
            let min = raw.min.ok_or_else(|| invalid("range 缺少 min".into()))?;
            let max = raw.max.ok_or_else(|| invalid("range 缺少 max".into()))?;
            if !min.is_finite() || !max.is_finite() {
                return Err(invalid("range.min/max 必须是有限数".into()));
            }
            if min > max {
                return Err(invalid(format!("range.min {min} 大于 range.max {max}")));
            }
            let on_violation = match raw.on_violation.as_deref() {
                None | Some("block") => OnViolation::Block,
                Some("flag") => OnViolation::Flag,
                Some(other) => return Err(invalid(format!("on_violation 只能是 block 或 flag，实际为 {other}"))),
            };
            RuleKind::Range { min, max, on_violation }
        }
        "step" => {
            forbid(&[
                ("min", raw.min.is_some()),
                ("max", raw.max.is_some()),
                ("values", raw.values.is_some()),
                ("allowed", raw.allowed.is_some()),
                ("direction", raw.direction.is_some()),
                ("max_delta", raw.max_delta.is_some()),
                ("left", raw.left.is_some() || raw.op.is_some() || raw.right.is_some()),
                ("on_violation", raw.on_violation.is_some()),
            ])?;
            let step = raw.step.ok_or_else(|| invalid("step 规则缺少 step".into()))?;
            if !step.is_finite() || step <= 0.0 {
                return Err(invalid(format!("step 必须为正数，实际为 {step}")));
            }
            RuleKind::Step { step }
        }
        "enum" => {
            forbid(&[
                ("min", raw.min.is_some()),
                ("max", raw.max.is_some()),
                ("step", raw.step.is_some()),
                ("allowed", raw.allowed.is_some()),
                ("direction", raw.direction.is_some()),
                ("max_delta", raw.max_delta.is_some()),
                ("left", raw.left.is_some() || raw.op.is_some() || raw.right.is_some()),
                ("on_violation", raw.on_violation.is_some()),
            ])?;
            let values = raw.values.ok_or_else(|| invalid("enum 规则缺少 values".into()))?;
            if values.is_empty() {
                return Err(invalid("enum.values 不能为空".into()));
            }
            if values.iter().any(|v| !v.is_finite()) {
                return Err(invalid("enum.values 必须是有限数".into()));
            }
            let mut sorted = values;
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            sorted.dedup_by(|a, b| a == b);
            RuleKind::Enum { values: sorted }
        }
        "states" => {
            forbid(&[
                ("min", raw.min.is_some()),
                ("max", raw.max.is_some()),
                ("step", raw.step.is_some()),
                ("values", raw.values.is_some()),
                ("max_delta", raw.max_delta.is_some()),
                ("left", raw.left.is_some() || raw.op.is_some() || raw.right.is_some()),
                ("on_violation", raw.on_violation.is_some()),
            ])?;
            let names = raw.allowed.ok_or_else(|| invalid("states 规则缺少 allowed".into()))?;
            if names.is_empty() {
                return Err(invalid("states.allowed 不能为空".into()));
            }
            let mut allowed = BTreeSet::new();
            for name in names {
                let state = StateName::parse(&name)
                    .ok_or_else(|| invalid(format!("未知状态名 {name}（可用 disconnected/idle/self_test/running/calibrating/sleep/fault/any）")))?;
                if state == StateName::Any {
                    allowed.extend(StateName::ALL);
                } else {
                    allowed.insert(state);
                }
            }
            let direction = match raw.direction.as_deref() {
                None | Some("both") => Direction::Both,
                Some("read") => Direction::Read,
                Some("write") => Direction::Write,
                Some(other) => return Err(invalid(format!("direction 只能是 read/write/both，实际为 {other}"))),
            };
            RuleKind::States { allowed, direction }
        }
        "max_delta" => {
            forbid(&[
                ("min", raw.min.is_some()),
                ("max", raw.max.is_some()),
                ("step", raw.step.is_some()),
                ("values", raw.values.is_some()),
                ("allowed", raw.allowed.is_some()),
                ("direction", raw.direction.is_some()),
                ("left", raw.left.is_some() || raw.op.is_some() || raw.right.is_some()),
                ("on_violation", raw.on_violation.is_some()),
            ])?;
            let max_delta = raw.max_delta.ok_or_else(|| invalid("max_delta 规则缺少 max_delta".into()))?;
            if !max_delta.is_finite() || max_delta < 0.0 {
                return Err(invalid(format!("max_delta 必须为非负数，实际为 {max_delta}")));
            }
            RuleKind::MaxDelta { max_delta }
        }
        "compare" => {
            forbid(&[
                ("min", raw.min.is_some()),
                ("max", raw.max.is_some()),
                ("step", raw.step.is_some()),
                ("values", raw.values.is_some()),
                ("allowed", raw.allowed.is_some()),
                ("direction", raw.direction.is_some()),
                ("max_delta", raw.max_delta.is_some()),
                ("on_violation", raw.on_violation.is_some()),
            ])?;
            let left = raw.left.ok_or_else(|| invalid("compare 规则缺少 left".into()))?;
            let right = raw.right.ok_or_else(|| invalid("compare 规则缺少 right".into()))?;
            let op_text = raw.op.ok_or_else(|| invalid("compare 规则缺少 op".into()))?;
            let op = CompareOp::parse(&op_text)
                .ok_or_else(|| invalid(format!("比较符 {op_text} 不合法（<= < >= > == !=）")))?;
            RuleKind::Compare { left, op, right }
        }
        other => return Err(invalid(format!("未知规则类型 {other}（只有 range/step/enum/states/max_delta/compare）"))),
    };

    Ok(GateRule { id: raw.id, target, kind })
}

fn position_of(text: &str, needle: &str) -> (u32, u32) {
    match text.find(needle) {
        Some(offset) => {
            let before = &text[..offset];
            let line = before.bytes().filter(|b| *b == b'\n').count() as u32 + 1;
            let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
            let column = before[line_start..].chars().count() as u32 + 1;
            (line, column)
        }
        None => (1, 1),
    }
}

// ---------------------------------------------------------------------------
// Canonical serialization + seal
// ---------------------------------------------------------------------------

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn json_num(v: f64) -> String {
    serde_json::to_string(&v).unwrap_or_else(|_| "0".into())
}

fn canonical_target(target: &Target) -> String {
    match target {
        Target::Param(id) => format!("{{\"param\":{}}}", json_str(id)),
        Target::Group(group) => format!("{{\"group\":{}}}", json_str(group)),
        Target::All => "{\"all\":true}".to_string(),
    }
}

fn canonical_rule(rule: &GateRule) -> String {
    let mut parts: Vec<(String, String)> = Vec::with_capacity(8);
    parts.push(("id".into(), json_str(&rule.id)));
    parts.push(("type".into(), json_str(rule.kind.type_name())));
    parts.push(("target".into(), canonical_target(&rule.target)));
    match &rule.kind {
        RuleKind::Range { min, max, on_violation } => {
            parts.push(("min".into(), json_num(*min)));
            parts.push(("max".into(), json_num(*max)));
            parts.push((
                "on_violation".into(),
                json_str(match on_violation {
                    OnViolation::Block => "block",
                    OnViolation::Flag => "flag",
                }),
            ));
        }
        RuleKind::Step { step } => parts.push(("step".into(), json_num(*step))),
        RuleKind::Enum { values } => {
            let list: Vec<String> = values.iter().map(|v| json_num(*v)).collect();
            parts.push(("values".into(), format!("[{}]", list.join(","))));
        }
        RuleKind::States { allowed, direction } => {
            let list: Vec<String> = allowed.iter().map(|s| json_str(s.as_str())).collect();
            parts.push(("allowed".into(), format!("[{}]", list.join(","))));
            parts.push(("direction".into(), json_str(direction.as_str())));
        }
        RuleKind::MaxDelta { max_delta } => parts.push(("max_delta".into(), json_num(*max_delta))),
        RuleKind::Compare { left, op, right } => {
            parts.push(("left".into(), json_str(left)));
            parts.push(("op".into(), json_str(op.as_str())));
            parts.push(("right".into(), json_str(right)));
        }
    }
    let body: Vec<String> = parts.into_iter().map(|(k, v)| format!("{}:{}", json_str(&k), v)).collect();
    format!("{{{}}}", body.join(","))
}

/// The bytes the `_header.crc32` covers: compact JSON, fixed key order, sorted sets.
pub fn canonical_payload(rules: &[GateRule]) -> String {
    let body: Vec<String> = rules.iter().map(canonical_rule).collect();
    format!("{{\"rules\":[{}]}}", body.join(","))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealReport {
    pub path: PathBuf,
    pub rule_count: usize,
    pub payload_len: usize,
    pub crc32: u32,
}

/// Recompute `payload_len`/`crc32` and rewrite the file in canonical form.
pub fn seal_file(path: &Path) -> Result<SealReport, GateError> {
    let parsed = parse_file(path)?;
    let canonical = canonical_payload(&parsed.rules);
    let crc = crc32fast::hash(canonical.as_bytes());
    let out = format!(
        "{{\n  \"_header\": {{\n    \"magic\": \"{HEADER_MAGIC}\",\n    \"schema_version\": {SCHEMA_VERSION},\n    \"payload_len\": {},\n    \"crc32\": {}\n  }},\n  \"payload\": {canonical}\n}}\n",
        canonical.len(),
        crc
    );
    atomic_write(path, out.as_bytes())?;
    Ok(SealReport { path: path.to_path_buf(), rule_count: parsed.rules.len(), payload_len: canonical.len(), crc32: crc })
}

/// Seal every `*.json` under `<config_dir>/gate` (general.json, model/, device/).
pub fn seal_dir(config_dir: &Path) -> Result<Vec<SealReport>, GateError> {
    let root = config_dir.join("gate");
    let mut files = Vec::new();
    collect_json(&root, &mut files)?;
    files.sort();
    files.iter().map(|path| seal_file(path)).collect()
}

fn collect_json(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), GateError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(GateError::Io { path: dir.to_path_buf(), message: e.to_string() }),
    };
    for entry in entries {
        let entry = entry.map_err(|e| GateError::Io { path: dir.to_path_buf(), message: e.to_string() })?;
        let path = entry.path();
        if path.is_dir() {
            collect_json(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
            out.push(path);
        }
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), GateError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let io_err = |e: std::io::Error| GateError::Io { path: path.to_path_buf(), message: e.to_string() };
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(io_err)?;
    tmp.write_all(bytes).map_err(io_err)?;
    tmp.as_file().sync_all().map_err(io_err)?;
    tmp.persist(path).map_err(|e| io_err(e.error))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Runtime evaluation
// ---------------------------------------------------------------------------

/// Values visible to `compare`; the new value is stored under the parameter's own ID.
pub type ValueMap = HashMap<String, f64>;

pub struct WriteContext<'a> {
    pub param: &'a ParamMeta,
    pub value: f64,
    pub current: Option<f64>,
    pub state: StateName,
    pub values: &'a ValueMap,
}

impl Gate {
    /// Downstream gate check. `on_violation = flag` is ignored here: writes always block (V1).
    pub fn check_write(&self, ctx: &WriteContext<'_>) -> Result<(), GateViolation> {
        for loaded in &self.rules {
            if !loaded.rule.target.matches(ctx.param) {
                continue;
            }
            if let Some(detail) = eval_write(&loaded.rule.kind, ctx) {
                return Err(GateViolation {
                    rule_id: loaded.rule.id.clone(),
                    layer: loaded.layer,
                    file: loaded.file.clone(),
                    line: loaded.line,
                    column: loaded.column,
                    detail,
                });
            }
        }
        Ok(())
    }

    /// Upstream gate check: never blocks, returns every rule the value violates so the caller
    /// can mark it "非法" (2001) and keep the sample.
    pub fn check_read(&self, param: &ParamMeta, value: f64, state: StateName, values: &ValueMap) -> Vec<GateViolation> {
        let mut out = Vec::new();
        for loaded in &self.rules {
            if !loaded.rule.target.matches(param) {
                continue;
            }
            let ctx = WriteContext { param, value, current: None, state, values };
            let hit = match &loaded.rule.kind {
                RuleKind::States { direction, .. } if !direction.includes(Direction::Read) => None,
                RuleKind::MaxDelta { .. } => None,
                kind => eval_write(kind, &ctx),
            };
            if let Some(detail) = hit {
                out.push(GateViolation {
                    rule_id: loaded.rule.id.clone(),
                    layer: loaded.layer,
                    file: loaded.file.clone(),
                    line: loaded.line,
                    column: loaded.column,
                    detail,
                });
            }
        }
        out
    }
}

fn eval_write(kind: &RuleKind, ctx: &WriteContext<'_>) -> Option<String> {
    let tol = |a: f64, b: f64| 1e-9 * a.abs().max(b.abs()).max(1.0);
    match kind {
        RuleKind::Range { min, max, .. } => {
            if ctx.value < *min - tol(ctx.value, *min) || ctx.value > *max + tol(ctx.value, *max) {
                Some(format!("值 {} 不在门禁区间 [{min}, {max}] 内", ctx.value))
            } else {
                None
            }
        }
        RuleKind::Step { step } => {
            let ratio = (ctx.value - ctx.param.min) / step;
            if (ratio - ratio.round()).abs() > 1e-6 * ratio.abs().max(1.0) {
                Some(format!("值 {} 不是步进 {step}（起点 {}）的整数倍", ctx.value, ctx.param.min))
            } else {
                None
            }
        }
        RuleKind::Enum { values } => {
            if values.iter().any(|v| (v - ctx.value).abs() <= tol(*v, ctx.value)) {
                None
            } else {
                Some(format!("值 {} 不在枚举 {values:?} 内", ctx.value))
            }
        }
        RuleKind::States { allowed, direction } => {
            if direction.includes(Direction::Write) && !allowed.contains(&ctx.state) {
                Some(format!("写操作不允许在状态 {} 下执行", ctx.state.as_str()))
            } else {
                None
            }
        }
        RuleKind::MaxDelta { max_delta } => match ctx.current {
            Some(current) if (ctx.value - current).abs() > max_delta + tol(ctx.value, current) => {
                Some(format!("相对当前值 {current} 的变化量超过 {max_delta}"))
            }
            _ => None,
        },
        RuleKind::Compare { left, op, right } => {
            let (Some(l), Some(r)) = (ctx.values.get(left), ctx.values.get(right)) else {
                return None; // values unknown: rule cannot be evaluated, validate layer logs it
            };
            if op.holds(*l, *r) {
                None
            } else {
                Some(format!("{left}={l} 不满足 {left} {} {right}（{right}={r}）", op.as_str()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdef::{Access, DType, OutOfRange, Persistence};
    use std::fs;

    fn param(id: &str, group: &str, min: f64, max: f64) -> ParamMeta {
        ParamMeta {
            id: id.into(),
            display_name: id.into(),
            group: group.into(),
            dtype: DType::Float32,
            unit: "".into(),
            min,
            max,
            step: 0.01,
            default: min,
            persistence: Persistence::Ram,
            out_of_range: OutOfRange::Block,
            access: Access::Rw,
            param_set_version: 1,
            description: String::new(),
            condition: String::new(),
            migrate: None,
        }
    }

    fn table() -> ModelTable {
        ModelTable {
            model: "JDY-31".into(),
            business_type: "sample".into(),
            params: vec![
                param("POS_KP", "位置环", 0.0, 10.0),
                param("POS_KI", "位置环", 0.0, 5.0),
                param("INT_LIMIT", "限幅", 0.0, 100.0),
                param("OUT_LIMIT", "限幅", 0.0, 90.0),
            ],
        }
    }

    fn rule(id: &str, target: Target, kind: RuleKind) -> GateRule {
        GateRule { id: id.into(), target, kind }
    }

    fn write_file(dir: &Path, rel: &str, rules: &[GateRule]) -> PathBuf {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let canonical = canonical_payload(rules);
        let crc = crc32fast::hash(canonical.as_bytes());
        let text = format!(
            "{{\n  \"_header\": {{\"magic\": \"BTDG\", \"schema_version\": 1, \"payload_len\": {}, \"crc32\": {}}},\n  \"payload\": {canonical}\n}}\n",
            canonical.len(),
            crc
        );
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn canonical_roundtrip_is_stable_and_seal_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate/general.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"_header":{"magic":"BTDG","schema_version":1,"payload_len":0,"crc32":0},"payload":{"rules":[
                    {"id":"a","type":"range","target":{"all":true},"min":0,"max":10},
                    {"id":"b","type":"states","target":{"group":"位置环"},"allowed":["running","idle"],"direction":"write"}
                ]}}"#,
        )
        .unwrap();

        let first = seal_file(&path).unwrap();
        assert_eq!(first.rule_count, 2);
        let once = fs::read_to_string(&path).unwrap();
        let second = seal_file(&path).unwrap();
        let twice = fs::read_to_string(&path).unwrap();
        assert_eq!(once, twice);
        assert_eq!(first.crc32, second.crc32);
        assert!(once.contains("\"allowed\":[\"idle\",\"running\"]"), "sets are normalized: {once}");
        assert!(once.contains("\"on_violation\":\"block\""), "default is explicit: {once}");

        let loaded = Gate::load(dir.path(), "", None).unwrap();
        assert_eq!(loaded.rules().len(), 2);
        loaded.validate(&table()).unwrap();
    }

    #[test]
    fn tampered_payload_is_refused_with_seal_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "gate/general.json",
            &[rule("a", Target::All, RuleKind::Range { min: 0.0, max: 10.0, on_violation: OnViolation::Block })],
        );
        let text = fs::read_to_string(&path).unwrap().replace("\"max\":10.0", "\"max\":20.0");
        fs::write(&path, text).unwrap();
        let err = Gate::load(dir.path(), "", None).unwrap_err();
        assert_eq!(err.code(), GATE_SEAL_MISMATCH);
        assert!(matches!(err, GateError::SealMismatch { .. }));
    }

    #[test]
    fn parse_errors_carry_line_and_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        fs::write(&path, "{\n  \"_header\": {\"magic\": \"BTDG\",\n").unwrap();
        let err = parse_file(&path).unwrap_err();
        match err {
            GateError::Parse { line, column, .. } => {
                assert!(line >= 1);
                assert!(column >= 1);
            }
            other => panic!("expected parse error, got {other}"),
        }
        assert_eq!(parse_file(&path).unwrap_err().code(), GATE_RULE_PARSE);
    }

    #[test]
    fn structural_rule_errors_are_reported_with_position() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        fs::write(
            &path,
            r#"{"_header":{"magic":"BTDG","schema_version":1,"payload_len":0,"crc32":0},
"payload":{"rules":[
  {"id":"x","type":"range","target":{"param":"POS_KP","all":true},"min":0,"max":1}
]}}"#,
        )
        .unwrap();
        let err = parse_file(&path).unwrap_err();
        match err {
            GateError::RuleInvalid { line, column, rule_id, detail, .. } => {
                assert_eq!(rule_id, "x");
                assert!(line > 1, "line should point at the rule, got {line}");
                assert!(column >= 1);
                assert!(detail.contains("target"), "{detail}");
            }
            other => panic!("expected rule error, got {other}"),
        }
    }

    #[test]
    fn lower_layer_may_tighten_but_not_loosen() {
        let table = table();
        let upper = Gate {
            rules: vec![LoadedRule {
                rule: rule("range", Target::Group("位置环".into()), RuleKind::Range {
                    min: 0.0,
                    max: 10.0,
                    on_violation: OnViolation::Block,
                }),
                layer: GateLayer::General,
                file: "general.json".into(),
                line: 5,
                column: 7,
            }],
        };
        let mut tighten = upper.clone();
        tighten.rules.push(LoadedRule {
            rule: rule("range", Target::Param("POS_KP".into()), RuleKind::Range {
                min: 2.0,
                max: 8.0,
                on_violation: OnViolation::Block,
            }),
            layer: GateLayer::Model,
            file: "model.json".into(),
            line: 3,
            column: 3,
        });
        tighten.validate(&table).unwrap();

        let mut loosen = upper.clone();
        loosen.rules.push(LoadedRule {
            rule: rule("range", Target::Param("POS_KP".into()), RuleKind::Range {
                min: -1.0,
                max: 12.0,
                on_violation: OnViolation::Block,
            }),
            layer: GateLayer::Model,
            file: "model.json".into(),
            line: 3,
            column: 3,
        });
        let err = loosen.validate(&table).unwrap_err();
        assert_eq!(err.code(), GATE_LOOSEN);
        match err {
            GateError::Loosen { line, column, rule_id, upper_file, .. } => {
                assert_eq!((line, column), (3, 3));
                assert_eq!(rule_id, "range");
                assert_eq!(upper_file, PathBuf::from("general.json"));
            }
            other => panic!("expected loosen, got {other}"),
        }
    }

    #[test]
    fn same_layer_rules_do_not_trigger_loosen() {
        let gate = Gate::from_rules(vec![
            rule("a", Target::All, RuleKind::Range { min: 0.0, max: 10.0, on_violation: OnViolation::Block }),
            rule("b", Target::All, RuleKind::Range { min: -5.0, max: 20.0, on_violation: OnViolation::Block }),
        ]);
        gate.validate(&table()).unwrap();
    }

    #[test]
    fn each_rule_type_tightens_only_downwards() {
        let checks: Vec<(RuleKind, RuleKind, bool)> = vec![
            (RuleKind::Step { step: 0.1 }, RuleKind::Step { step: 0.5 }, true),
            (RuleKind::Step { step: 0.1 }, RuleKind::Step { step: 0.05 }, false),
            (RuleKind::Step { step: 0.1 }, RuleKind::Step { step: 0.3 }, true),
            (RuleKind::Enum { values: vec![1.0, 2.0] }, RuleKind::Enum { values: vec![1.0] }, true),
            (RuleKind::Enum { values: vec![1.0] }, RuleKind::Enum { values: vec![1.0, 3.0] }, false),
            (RuleKind::MaxDelta { max_delta: 5.0 }, RuleKind::MaxDelta { max_delta: 2.0 }, true),
            (RuleKind::MaxDelta { max_delta: 5.0 }, RuleKind::MaxDelta { max_delta: 7.0 }, false),
            (
                RuleKind::States { allowed: StateName::ALL.into_iter().collect(), direction: Direction::Both },
                RuleKind::States {
                    allowed: [StateName::Idle].into_iter().collect(),
                    direction: Direction::Write,
                },
                true,
            ),
            (
                RuleKind::States {
                    allowed: [StateName::Idle].into_iter().collect(),
                    direction: Direction::Read,
                },
                RuleKind::States {
                    allowed: [StateName::Idle, StateName::Running].into_iter().collect(),
                    direction: Direction::Read,
                },
                false,
            ),
        ];
        for (upper, lower, tighten_ok) in checks {
            let result = loosening(&upper, &lower);
            assert_eq!(result.is_none(), tighten_ok, "upper={upper:?} lower={lower:?} -> {result:?}");
        }
    }

    #[test]
    fn unknown_compare_operand_is_rejected() {
        let gate = Gate::from_rules(vec![rule("c", Target::Param("POS_KP".into()), RuleKind::Compare {
            left: "POS_KP".into(),
            op: CompareOp::Le,
            right: "NOPE".into(),
        })]);
        let err = gate.validate(&table()).unwrap_err();
        assert_eq!(err.code(), GATE_RULE_VIOLATION);
    }

    #[test]
    fn write_checks_all_six_rule_types() {
        let table = table();
        let kp = &table.params[0];
        let mut values = ValueMap::new();
        values.insert("INT_LIMIT".into(), 30.0);
        values.insert("OUT_LIMIT".into(), 40.0);

        let gate = Gate::from_rules(vec![
            rule("r", Target::All, RuleKind::Range { min: 0.0, max: 10.0, on_violation: OnViolation::Flag }),
            rule("s", Target::All, RuleKind::Step { step: 0.5 }),
            rule("e", Target::All, RuleKind::Enum { values: vec![0.0, 5.0, 10.0] }),
            rule("st", Target::All, RuleKind::States {
                allowed: [StateName::Idle, StateName::Running].into_iter().collect(),
                direction: Direction::Both,
            }),
            rule("d", Target::All, RuleKind::MaxDelta { max_delta: 1.0 }),
            rule("c", Target::All, RuleKind::Compare {
                left: "INT_LIMIT".into(),
                op: CompareOp::Le,
                right: "OUT_LIMIT".into(),
            }),
        ]);
        fn ctx<'a>(
            param: &'a ParamMeta,
            value: f64,
            current: Option<f64>,
            state: StateName,
            values: &'a ValueMap,
        ) -> WriteContext<'a> {
            WriteContext { param, value, current, state, values }
        }
        assert!(gate.check_write(&ctx(kp, 5.0, Some(4.5), StateName::Idle, &values)).is_ok());
        assert_eq!(gate.check_write(&ctx(kp, 11.0, None, StateName::Idle, &values)).unwrap_err().rule_id, "r");
        assert_eq!(gate.check_write(&ctx(kp, 5.2, None, StateName::Idle, &values)).unwrap_err().rule_id, "s");
        assert_eq!(gate.check_write(&ctx(kp, 1.0, None, StateName::Idle, &values)).unwrap_err().rule_id, "e");
        assert_eq!(gate.check_write(&ctx(kp, 5.0, None, StateName::Sleep, &values)).unwrap_err().rule_id, "st");
        assert_eq!(gate.check_write(&ctx(kp, 10.0, Some(5.0), StateName::Idle, &values)).unwrap_err().rule_id, "d");
        // compare fails: INT_LIMIT 50 > OUT_LIMIT 40
        values.insert("INT_LIMIT".into(), 50.0);
        assert_eq!(gate.check_write(&ctx(kp, 5.0, None, StateName::Idle, &values)).unwrap_err().rule_id, "c");
        values.insert("INT_LIMIT".into(), 30.0);
        assert!(gate.check_write(&ctx(kp, 5.0, None, StateName::Idle, &values)).is_ok());
    }

    #[test]
    fn upstream_flags_without_blocking_and_skips_write_only_state_rules() {
        let table = table();
        let kp = &table.params[0];
        let values = ValueMap::new();
        let gate = Gate::from_rules(vec![
            rule("r", Target::All, RuleKind::Range { min: 0.0, max: 10.0, on_violation: OnViolation::Flag }),
            rule("st", Target::All, RuleKind::States {
                allowed: [StateName::Idle].into_iter().collect(),
                direction: Direction::Write,
            }),
        ]);
        let hits = gate.check_read(kp, 42.0, StateName::Sleep, &values);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].rule_id, "r");
        assert!(gate.check_read(kp, 5.0, StateName::Sleep, &values).is_empty());
    }

    #[test]
    fn load_applies_general_model_device_in_order() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "gate/general.json",
            &[rule("g", Target::All, RuleKind::MaxDelta { max_delta: 10.0 })],
        );
        write_file(
            dir.path(),
            "gate/model/JDY-31.json",
            &[rule("m", Target::All, RuleKind::MaxDelta { max_delta: 5.0 })],
        );
        write_file(
            dir.path(),
            "gate/device/JDY-31/CAR_A_0123456789ABCDEF01234567.json",
            &[rule("d", Target::All, RuleKind::MaxDelta { max_delta: 2.0 })],
        );
        let gate = Gate::load(dir.path(), "JDY-31", Some("CAR_A_0123456789ABCDEF01234567")).unwrap();
        assert_eq!(gate.rules().len(), 3);
        assert_eq!(gate.rules()[0].layer, GateLayer::General);
        assert_eq!(gate.rules()[1].layer, GateLayer::Model);
        assert_eq!(gate.rules()[2].layer, GateLayer::Device);
        gate.validate(&table()).unwrap();

        // The device layer tries to widen the model layer.
        write_file(
            dir.path(),
            "gate/device/JDY-31/CAR_A_0123456789ABCDEF01234567.json",
            &[rule("d", Target::All, RuleKind::MaxDelta { max_delta: 8.0 })],
        );
        let gate = Gate::load(dir.path(), "JDY-31", Some("CAR_A_0123456789ABCDEF01234567")).unwrap();
        let err = gate.validate(&table()).unwrap_err();
        assert_eq!(err.code(), GATE_LOOSEN);
        assert!(err.to_string().contains("CAR_A_0123456789ABCDEF01234567.json"), "{err}");
    }

    #[test]
    fn missing_layer_files_are_allowed_but_bad_names_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Gate::load(dir.path(), "JDY-31", Some("CAR_A")).unwrap();
        assert!(gate.is_empty());

        let err = Gate::load(dir.path(), "JDY-31", Some("../evil")).unwrap_err();
        assert!(err.to_string().contains("设备文件名不合法"), "{err}");
    }

    #[test]
    fn seal_dir_processes_every_rule_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gate/model/JDY-31.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Unsealed file: valid JSON, stale zero header.
        fs::write(
            &path,
            r#"{"_header":{"magic":"BTDG","schema_version":1,"payload_len":0,"crc32":0},
"payload":{"rules":[{"id":"a","type":"step","target":{"all":true},"step":0.1}]}}"#,
        )
        .unwrap();
        assert!(Gate::load(dir.path(), "JDY-31", None).is_err());
        let reports = seal_dir(dir.path()).unwrap();
        assert_eq!(reports.len(), 1);
        let gate = Gate::load(dir.path(), "JDY-31", None).unwrap();
        assert_eq!(gate.rules().len(), 1);
    }
}