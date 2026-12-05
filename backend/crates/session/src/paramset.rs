//! Local parameter-set model (T6, AC-11/AC-12/AC-17/AC-40).
//!
//! A parameter set is stored per device under
//! `params/<model>/<business>/<name_UID>/<...>_primary.json` (double slot, `_header` + payload).
//! This module only defines the payload and the frozen version rules (appendix A §8):
//!
//! 1. devices without a local set are created from table defaults, version 1;
//! 2. a full-group download that succeeds **and reads back identically** bumps the version;
//! 3. partial application / single-parameter writes never bump; they append a change record;
//! 4. importing an old set uses `max(existing versions) + 1` after a successful download;
//! 5. a device whose set version differs from the local one refuses whole-group downloads
//!    until the readback diff is resolved (AC-12).

use pdef::{DType, ModelTable, ParamMeta, Persistence};
use protocol::ValueType;
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// Bound the recent change history copied into each parameter-set snapshot.
pub const CHANGE_LOG_CAP: usize = 2_000;

/// One stored parameter value. The wire type is kept next to the number so a value can be
/// re-encoded exactly as the table declares (`Value::from_f64_for_type`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredValue {
    pub value: f64,
    /// `protocol::ValueType` byte (1–7).
    pub wire_type: u8,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeResult {
    /// Device accepted and readback matched, or a pulse was acknowledged (not completed).
    Applied,
    /// Device accepted but readback differed (kept device value, flagged).
    ReadbackMismatch,
    /// Device rejected with a result code.
    Rejected,
    /// No response within the retry budget. A pulse may have executed; never replay it.
    Timeout,
    /// Not sent: validation refused it (2xxx).
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeEntry {
    pub at_ms: u64,
    pub param_id: String,
    pub old_value: Option<f64>,
    pub new_value: f64,
    pub result: ChangeResult,
    /// Six-layer error code or L2 result code mapped to one, when applicable.
    pub code: Option<u16>,
    /// Present for batch downloads ("group:位置环").
    pub batch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParamSet {
    pub name: String,
    /// 24 hex chars, uppercase (12-byte MCU UID big-endian as reported).
    pub uid: String,
    pub model: String,
    pub business: Vec<String>,
    pub pset_version: u32,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    // Old archives/tables described pulses as ordinary rw RAM values. Filter at both
    // boundaries, even if callers populated this public map directly or the table changed.
    #[serde(serialize_with = "serialize_values", deserialize_with = "deserialize_values")]
    pub values: BTreeMap<String, StoredValue>,
    #[serde(default, deserialize_with = "deserialize_change_log")]
    pub change_log: Vec<ChangeEntry>,
}

/// Known SET pulses, not reusable parameter values. Keep old user tables compatible without
/// action metadata; only these confirmed protocol IDs are special, regardless of persistence.
pub fn is_trigger_param(id: &str) -> bool {
    matches!(id, validate::ESTOP_RESET_PARAM | "LIFT_ZERO")
}

fn serialize_values<S>(values: &BTreeMap<String, StoredValue>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    values.iter().filter(|(id, _)| !is_trigger_param(id)).collect::<BTreeMap<_, _>>().serialize(serializer)
}

fn deserialize_values<'de, D>(deserializer: D) -> Result<BTreeMap<String, StoredValue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut values = BTreeMap::<String, StoredValue>::deserialize(deserializer)?;
    values.retain(|id, _| !is_trigger_param(id));
    Ok(values)
}

fn deserialize_change_log<'de, D>(deserializer: D) -> Result<Vec<ChangeEntry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ChangeLogVisitor;

    impl<'de> Visitor<'de> for ChangeLogVisitor {
        type Value = Vec<ChangeEntry>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an array of parameter changes")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let capacity = sequence.size_hint().unwrap_or(0).min(CHANGE_LOG_CAP);
            let mut recent = VecDeque::with_capacity(capacity);
            while let Some(entry) = sequence.next_element::<ChangeEntry>()? {
                if recent.len() == CHANGE_LOG_CAP {
                    recent.pop_front();
                }
                recent.push_back(entry);
            }
            Ok(recent.into_iter().collect())
        }
    }

    deserializer.deserialize_seq(ChangeLogVisitor)
}

