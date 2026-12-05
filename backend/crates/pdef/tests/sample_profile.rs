//! The shipped Example_Car profile must stay loadable and carry the v1.3 0x13 channel.

use std::path::PathBuf;

use pdef::ActiveProfile;

fn sample_profile() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../config.sample/profiles/example_car_warman39.json")
}

#[test]
fn sample_profile_loads_with_four_wheel_channel() {
    let profile = ActiveProfile::load(sample_profile()).expect("shipped sample profile must load");
    assert_eq!(profile.device_model, "example_car_warman39");

    let ch = profile.telemetry_channel(0x13).expect("0x13 wheel channel missing");
    assert_eq!(ch.fields.len(), 8, "four totals + four speeds");
    for (i, field) in ch.fields.iter().enumerate() {
        if i % 2 == 0 {
            assert_eq!(field.kind, pdef::TelemetryFieldKind::Counter);
            assert_eq!(field.wrap_mod, Some(1 << 24));
        } else {
            assert_eq!(field.kind, pdef::TelemetryFieldKind::Measured);
        }
    }
}
