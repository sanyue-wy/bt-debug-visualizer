//! Parameter metadata table (R22, V20, AC-38) — the single source of truth for UI controls,
//! ranges, validation rules and persistence. Phase 2 adds business-type overlay arbitration
//! (`overlay`, AC-05/AC-45): conflicting rows resolve towards the stricter side and every
//! decision is reported for the load log.
//!
//! Parameter IDs are ASCII short names shared with firmware (R22); in-frame encoding is
//! `len(1) + ASCII ≤16` per `docs/appendix-a-draft.md` v1.0 §1.5.
//!
//! TODO(T5): the real parameter lists per business type are supplied and confirmed by the user
//! before phase 2. `config.sample/pdef/HC-05/car_primary.json` is a sample only.

use errors::PARAM_TABLE_INVALID;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub mod profile;
pub use profile::{
    profile_path, ActiveProfile, AutotuneActuator, AutotunePreconditions, AutotuneProfile, ChassisKind,
    ChassisProfile, LimitRange, MotorKind, MotorLimits, MotorProfile, ParamGroups, ParamTriple, ProfileError,
    ProfileIssue, ServoProfile, TelemetryChannelDef, TelemetryFieldDef, TelemetryFieldKind,
    DEFAULT_ACTION_TIMEOUT_MS, DEFAULT_TELEM_MOTION_THRESHOLD, PROFILE_SCHEMA_VERSION,
    UNKNOWN_MODEL_MAX_OPEN_LOOP_PCT, UNKNOWN_MODEL_MAX_SPEED_MMPS, UNKNOWN_MODEL_MAX_TURN_DPS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DType {
    Float32,
    Float64,
    Int32,
    Uint8,
    Uint16,
    Bool,
    Enum,
    String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Persistence {
    /// Runtime parameter: RAM only, reset on power cycle (R10, AC-37).
    Ram,
    /// Calibration parameter: may be written to device Flash.
    Persistable,
    /// Read-only telemetry.
    Readonly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutOfRange {
    /// Downstream: reject and do not send; upstream: mark illegal and pass (R32).
    Block,
    /// Upstream telemetry: mark and pass; downstream still rejected (V1).
    Flag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Rw,
    R,
}

/// One row of the 14-column table. `condition` and `migrate` are reserved extension columns
/// (R21, AGENT_PROMPT §3.6) and may be absent in phase 1 files.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ParamMeta {
    /// ASCII short name, 1-16 chars [A-Z0-9_], shared with firmware (appendix A §1.5).
    pub id: String,
    pub display_name: String,
    pub group: String,
    pub dtype: DType,
    pub unit: String,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub default: f64,
    pub persistence: Persistence,
    pub out_of_range: OutOfRange,
    pub access: Access,
    pub param_set_version: u32,
    pub description: String,
    /// Optional applicability note, e.g. "仅已连接空闲" (AC-25 use case).
    #[serde(default)]
    pub condition: String,
    /// Reserved for rename/unit conversion (R21). Not enabled in phase 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migrate: Option<Migrate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Migrate {
    pub from: String,
    #[serde(default = "one")]
    pub scale: f64,
    #[serde(default)]
    pub invert_bits: bool,
}

fn one() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelTable {
    pub model: String,
    /// Accept both `businessType` and the sample/config spelling `business_type`.
    #[serde(alias = "business_type")]
    pub business_type: String,
    pub params: Vec<ParamMeta>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Issue {
    pub param_id: String,
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
pub enum PdefError {
    #[error("read {path}: {source}")]
    Io { path: String, source: std::io::Error },
    #[error("parse {path}: {source}")]
    Parse { path: String, source: serde_json::Error },
    #[error("invalid parameter table: {} issue(s), first: {first}", issues.len())]
    Invalid { issues: Vec<Issue>, first: String },
    #[error("{0}")]
    Store(String),
}

impl PdefError {
    pub fn code(&self) -> u16 {
        PARAM_TABLE_INVALID
    }
}

impl ModelTable {
    /// Accept either a bare table or the dual-slot file shape `{_header, payload}` used by
    /// `config/pdef/` (R7).
    pub fn from_json_str(text: &str) -> Result<Self, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(text)?;
        let body = value.get("payload").cloned().unwrap_or(value);
        serde_json::from_value(body)
    }

    /// Load a **sealed** table (R14: `_header` magic + payload_len + crc32). An unsealed or
    /// tampered file refuses to start (OI-11) instead of silently using edited ranges.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, PdefError> {
        let path = path.as_ref();
        let (payload, _) = store::load_sealed(path).map_err(|e| {
            PdefError::Store(format!(
                "{}: 参数表未封存或已损坏（{}）；请运行 `bt-debugd seal <文件>` 后重启",
                path.display(),
                e
            ))
        })?;
        serde_json::from_value(payload).map_err(|e| PdefError::Parse { path: path.display().to_string(), source: e })
    }

    /// Structural self-consistency used by the self-test (AC-31 item 4).
    pub fn validate(&self) -> Result<(), Vec<Issue>> {
        let mut issues = Vec::new();
        if self.params.is_empty() {
            issues.push(Issue { param_id: String::new(), message: "表中没有任何参数".into() });
        }
        let mut seen = std::collections::HashSet::new();
        for p in &self.params {
            let mut bad = |msg: String| issues.push(Issue { param_id: p.id.clone(), message: msg });

            if p.id.is_empty() || p.id.len() > 16 || !p.id.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
                bad("参数 ID 必须是 1-16 位 ASCII 大写字母/数字/下划线".into());
            }
            if !seen.insert(p.id.clone()) {
                bad("参数 ID 重复".into());
            }
            if p.display_name.is_empty() {
                bad("显示名为空".into());
            }
            if !p.min.is_finite() || !p.max.is_finite() || p.min >= p.max {
                bad(format!("范围不合法: min={} max={}", p.min, p.max));
            }
            if !p.step.is_finite() || p.step <= 0.0 {
                bad(format!("步进必须 > 0，当前 {}", p.step));
            }
            if !p.default.is_finite() || p.default < p.min || p.default > p.max {
                bad(format!("默认值 {} 不在 [{} , {}] 内", p.default, p.min, p.max));
            } else if p.step > 0.0 {
                let steps = (p.default - p.min) / p.step;
                if (steps - steps.round()).abs() > 1e-6 {
                    bad(format!("默认值 {} 不是步进 {} 的整数倍（相对 min）", p.default, p.step));
                }
            }
            if p.access == Access::R && p.persistence == Persistence::Persistable {
                bad("只读参数不应标记为可持久化".into());
            }
            if p.dtype == DType::Bool && (p.min != 0.0 || p.max != 1.0) {
                bad("bool 参数的范围必须是 0..1".into());
            }
            if p.param_set_version == 0 {
                bad("参数集版本从 1 开始（R29）".into());
            }
        }
        if issues.is_empty() { Ok(()) } else { Err(issues) }
    }
}

// ---------------------------------------------------------------------------
// Business-type overlay (AC-05, AC-45)
// ---------------------------------------------------------------------------

/// One arbitration decision, written to the persistent log when tables are stacked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub param_id: String,
    pub field: &'static str,
    pub sources: Vec<String>,
    pub chosen: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverlayIssue {
    pub param_id: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct Overlay {
    pub table: ModelTable,
    pub decisions: Vec<Decision>,
}

#[derive(Debug, thiserror::Error)]
pub enum OverlayError {
    #[error(transparent)]
    Load(#[from] PdefError),
    #[error("至少需要一个业务类型")]
    Empty,
    #[error("业务类型叠加冲突: {}", conflicts_text(.0))]
    Conflicts(Vec<OverlayIssue>),
}

fn conflicts_text(issues: &[OverlayIssue]) -> String {
    issues.iter().map(|i| i.message.as_str()).collect::<Vec<_>>().join("；")
}

impl OverlayError {
    pub fn code(&self) -> u16 {
        PARAM_TABLE_INVALID
    }
}

/// Load `<dir>/<name>_primary.json` (CRC-verified dual slot) or a plain `<dir>/<name>.json`.
pub fn load_business_type(dir: &Path, name: &str) -> Result<ModelTable, PdefError> {
    let primary = dir.join(format!("{name}_primary.json"));
    if primary.is_file() {
        let slots = store::SlotPair::for_base(&dir.join(name));
        let outcome = store::load(&slots, store::SCHEMA_VERSION, None).map_err(|e| PdefError::Store(e.to_string()))?;
        let payload = outcome.payload.ok_or_else(|| {
            PdefError::Store(format!("{}: 主备槽均不可读（可能均损坏）", slots.primary().display()))
        })?;
        return serde_json::from_value(payload)
            .map_err(|e| PdefError::Parse { path: primary.display().to_string(), source: e });
    }
    ModelTable::load(dir.join(format!("{name}.json")))
}

/// Load and stack business types in the given order (e.g. 陀螺仪 + 小车). Values common to
/// several tables are merged towards the stricter side; every change is recorded as a
/// `Decision` for the load log (AC-05).
pub fn load_overlay(dir: &Path, business_types: &[String]) -> Result<Overlay, OverlayError> {
    if business_types.is_empty() {
        return Err(OverlayError::Empty);
    }
    let mut layers = Vec::with_capacity(business_types.len());
    for name in business_types {
        layers.push((name.clone(), load_business_type(dir, name)?));
    }
    overlay(&layers).map_err(OverlayError::Conflicts)
}

/// Pure overlay: 范围取交集、阻断优先于标记、只读优先于读写、步进取更大者。
pub fn overlay(layers: &[(String, ModelTable)]) -> Result<Overlay, Vec<OverlayIssue>> {
    let mut issues = Vec::new();
    if layers.is_empty() {
        return Err(vec![OverlayIssue { param_id: String::new(), message: "至少需要一个业务类型".into() }]);
    }
    let model = layers[0].1.model.clone();
    for (name, table) in layers {
        if table.model != model {
            issues.push(OverlayIssue {
                param_id: String::new(),
                message: format!("业务类型 {name} 的型号 {} 与 {model} 不一致，不能叠加", table.model),
            });
        }
    }

    let mut order: Vec<String> = Vec::new();
    for (_, table) in layers {
        for param in &table.params {
            if !order.contains(&param.id) {
                order.push(param.id.clone());
            }
        }
    }

    let mut params = Vec::new();
    let mut decisions = Vec::new();
    for id in order {
        let sources: Vec<(&String, &ParamMeta)> = layers
            .iter()
            .filter_map(|(name, table)| {
                table.params.iter().find(|p| p.id == id).map(|p| (name, p))
            })
            .collect();
        let (first_name, first) = sources[0];
        let names: Vec<String> = sources.iter().map(|(n, _)| (*n).clone()).collect();
        let mut local: Vec<Decision> = Vec::new();
        let note = |local: &mut Vec<Decision>, field: &'static str, chosen: String, reason: String| {
            local.push(Decision {
                param_id: id.clone(),
                field,
                sources: names.clone(),
                chosen,
                reason,
            });
        };

        if let Some((other_name, other)) = sources.iter().find(|(_, p)| p.dtype != first.dtype) {
            issues.push(OverlayIssue {
                param_id: id.clone(),
                message: format!("数据类型冲突：{first_name} 为 {:?}，{other_name} 为 {:?}", first.dtype, other.dtype),
            });
            continue;
        }

        let min = sources.iter().map(|(_, p)| p.min).fold(f64::NEG_INFINITY, f64::max);
        let max = sources.iter().map(|(_, p)| p.max).fold(f64::INFINITY, f64::min);
        if min > max {
            issues.push(OverlayIssue {
                param_id: id.clone(),
                message: format!("叠加后范围为空：[{min}, {max}]"),
            });
            continue;
        }
        if sources.iter().any(|(_, p)| p.min != min) || sources.iter().any(|(_, p)| p.max != max) {
            note(
                &mut local,
                "range",
                format!("[{min}, {max}]"),
                "范围取交集（更严格）".into(),
            );
        }

        let step = sources.iter().map(|(_, p)| p.step).fold(f64::NEG_INFINITY, f64::max);
        if sources.iter().any(|(_, p)| p.step != step) {
            note(&mut local, "step", format!("{step}"), "步进取更大者（更严格）".into());
        }

        let persistence = if sources.iter().any(|(_, p)| p.persistence == Persistence::Ram) {
            Persistence::Ram
        } else if sources.iter().any(|(_, p)| p.persistence == Persistence::Readonly) {
            Persistence::Readonly
        } else {
            Persistence::Persistable
        };
        if sources.iter().any(|(_, p)| p.persistence != persistence) {
            note(
                &mut local,
                "persistence",
                format!("{persistence:?}"),
                "RAM/只读优先于可持久化（更严格）".into(),
            );
        }

        let out_of_range = if sources.iter().any(|(_, p)| p.out_of_range == OutOfRange::Block) {
            OutOfRange::Block
        } else {
            OutOfRange::Flag
        };
        if sources.iter().any(|(_, p)| p.out_of_range != out_of_range) {
            note(&mut local, "outOfRange", format!("{out_of_range:?}"), "阻断优先于标记".into());
        }

        let access = if sources.iter().any(|(_, p)| p.access == Access::R) { Access::R } else { Access::Rw };
        if sources.iter().any(|(_, p)| p.access != access) {
            note(&mut local, "access", format!("{access:?}"), "只读优先于读写".into());
        }

        let param_set_version = sources.iter().map(|(_, p)| p.param_set_version).max().unwrap_or(1);
        if sources.iter().any(|(_, p)| p.param_set_version != param_set_version) {
            note(
                &mut local,
                "paramSetVersion",
                param_set_version.to_string(),
                "取较大版本（单调递增）".into(),
            );
        }

        let group = first_non_empty(&sources, |p| &p.group).unwrap_or_default();
        if sources.iter().filter(|(_, p)| !p.group.is_empty()).any(|(_, p)| p.group != group) {
            note(&mut local, "group", group.clone(), "取首个非空分组".into());
        }
        let display_name = first_non_empty(&sources, |p| &p.display_name).unwrap_or_else(|| id.clone());
        let unit = first_non_empty(&sources, |p| &p.unit).unwrap_or_default();
        let description = first_non_empty(&sources, |p| &p.description).unwrap_or_default();
        let condition = join_distinct(&sources, |p| &p.condition);
        let migrate = sources.iter().find_map(|(_, p)| p.migrate.clone());

        let mut default = first.default;
        if default < min || default > max {
            default = default.clamp(min, max);
            note(&mut local, "default", format!("{default}"), "默认值超出交集范围，已夹紧".into());
        }
        if step > 0.0 {
            let aligned = min + ((default - min) / step).round() * step;
            let aligned = aligned.clamp(min, max);
            if (aligned - default).abs() > 1e-9 {
                default = aligned;
                note(&mut local, "default", format!("{default}"), "默认值按合并步进对齐".into());
            }
        }

        params.push(ParamMeta {
            id: id.clone(),
            display_name,
            group,
            dtype: first.dtype,
            unit,
            min,
            max,
            step,
            default,
            persistence,
            out_of_range,
            access,
            param_set_version,
            description,
            condition,
            migrate,
        });
        decisions.extend(local);
    }

    let table = ModelTable {
        model,
        business_type: layers.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join("+"),
        params,
    };
    if let Err(validate_issues) = table.validate() {
        for issue in validate_issues {
            issues.push(OverlayIssue { param_id: issue.param_id, message: issue.message });
        }
    }
    if issues.is_empty() {
        Ok(Overlay { table, decisions })
    } else {
        Err(issues)
    }
}

fn first_non_empty(sources: &[(&String, &ParamMeta)], field: impl Fn(&ParamMeta) -> &String) -> Option<String> {
    sources.iter().map(|(_, p)| field(p)).find(|s| !s.is_empty()).cloned()
}

fn join_distinct(sources: &[(&String, &ParamMeta)], field: impl Fn(&ParamMeta) -> &String) -> String {
    let mut seen = Vec::new();
    for (_, p) in sources {
        let value = field(p);
        if !value.is_empty() && !seen.contains(value) {
            seen.push(value.clone());
        }
    }
    seen.join("；")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = include_str!("../../../../config.sample/pdef/HC-05/car_primary.json");

    #[test]
    fn sample_table_loads_and_is_consistent() {
        let table = ModelTable::from_json_str(SAMPLE).expect("sample table parses");
        assert_eq!(table.business_type, "car");
        assert_eq!(
            table.params.len(),
            33,
            "T5 car table: 6 position + 5 speed + 2 yaw + 6 gyro + 5 vehicle + 1 system + 8 servo"
        );
        let kp = table.params.iter().find(|p| p.id == "POS_KP").unwrap();
        assert_eq!(kp.default, 2.4);
        let filt = table.params.iter().find(|p| p.id == "GYRO_FILT").unwrap();
        assert_eq!(filt.dtype, DType::Uint8);
        assert_eq!((filt.min, filt.max), (0.0, 2.0));
        let rate = table.params.iter().find(|p| p.id == "REPORT_HZ").unwrap();
        assert_eq!((rate.min, rate.max, rate.default), (1.0, 100.0, 50.0));
        assert!(table.params.iter().all(|p| p.persistence != Persistence::Readonly));
        table.validate().expect("sample table is self-consistent");
    }

    #[test]
    fn creates_json_schema_from_same_types() {
        let schema = schemars::schema_for!(ModelTable);
        let text = serde_json::to_string(&schema).unwrap();
        assert!(text.contains("paramSetVersion"));
    }

    #[test]
    fn catches_common_table_defects() {
        let mut table = ModelTable::from_json_str(SAMPLE).unwrap();
        table.params[0].default = 99.0;
        table.params[1].id = "POS_KP".into();
        table.params.push(ParamMeta {
            id: "bad id".into(),
            ..table.params[0].clone()
        });
        let issues = table.validate().unwrap_err();
        let joined = issues.iter().map(|i| i.message.as_str()).collect::<Vec<_>>().join("|");
        assert!(joined.contains("默认值"), "{joined}");
        assert!(joined.contains("重复"), "{joined}");
        assert!(joined.contains("ASCII"), "{joined}");
    }

    fn layer(name: &str, table: &ModelTable, mutate: impl FnOnce(&mut ModelTable)) -> (String, ModelTable) {
        let mut table = table.clone();
        table.business_type = name.into();
        mutate(&mut table);
        (name.to_string(), table)
    }

    #[test]
    fn overlay_merges_towards_the_stricter_side_and_records_decisions() {
        let base = ModelTable::from_json_str(SAMPLE).unwrap();
        let other = layer("gyro", &base, |t| {
            let p = t.params.iter_mut().find(|p| p.id == "POS_KP").unwrap();
            p.min = 0.0;
            p.max = 8.0;
            p.step = 0.02;
            p.out_of_range = OutOfRange::Flag;
            p.access = Access::R;
            p.default = 8.0;
        });
        let merged = overlay(&[("car".to_string(), base.clone()), other]).unwrap();
        assert_eq!(merged.table.model, base.model);
        assert_eq!(merged.table.business_type, "car+gyro");
        let kp = merged.table.params.iter().find(|p| p.id == "POS_KP").unwrap();
        assert_eq!((kp.min, kp.max), (0.0, 8.0));
        assert_eq!(kp.step, 0.02);
        assert_eq!(kp.out_of_range, OutOfRange::Block);
        assert_eq!(kp.access, Access::R);
        assert!(kp.persistence == Persistence::Ram);
        merged.table.validate().unwrap();

        for field in ["range", "step", "outOfRange", "access"] {
            assert!(
                merged.decisions.iter().any(|d| d.param_id == "POS_KP" && d.field == field),
                "missing decision for {field}: {:?}",
                merged.decisions
            );
        }
        assert!(merged.decisions.iter().all(|d| d.sources == vec!["car", "gyro"]));
    }

    #[test]
    fn overlay_keeps_params_that_only_one_layer_defines() {
        let base = ModelTable::from_json_str(SAMPLE).unwrap();
        let base_len = base.params.len();
        let other = layer("extra", &base, |t| {
            t.params.retain(|p| p.id == "POS_KP");
            let mut p = t.params[0].clone();
            p.id = "EXTRA_ONLY".into();
            p.display_name = "extra".into();
            t.params.push(p);
        });
        let merged = overlay(&[("car".to_string(), base), other]).unwrap();
        let ids: Vec<&str> = merged.table.params.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids.len(), base_len + 1);
        assert_eq!(ids[0], "POS_KP");
        assert!(ids.contains(&"GYRO_BIAS_X"));
        assert_eq!(ids.last(), Some(&"EXTRA_ONLY"));
    }

    #[test]
    fn overlay_rejects_empty_intersection_and_type_conflicts() {
        let base = ModelTable::from_json_str(SAMPLE).unwrap();
        let disjoint = layer("b", &base, |t| {
            let p = t.params.iter_mut().find(|p| p.id == "POS_KP").unwrap();
            p.min = 20.0;
            p.max = 30.0;
            p.default = 20.0;
        });
        let issues = overlay(&[("a".to_string(), base.clone()), disjoint]).unwrap_err();
        assert!(issues.iter().any(|i| i.message.contains("范围为空")), "{issues:?}");

        let wrong_type = layer("c", &base, |t| {
            t.params.iter_mut().find(|p| p.id == "POS_KP").unwrap().dtype = DType::Int32;
        });
        let issues = overlay(&[("a".to_string(), base.clone()), wrong_type]).unwrap_err();
        assert!(issues.iter().any(|i| i.message.contains("数据类型冲突")), "{issues:?}");

        let other_model = layer("d", &base, |t| t.model = "HC-04".into());
        let issues = overlay(&[("a".to_string(), base), other_model]).unwrap_err();
        assert!(issues.iter().any(|i| i.message.contains("型号")), "{issues:?}");
    }

    #[test]
    fn load_overlay_reads_plain_files_in_stacked_order() {
        let dir = tempfile::tempdir().unwrap();
        let base = ModelTable::from_json_str(SAMPLE).unwrap();
        let mut second = base.clone();
        second.business_type = "gyro".into();
        second.params = vec![base.params[0].clone()];
        second.params[0].max = 6.0;
        std::fs::write(dir.path().join("car.json"), serde_json::to_vec(&base).unwrap()).unwrap();
        std::fs::write(dir.path().join("gyro.json"), serde_json::to_vec(&second).unwrap()).unwrap();
        // Parameter tables must be sealed before loading (R14).
        store::seal_file(&dir.path().join("car.json")).unwrap();
        store::seal_file(&dir.path().join("gyro.json")).unwrap();

        let merged = load_overlay(dir.path(), &["car".to_string(), "gyro".to_string()]).unwrap();
        assert_eq!(merged.table.business_type, "car+gyro");
        assert_eq!(merged.table.params.iter().find(|p| p.id == "POS_KP").unwrap().max, 6.0);
        assert_eq!(merged.table.params.len(), 33);

        // Missing business type is a load error.
        let err = load_overlay(dir.path(), &["nope".to_string()]).unwrap_err();
        assert!(matches!(err, OverlayError::Load(_)));
        assert!(load_overlay(dir.path(), &[]).is_err());
    }
}