/// Wire type for a table dtype. `float64`, `string` and `bool` have no dedicated L2 type;
/// bools travel as uint8 0/1, enums as uint8. `None` means the parameter cannot be sent.
pub fn wire_type_for(dtype: DType) -> Option<ValueType> {
    match dtype {
        DType::Float32 => Some(ValueType::Float32),
        DType::Int32 => Some(ValueType::Int32),
        DType::Uint8 | DType::Bool | DType::Enum => Some(ValueType::Uint8),
        DType::Uint16 => Some(ValueType::Uint16),
        DType::Float64 | DType::String => None,
    }
}

impl ParamSet {
    pub fn from_defaults(
        table: &ModelTable,
        name: impl Into<String>,
        uid: impl Into<String>,
        business: Vec<String>,
        now_ms: u64,
    ) -> Self {
        let mut values = BTreeMap::new();
        for p in &table.params {
            if is_trigger_param(&p.id) {
                continue;
            }
            let Some(wire) = wire_type_for(p.dtype) else { continue };
            values.insert(
                p.id.clone(),
                StoredValue { value: p.default, wire_type: wire.byte(), updated_at_ms: now_ms },
            );
        }
        Self {
            name: name.into(),
            uid: uid.into(),
            model: table.model.clone(),
            business,
            pset_version: 1,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            values,
            change_log: Vec::new(),
        }
    }

    pub fn value(&self, id: &str) -> Option<f64> {
        if is_trigger_param(id) {
            return None;
        }
        self.values.get(id).map(|v| v.value)
    }

    /// Store a reusable value; triggers only remove stale retained values. Returns the old one.
    pub fn set_value(&mut self, meta: &ParamMeta, value: f64, now_ms: u64) -> Option<f64> {
        if is_trigger_param(&meta.id) {
            return self.values.remove(&meta.id).map(|v| v.value);
        }
        let wire = wire_type_for(meta.dtype).map(|w| w.byte()).unwrap_or(0);
        let old = self.values.get(&meta.id).map(|v| v.value);
        self.values
            .insert(meta.id.clone(), StoredValue { value, wire_type: wire, updated_at_ms: now_ms });
        self.updated_at_ms = now_ms;
        old
    }

    pub fn record(&mut self, entry: ChangeEntry) {
        self.updated_at_ms = self.updated_at_ms.max(entry.at_ms);
        self.change_log.push(entry);
        if self.change_log.len() > CHANGE_LOG_CAP {
            let excess = self.change_log.len() - CHANGE_LOG_CAP;
            self.change_log.drain(..excess);
        }
    }

    /// Trim older snapshots loaded from disk or imported from a legacy archive.
    pub fn trim_change_log(&mut self) {
        if self.change_log.len() > CHANGE_LOG_CAP {
            let excess = self.change_log.len() - CHANGE_LOG_CAP;
            self.change_log = self.change_log.split_off(excess);
        }
    }

    /// Rule 2/3: bump only when the whole group succeeded and readback matched.
    pub fn commit_group(&mut self, all_applied: bool, now_ms: u64) -> u32 {
        if all_applied {
            self.pset_version = self.pset_version.saturating_add(1);
            self.updated_at_ms = now_ms;
        }
        self.pset_version
    }

    /// Rule 4/5: the version to use for a newly imported set once downloaded.
    pub fn next_version(versions: impl IntoIterator<Item = u32>) -> u32 {
        versions.into_iter().max().unwrap_or(0).saturating_add(1)
    }

