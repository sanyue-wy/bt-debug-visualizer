//! OI-11: editing a parameter range requires re-sealing; an unsealed/tampered file refuses to
//! load. Also checks the sealed display tables (`config/reason`, `config/telemetry`).

use bt_debugd::configmap::Maps;
use pdef::ModelTable;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn sample(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.sample").join(rel)
}

#[test]
fn pdef_edit_requires_reseal_and_the_new_range_is_used() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("car_primary.json");
    std::fs::copy(sample("pdef/HC-05/car_primary.json"), &file).unwrap();

    let before = ModelTable::load(&file).unwrap();
    let old_max = before.params.iter().find(|p| p.id == "POS_KP").unwrap().max;

    // Hand edit: raise POS_KP's max by 10.
    let mut doc: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let params = doc["payload"]["params"].as_array_mut().unwrap();
    let pos_kp = params.iter_mut().find(|p| p["id"] == json!("POS_KP")).unwrap();
    pos_kp["max"] = json!(old_max + 10.0);
    std::fs::write(&file, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();

    // Unsealed (stale crc32) → refuse to start, no silent use of edited ranges.
    let err = ModelTable::load(&file).unwrap_err();
    assert!(
        err.to_string().contains("未封存或已损坏"),
        "expected a seal error, got {err}"
    );

    // `bt-debugd seal` equivalent, then the edited range loads and reaches the UI table.
    store::seal_file(&file).unwrap();
    let after = ModelTable::load(&file).unwrap();
    let new_max = after.params.iter().find(|p| p.id == "POS_KP").unwrap().max;
    assert_eq!(new_max, old_max + 10.0);
}

#[test]
fn reason_and_telemetry_tables_load_from_sealed_config() {
    let dir = sample("");
    let maps = Maps::load(&dir, "HC-05");
    // Reason codes are display data; unknown codes degrade to `原因码 0xNN` (never an error).
    assert_eq!(maps.reasons.label(4), "电机过流 / 堵转");
    assert_eq!(maps.reasons.label(0x00), "无 / 正常切换");
    assert_eq!(maps.reasons.label(0x99), "原因码 0x99");
    // Channel names/units and stable chart ids.
    assert_eq!(maps.telemetry.sample_id(1, 0), "ch01.f0");
    assert_eq!(maps.telemetry.sample_id(2, 2), "ch02.f2");
    assert_eq!(maps.telemetry.sample_id(1, 7), "ch01.f7", "more values than the table");
    assert_eq!(maps.telemetry.sample_id(9, 1), "ch0x09.f1", "unknown channel");
    assert_eq!(maps.telemetry.error_id(1), "ch01.err");
    assert_eq!(maps.telemetry.sample_name("ch01.f1"), "实际位置");
    assert_eq!(maps.telemetry.sample_name("ch03.f2"), "航向");
}

#[test]
fn tampered_display_table_falls_back_to_generic_names() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("telemetry")).unwrap();
    let file = dir.path().join("telemetry").join("HC-05.json");
    let mut doc: Value =
        serde_json::from_str(&std::fs::read_to_string(sample("telemetry/HC-05.json")).unwrap()).unwrap();
    doc["_header"]["crc32"] = json!(0);
    std::fs::write(&file, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();

    let maps = Maps::load(dir.path(), "HC-05");
    // Not fatal: the UI uses the documented generic ids. Startup must still succeed.
    assert_eq!(maps.telemetry.sample_id(1, 0), "ch01.f0");
    assert_eq!(maps.telemetry.error_id(1), "ch01.err");
}
