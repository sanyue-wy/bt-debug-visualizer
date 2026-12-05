//! Metadata-only regressions for the 2026-12-04 Example_Car contract (no hardware).
use pdef::{Access, DType, ModelTable, Persistence};
use std::path::{Path, PathBuf};

fn sample(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.sample").join(rel)
}

#[test]
fn board_readiness_diagnostics_are_sealed_readonly_bits_with_conservative_defaults() {
    let primary = sample("pdef/BT24/car_primary.json");
    let backup = sample("pdef/BT24/car_backup.json");
    assert_eq!(std::fs::read(&primary).unwrap(), std::fs::read(&backup).unwrap());
    let table = ModelTable::load(&primary).unwrap();
    assert_eq!(table.params.len(), 32);
    for id in ["BD_READY", "PID_PENDING"] {
        let p = table.params.iter().find(|p| p.id == id).unwrap();
        assert_eq!(p.access, Access::R);
        assert_eq!(p.dtype, DType::Uint8);
        assert_eq!(p.persistence, Persistence::Readonly);
        assert_eq!((p.min, p.max, p.step, p.default), (0.0, 1.0, 1.0, 0.0));
    }
    // RAM SET/GET is deliberately not relaxed to hide board quantization or false application.
    for id in ["CHASSIS_SPD_KP", "CHASSIS_SPD_KI", "CHASSIS_SPD_KD"] {
        let p = table.params.iter().find(|p| p.id == id).unwrap();
        assert_eq!((p.min, p.max, p.step), (0.0, 1000.0, 0.01));
    }
    let wheel = table.params.iter().find(|p| p.id == "WHEEL_DIA_MM").unwrap();
    assert_eq!((wheel.min, wheel.max, wheel.step), (1.0, 200.0, 0.1));
}

#[test]
fn bt24_reason_labels_distinguish_soft_timeout_and_latched_no_feedback() {
    let maps = bt_debugd::configmap::Maps::load(&sample(""), "BT24");
    assert!(maps.reasons.label(0x09).contains("不锁存"));
    assert!(maps.reasons.label(0x10).contains("800 ms"));
    assert!(maps.reasons.label(0x10).contains("故障锁存"));
    assert!(maps.reasons.label(0x07).contains("1500 ms"));
    assert!(maps.reasons.label(0x08).contains("非硬件急停"));
}
