//! `ESTOP_RESET` must be writable while the device is latched in `FAULT` (reason 0x10..0x12),
//! otherwise the explicit reset interaction cannot clear a fault. Every other write keeps the
//! pre-existing "not in fault" envelope.

use gate::{Gate, StateName, ValueMap, WriteContext};
use pdef::{Access, ModelTable};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn sample_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.sample")
}

#[test]
fn estop_reset_is_writable_in_fault_but_other_params_are_not() {
    let table = ModelTable::load(&sample_dir().join("pdef/BT24/car_primary.json")).unwrap();
    let gate = Gate::load(&sample_dir(), "BT24", None).unwrap();
    gate.validate(&table).unwrap();

    let values: ValueMap = HashMap::new();
    let ctx = |id: &str, state: StateName| WriteContext {
        param: table.params.iter().find(|p| p.id == id).unwrap(),
        value: 1.0,
        current: None,
        state,
        values: &values,
    };

    assert!(gate.check_write(&ctx("ESTOP_RESET", StateName::Fault)).is_ok(), "reset must clear a fault latch");
    assert!(gate.check_write(&ctx("ESTOP_RESET", StateName::Idle)).is_ok(), "reset must clear an idle estop latch");

    // Every other writable parameter stays closed in `fault`, including the ones that had no
    // model rule before this change and are now covered by the group baselines.
    for param in table.params.iter().filter(|p| p.access == Access::Rw) {
        let result = gate.check_write(&WriteContext {
            param,
            value: param.default,
            current: None,
            state: StateName::Fault,
            values: &values,
        });
        if param.id == "ESTOP_RESET" {
            assert!(result.is_ok(), "ESTOP_RESET must be writable in fault");
        } else {
            assert!(result.is_err(), "{} must stay unwritable in fault", param.id);
        }
    }
}