    /// Rule 6: whole-group download requires equal versions (0 = create a new set).
    pub fn may_download_group(&self, device_version: u32) -> bool {
        device_version == 0 || device_version == self.pset_version
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffKind {
    Same,
    Changed,
    OnlyLocal,
    OnlyDevice,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffEntry {
    pub param_id: String,
    pub kind: DiffKind,
    pub local: Option<f64>,
    pub device: Option<f64>,
}

/// Readback diff (AC-12). Order follows the table; device-only parameters are appended.
pub fn diff(
    table: &ModelTable,
    local: &BTreeMap<String, StoredValue>,
    device: &BTreeMap<String, f64>,
) -> Vec<DiffEntry> {
    let mut out = Vec::new();
    for p in &table.params {
        if is_trigger_param(&p.id) {
            continue;
        }
        match (local.get(&p.id).map(|v| v.value), device.get(&p.id).copied()) {
            (Some(l), Some(d)) => {
                // Compare at the wire resolution so float32 rounding does not look like a diff.
                let same = match wire_type_for(p.dtype) {
                    Some(ValueType::Float32) => (l as f32) == (d as f32),
                    _ => l == d,
                };
                out.push(DiffEntry {
                    param_id: p.id.clone(),
                    kind: if same { DiffKind::Same } else { DiffKind::Changed },
                    local: Some(l),
                    device: Some(d),
                });
            }
            (Some(l), None) => out.push(DiffEntry {
                param_id: p.id.clone(),
                kind: DiffKind::OnlyLocal,
                local: Some(l),
                device: None,
            }),
            (None, Some(d)) => out.push(DiffEntry {
                param_id: p.id.clone(),
                kind: DiffKind::OnlyDevice,
                local: None,
                device: Some(d),
            }),
            (None, None) => {}
        }
    }
    // Parameters the device reports but the table does not know (newer firmware).
    let known: std::collections::HashSet<&str> = table.params.iter().map(|p| p.id.as_str()).collect();
    for (id, value) in device {
        if !is_trigger_param(id) && !known.contains(id.as_str()) && !local.contains_key(id) {
            out.push(DiffEntry {
                param_id: id.clone(),
                kind: DiffKind::OnlyDevice,
                local: None,
                device: Some(*value),
            });
        }
    }
    out
}

/// Parameters that may be written to Flash (persistable, writable).
pub fn flash_writable(table: &ModelTable) -> Vec<&ParamMeta> {
    table
        .params
        .iter()
        .filter(|p| p.persistence == Persistence::Persistable && p.access == pdef::Access::Rw)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdef::ModelTable;

    fn table() -> ModelTable {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../config.sample/pdef/HC-05/car_primary.json");
        let text = std::fs::read_to_string(&path).expect("sample table");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        serde_json::from_value(v["payload"].clone()).expect("payload")
    }

    fn change(at_ms: u64) -> ChangeEntry {
        ChangeEntry {
            at_ms,
            param_id: "POS_KP".into(),
            old_value: None,
            new_value: at_ms as f64,
            result: ChangeResult::Applied,
            code: None,
            batch: None,
        }
    }

    #[test]
    fn recording_keeps_the_latest_changes_in_order() {
        let mut set = ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0);
        for at_ms in 0..(CHANGE_LOG_CAP + 7) as u64 {
            set.record(change(at_ms));
        }
        assert_eq!(set.change_log.len(), CHANGE_LOG_CAP);
        assert_eq!(set.change_log.first().unwrap().at_ms, 7);
        assert_eq!(set.change_log.last().unwrap().at_ms, (CHANGE_LOG_CAP + 6) as u64);
        assert_eq!(set.updated_at_ms, (CHANGE_LOG_CAP + 6) as u64);
    }

    #[test]
    fn trimming_legacy_history_releases_its_large_allocation() {
        let mut set = ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0);
        set.change_log = (0..(CHANGE_LOG_CAP * 4) as u64).map(change).collect();
        let old_capacity = set.change_log.capacity();
        set.trim_change_log();
        assert_eq!(set.change_log.len(), CHANGE_LOG_CAP);
        assert_eq!(set.change_log.first().unwrap().at_ms, (CHANGE_LOG_CAP * 3) as u64);
        assert_eq!(set.change_log.last().unwrap().at_ms, (CHANGE_LOG_CAP * 4 - 1) as u64);
        assert!(set.change_log.capacity() < old_capacity);
        assert!(set.change_log.capacity() <= CHANGE_LOG_CAP * 2);
    }

    #[test]
    fn loading_legacy_history_keeps_a_bounded_recent_array() {
        let mut set = ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0);
        set.change_log = (0..(CHANGE_LOG_CAP * 4) as u64).map(change).collect();
        let legacy_json = serde_json::to_string(&set).unwrap();
        let loaded: ParamSet = serde_json::from_str(&legacy_json).unwrap();
        assert_eq!(loaded.change_log.len(), CHANGE_LOG_CAP);
        assert_eq!(loaded.change_log.first().unwrap().at_ms, (CHANGE_LOG_CAP * 3) as u64);
        assert_eq!(loaded.change_log.last().unwrap().at_ms, (CHANGE_LOG_CAP * 4 - 1) as u64);
        assert!(loaded.change_log.capacity() <= CHANGE_LOG_CAP * 2);

        let saved = serde_json::to_value(&loaded).unwrap();
        assert_eq!(saved["changeLog"].as_array().unwrap().len(), CHANGE_LOG_CAP);
        assert!(saved.get("change_log").is_none());
    }

    #[test]
    fn loading_a_set_without_history_defaults_to_an_empty_log() {
        let set = ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0);
        let mut json = serde_json::to_value(set).unwrap();
        json.as_object_mut().unwrap().remove("changeLog");
        let loaded: ParamSet = serde_json::from_value(json).unwrap();
        assert!(loaded.change_log.is_empty());
    }

    #[test]
    fn defaults_follow_the_sample_table() {
        let set = ParamSet::from_defaults(&table(), "小车1", "1A2B3C4D5E6F708192A3B4C5", vec!["car".into()], 0);
        assert_eq!(set.pset_version, 1);
        assert_eq!(set.values.len(), table().params.len());
        assert_eq!(set.value("POS_KP"), Some(2.4));
        assert_eq!(set.values["GYRO_FILT"].wire_type, ValueType::Uint8.byte());
        assert_eq!(set.values["ENC_CPR"].wire_type, ValueType::Uint16.byte());
    }

    #[test]
    fn trigger_defaults_and_readbacks_are_never_reusable_values() {
        let mut t = table();
        for id in ["ESTOP_RESET", "LIFT_ZERO"] {
            let mut p = t.params[0].clone();
            p.id = id.into();
            p.default = 1.0; // An old user table may even have an activated default.
            p.dtype = DType::Uint8;
            p.persistence = Persistence::Ram;
            t.params.push(p);
        }
        let mut set = ParamSet::from_defaults(&t, "x", "uid", vec!["car".into()], 0);
        for p in &t.params[t.params.len() - 2..] {
            assert!(!set.values.contains_key(&p.id));
            // Old in-memory state must also be cleaned by an update.
            set.values.insert(p.id.clone(), StoredValue {
                value: 1.0, wire_type: ValueType::Uint8.byte(), updated_at_ms: 0,
            });
            set.set_value(p, 1.0, 1);
            assert!(!set.values.contains_key(&p.id));
            set.set_value(p, 0.0, 2);
            assert!(!set.values.contains_key(&p.id));
        }
    }

    #[test]
    fn legacy_trigger_values_are_filtered_on_import_and_export_but_audit_survives() {
        let mut set = ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0);
        for id in ["ESTOP_RESET", "LIFT_ZERO"] {
            set.values.insert(id.into(), StoredValue {
                value: 1.0, wire_type: ValueType::Uint8.byte(), updated_at_ms: 0,
            });
            set.record(ChangeEntry {
                at_ms: 1, param_id: id.into(), old_value: None, new_value: 1.0,
                result: ChangeResult::Applied, code: None, batch: None,
            });
        }
        let mut json = serde_json::to_value(&set).unwrap();
        for id in ["ESTOP_RESET", "LIFT_ZERO"] {
            assert!(json["values"].get(id).is_none(), "activated commands must never be exported");
            // Re-create an archive written by an older host, including a removed-table ID.
            json["values"][id] = serde_json::to_value(StoredValue {
                value: 1.0, wire_type: ValueType::Uint8.byte(), updated_at_ms: 0,
            }).unwrap();
        }
        let imported: ParamSet = serde_json::from_value(json).unwrap();
        for id in ["ESTOP_RESET", "LIFT_ZERO"] {
            assert!(!imported.values.contains_key(id), "old archives must be sanitized");
        }
        assert_eq!(imported.values["POS_KP"], set.values["POS_KP"]);
        assert_eq!(imported.change_log, set.change_log, "audit records are not reusable commands");
    }

    #[test]
    fn diff_ignores_legacy_triggers_even_when_the_table_no_longer_contains_them() {
        let mut t = table();
        let mut local = BTreeMap::new();
        let mut device = BTreeMap::new();
        for id in ["ESTOP_RESET", "LIFT_ZERO"] {
            local.insert(id.into(), StoredValue {
                value: 1.0, wire_type: ValueType::Uint8.byte(), updated_at_ms: 0,
            });
            device.insert(id.into(), 0.0);
        }
        assert!(diff(&t, &local, &device).is_empty(), "removed triggers must not block reconcile");
        // Exercise the newer-firmware unknown-device branch, without a matching local value.
        assert!(diff(&t, &BTreeMap::new(), &device).is_empty());
        for id in ["ESTOP_RESET", "LIFT_ZERO"] {
            let mut p = t.params[0].clone();
            p.id = id.into();
            p.persistence = Persistence::Ram;
            t.params.push(p);
        }
        assert!(diff(&t, &local, &device).is_empty(), "known triggers must not become changes");
        local.insert("POS_KP".into(), StoredValue {
            value: 3.0, wire_type: ValueType::Float32.byte(), updated_at_ms: 0,
        });
        device.insert("POS_KP".into(), 2.0);
        let d = diff(&t, &local, &device);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].param_id, "POS_KP");
    }

    #[test]
    fn version_bumps_only_for_a_fully_applied_group() {
        let mut set = ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0);
        assert_eq!(set.commit_group(false, 10), 1);
        assert_eq!(set.commit_group(true, 20), 2);
    }

    #[test]
    fn next_version_is_max_plus_one() {
        assert_eq!(ParamSet::next_version([]), 1);
        assert_eq!(ParamSet::next_version([1u32, 7, 3]), 8);
    }

    #[test]
    fn group_download_requires_matching_versions() {
        let mut set = ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0);
        assert!(set.may_download_group(0), "0 means the device has no set yet");
        assert!(set.may_download_group(1));
        assert!(!set.may_download_group(2));
        set.commit_group(true, 1);
        assert!(set.may_download_group(2));
        assert!(!set.may_download_group(1));
    }

    #[test]
    fn diff_reports_changed_and_new_parameters() {
        let table = table();
        let set = ParamSet::from_defaults(&table, "x", "uid", vec!["car".into()], 0);
        let mut device = BTreeMap::new();
        for p in &table.params {
            device.insert(p.id.clone(), p.default);
        }
        device.insert("POS_KP".into(), 3.5);
        device.remove("POS_KD");
        device.insert("FUTURE_PARAM".into(), 1.0);
        let d = diff(&table, &set.values, &device);
        let kp = d.iter().find(|e| e.param_id == "POS_KP").unwrap();
        assert_eq!(kp.kind, DiffKind::Changed);
        assert_eq!((kp.local, kp.device), (Some(2.4), Some(3.5)));
        let kd = d.iter().find(|e| e.param_id == "POS_KD").unwrap();
        assert_eq!(kd.kind, DiffKind::OnlyLocal);
        let future = d.iter().find(|e| e.param_id == "FUTURE_PARAM").unwrap();
        assert_eq!(future.kind, DiffKind::OnlyDevice);
        assert_eq!(d.iter().filter(|e| e.kind == DiffKind::Same).count(), table.params.len() - 2);
    }

    #[test]
    fn float32_rounding_does_not_look_like_a_diff() {
        let table = table();
        let mut set = ParamSet::from_defaults(&table, "x", "uid", vec!["car".into()], 0);
        // 2.4 as stored by a device is the float32 value, not the f64 literal.
        set.values.get_mut("POS_KP").unwrap().value = 2.4f32 as f64;
        let mut device = BTreeMap::new();
        device.insert("POS_KP".to_string(), 2.4f64);
        let d = diff(&table, &set.values, &device);
        assert_eq!(d.iter().find(|e| e.param_id == "POS_KP").unwrap().kind, DiffKind::Same);
    }

    #[test]
    fn flash_writable_lists_persistable_rows() {
        let t = table();
        let ids: Vec<&str> = flash_writable(&t).iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"GYRO_BIAS_X"));
        assert!(ids.contains(&"ENC_CPR"));
        assert!(!ids.contains(&"POS_KP"), "RAM parameters must not be saved to Flash");
    }
}
