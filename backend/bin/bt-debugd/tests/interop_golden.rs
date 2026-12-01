//! Interop goldens (task §2.1): every byte string below was produced by the firmware reference
//! (`firmware/src/btdbg.c`) or the phase-1 fixtures. **Do not hand-edit these expectations** —
//! a mismatch means the host encoder/decoder drifted from the firmware.
//!
//! `raw` = L2 frame bytes without CRC; `wire` = COBS(payload‖CRC16) + 0x00.

use framing::Deframer;
use protocol::{
    encode_chassis_move, encode_chassis_move_response, encode_estop, encode_heartbeat,
    encode_list_request, encode_list_response, encode_motor_ctrl, encode_motor_ctrl_response,
    encode_ping_response, encode_servo_ctrl, encode_servo_ctrl_response, encode_state_report,
    parse_chassis_move, parse_chassis_move_response, parse_estop_response, parse_heartbeat,
    parse_list_request, parse_list_response, parse_motor_ctrl, parse_motor_ctrl_response,
    parse_ping_response, parse_servo_ctrl, parse_servo_ctrl_response, parse_set_response,
    parse_state_report, ChassisMove, ChassisMoveAck, Heartbeat, HelloCaps, HelloInfo,
    HelloTailWarning, ListItem, MotorCtrl, MotorCtrlAck, ParamId, ResultCode, ServoCtrl,
    ServoCtrlAck, StateReport, Telemetry, Value, CMD_CHASSIS_MOVE, CMD_ESTOP, CMD_HEARTBEAT,
    CMD_LIST, CMD_MOTOR_CTRL, CMD_PING, CMD_SERVO_CTRL, CMD_SET, CMD_STATE, CMD_TELEMETRY,
    CAP_CHASSIS_DIFF, CAP_ESTOP, CAP_LIFT_AXIS, CAP_MOTOR_CTRL, CAP_SERVO_CTRL, DEVICE_STATE_FAULT,
    DEVICE_STATE_IDLE, REASON_HOST_ESTOP, REASON_LIFT_SOFT_LIMIT, REASON_LIFT_STALL,
    REASON_LINK_WATCHDOG, REASON_LOCAL_ESTOP, REASON_NO_ENCODER_FB, TELEM_CH_DIAG,
    TELEM_CH_DIAG_VALUES, TELEM_CH_MOTOR, TELEM_CH_MOTOR_VALUES, TELEM_CH_SERVO,
    TELEM_CH_SERVO_VALUES,
};

fn bytes(hex: &str) -> Vec<u8> {
    hex.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).expect("hex byte"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Assert one frame: L2 bytes, COBS wire bytes and a deframer roundtrip.
fn frame(raw: &[u8], wire: &[u8]) {
    assert_eq!(hex(&framing::encode(raw).expect("encode")), hex(wire), "wire mismatch");
    let mut d = Deframer::new();
    let got = d.push(wire);
    assert_eq!(got.len(), 1, "one frame expected");
    assert_eq!(hex(got[0].as_ref().expect("deframe")), hex(raw), "raw mismatch");
}

fn list_item(total: u16, index: u16, id: &str, value: Value) -> ListItem {
    ListItem { total, index, id: ParamId::new(id).unwrap(), value }
}

#[test]
fn list_one_item_per_request_golden() {
    // index=0 seq=4
    let req = list_request_wire(0, 4);
    assert_eq!(hex(&req), "0312040103aecf00");
    // raw request is `12 04 00 00`

    let item = list_item(3, 0, "POS_KP", Value::Float32(2.4));
    let payload = encode_list_response(&item).unwrap();
    let resp = protocol::Frame::response(CMD_LIST, 4, ResultCode::Accepted, payload).unwrap();
    frame(
        &resp.encode(),
        &bytes("03 92 04 01 02 03 01 0F 06 50 4F 53 5F 4B 50 07 40 19 99 9A 11 BD 00"),
    );

    // index=2 seq=5
    assert_eq!(hex(&list_request_wire(2, 5)), "0312050402b9bd00");
    let item = list_item(3, 2, "GYRO_FILT", Value::Uint8(1));
    let payload = encode_list_response(&item).unwrap();
    let resp = protocol::Frame::response(CMD_LIST, 5, ResultCode::Accepted, payload).unwrap();
    frame(
        &resp.encode(),
        &bytes(
            "03 92 05 01 02 03 0D 02 09 47 59 52 4F 5F 46 49 4C 54 04 01 01 04 01 38 E0 00",
        ),
    );

    // index=3 (≥ total) seq=6 → result 0x02 with no fields
    assert_eq!(hex(&list_request_wire(3, 6)), "0312060403f0cc00");
    let resp = protocol::Frame::response(CMD_LIST, 6, ResultCode::UnsupportedParam, vec![]).unwrap();
    frame(&resp.encode(), &bytes("06 92 06 02 50 21 00"));
}

fn list_request_wire(index: u16, seq: u8) -> Vec<u8> {
    let payload = encode_list_request(index);
    let frame = protocol::Frame::request(CMD_LIST, seq, payload).unwrap();
    framing::encode(&frame.encode()).unwrap()
}

#[test]
fn list_payload_roundtrips_and_index_rejects_out_of_range() {
    let item = list_item(3, 1, "POS_KI", Value::Float32(0.1));
    let payload = encode_list_response(&item).unwrap();
    assert_eq!(parse_list_response(&payload).unwrap(), item);
    assert_eq!(parse_list_request(&encode_list_request(7)).unwrap(), 7);
    assert!(parse_list_request(&[0]).is_err());
    assert!(parse_list_response(&[0, 3, 0]).is_err());
}

#[test]
fn ping_state_and_heartbeat_golden() {
    // PING seq=3: request has no payload.
    let frame_req = protocol::Frame::request(CMD_PING, 3, vec![]).unwrap();
    frame(&frame_req.encode(), &bytes("05 02 03 4B 0E 00"));

    let resp = protocol::Frame::response(CMD_PING, 3, ResultCode::Accepted, encode_ping_response(1)).unwrap();
    frame(&resp.encode(), &bytes("03 82 03 04 01 FD E1 00"));
    assert_eq!(parse_ping_response(&resp.payload).unwrap(), 1);
    // Longer responses are accepted, extra bytes ignored (task §1.2 item 4).
    assert_eq!(parse_ping_response(&[1, 0xAA, 0xBB]).unwrap(), 1);
    assert!(parse_ping_response(&[]).is_err());

    // STATE: fault + reason 0x04 (motor over-current), device-initiated seq=0.
    let state = protocol::Frame::device(CMD_STATE, encode_state_report(StateReport { state: 6, reason: 4 }))
        .unwrap();
    frame(&state.encode(), &bytes("02 40 03 06 04 02 7E 00"));
    assert_eq!(parse_state_report(&state.payload).unwrap(), StateReport { state: 6, reason: 4 });
    assert!(parse_state_report(&[6]).is_err(), "reason byte is mandatory");

    // HEARTBEAT at t=2000 ms, idle.
    let hb = protocol::Frame::device(CMD_HEARTBEAT, encode_heartbeat(Heartbeat { state: 1 })).unwrap();
    frame(&hb.encode(), &bytes("02 42 04 01 AF 70 00"));
    assert_eq!(parse_heartbeat(&hb.payload).unwrap(), Heartbeat { state: 1 });
}

#[test]
fn telemetry_channel_golden() {
    // ch=1 ts=1234 (90, 88.5, 180, 175, 42)
    let t1 = Telemetry { ch: 1, ts_ms: 1234, values: vec![90.0, 88.5, 180.0, 175.0, 42.0] };
    let payload = t1.encode().unwrap();
    let dev = protocol::Frame::device(CMD_TELEMETRY, payload).unwrap();
    frame(
        &dev.encode(),
        &bytes(
            "02 41 02 01 01 06 04 D2 05 42 B4 01 03 42 B1 01 03 43 34 01 03 43 2F 01 03 42 28 01 03 16 C7 00",
        ),
    );
    assert_eq!(Telemetry::decode(&dev.payload).unwrap(), t1);

    // ch=2 ts=1234 (0.5, -0.25, 1.0)
    let t2 = Telemetry { ch: 2, ts_ms: 1234, values: vec![0.5, -0.25, 1.0] };
    let payload = t2.encode().unwrap();
    let dev = protocol::Frame::device(CMD_TELEMETRY, payload).unwrap();
    frame(
        &dev.encode(),
        &bytes("02 41 02 02 01 05 04 D2 03 3F 01 01 03 BE 80 01 03 3F 80 01 03 91 3D 00"),
    );
    assert_eq!(Telemetry::decode(&dev.payload).unwrap(), t2);

    // cnt must match the frame length exactly (task §1.4 rule 1).
    let mut bad = t2.encode().unwrap();
    bad.push(0);
    assert!(Telemetry::decode(&bad).is_err());
    let mut bad = t2.encode().unwrap();
    bad[5] = 2;
    assert!(Telemetry::decode(&bad).is_err());
    // Unknown channel decodes fine (the UI generates `ch0xNN.fK`).
    let unknown = Telemetry::decode(&[0x09, 0, 0, 0, 1, 1, 0, 0, 0, 0]).unwrap();
    assert_eq!(unknown.ch, 9);
}

#[test]
fn hello_and_set_fixtures_still_match() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures");

    let hello_resp = std::fs::read(root.join("golden_hello_resp.bin")).unwrap();
    let mut d = Deframer::new();
    let raw = d.push(&hello_resp).remove(0).unwrap();
    let info = HelloInfo::decode(&protocol::Frame::decode(&raw).unwrap()).unwrap();
    assert_eq!(info.proto_ver, 0x0100);
    assert_eq!(info.state, 1);
    assert_eq!(protocol::uid_hex(&info.uid), "1112131415161718191A1B1C");
    assert_eq!(info.fw_ver, 0x0001);
    assert_eq!(info.pset_ver, 7);
    assert_eq!(info.rate, 50);
    // Encoding the decoded info reproduces the fixture byte for byte.
    assert_eq!(hex(&framing::encode(&info.encode_frame(1).unwrap().encode()).unwrap()), hex(&hello_resp));

    let hello_req = std::fs::read(root.join("golden_hello_req.bin")).unwrap();
    let mut d = Deframer::new();
    let raw = d.push(&hello_req).remove(0).unwrap();
    assert_eq!(hex(&raw), "0101");

    let set = std::fs::read(root.join("golden_set.bin")).unwrap();
    let mut d = Deframer::new();
    let raw = d.push(&set).remove(0).unwrap();
    let frame = protocol::Frame::decode(&raw).unwrap();
    assert_eq!(frame.cmd, CMD_SET);
    let (id, value) = protocol::parse_set(&frame.payload).unwrap();
    assert_eq!(id.as_str(), "POS_KP");
    assert_eq!(value, Value::Float32(2.4));

    let set_resp = std::fs::read(root.join("golden_set_resp.bin")).unwrap();
    let mut d = Deframer::new();
    let raw = d.push(&set_resp).remove(0).unwrap();
    let frame = protocol::Frame::decode(&raw).unwrap();
    let (id, value) = parse_set_response(&frame).unwrap();
    assert_eq!(id.as_str(), "POS_KP");
    assert_eq!(value, Value::Float32(2.4));
}

// ---------------------------------------------------------------------------
// v1.3 (appendix A v1.3 §1..§4), firmware tag `btdbg-sdk-ready`.
//
// Every byte expectation below is *read from* `docs/v13_golden_frames.json` —
// the §1 precondition input produced by the firmware's own exporter. Nothing
// here is hand-typed, so a mismatch means one side drifted.
// ---------------------------------------------------------------------------

/// Frames the v1.3 appendix §6 requires the golden file to carry.
const V13_MINIMUM_SET: [&str; 20] = [
    "hello_resp_v13_example_car",
    "estop_req",
    "estop_resp",
    "motor_req",
    "motor_resp",
    "servo_req",
    "servo_resp",
    "chassis_req",
    "chassis_resp",
    "err_range_resp",
    "err_unknowncmd_resp",
    "state_idle_reason02",
    "state_idle_reason07",
    "state_idle_reason08",
    "state_fault_reason10",
    "state_fault_reason11",
    "state_fault_reason12",
    "telem_ch10_diag",
    "telem_ch11_motor1",
    "telem_ch12_servo",
];

fn golden_doc() -> serde_json::Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../docs/v13_golden_frames.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("v13_golden_frames.json parses")
}

fn from_hex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).expect("golden hex")).collect()
}

/// `(name, fields, l2 bytes, wire bytes)` for one golden frame.
fn golden(name: &str) -> (serde_json::Value, Vec<u8>, Vec<u8>) {
    let doc = golden_doc();
    let entry = doc["frames"]
        .as_array()
        .expect("frames array")
        .iter()
        .find(|f| f["name"] == name)
        .unwrap_or_else(|| panic!("golden frame {name} is missing"));
    (entry["fields"].clone(), from_hex(entry["l2_hex"].as_str().unwrap()), from_hex(entry["wire_hex"].as_str().unwrap()))
}

fn golden_l2(name: &str) -> Vec<u8> {
    golden(name).1
}

#[test]
fn v13_golden_file_is_wellformed_and_covers_the_minimum_set() {
    let doc = golden_doc();
    assert_eq!(doc["schema"], "btdbg-golden-v1.3");
    assert_eq!(doc["source_tag"], "btdbg-sdk-ready");
    let sha = doc["source_sha"].as_str().expect("source_sha is a string");
    assert_eq!(sha.len(), 40, "source_sha must be 40 hex digits: {sha}");
    assert!(sha.chars().all(|c| c.is_ascii_hexdigit()), "source_sha must be hex: {sha}");

    let frames = doc["frames"].as_array().expect("frames array");
    let names: Vec<&str> = frames.iter().map(|f| f["name"].as_str().expect("name")).collect();
    for required in V13_MINIMUM_SET {
        assert!(names.contains(&required), "golden file is missing {required}");
    }

    // Every frame: the wire is exactly COBS(l2 || CRC16) || 0x00, so the
    // exporter, our L1 encoder and our deframer all agree byte for byte.
    for frame_entry in frames {
        let name = frame_entry["name"].as_str().unwrap();
        let raw = from_hex(frame_entry["l2_hex"].as_str().unwrap());
        let wire = from_hex(frame_entry["wire_hex"].as_str().unwrap());
        assert_eq!(hex(&framing::encode(&raw).expect("encode")), hex(&wire), "{name}: wire mismatch");
        let mut d = Deframer::new();
        let got = d.push(&wire);
        assert_eq!(got.len(), 1, "{name}: one frame expected");
        assert_eq!(hex(got[0].as_ref().expect("deframe")), hex(&raw), "{name}: raw mismatch");
        // L2 frames stay inside the 256-byte L1 budget.
        assert!(raw.len() <= 254, "{name}: {} L2 bytes", raw.len());
    }
}

/// HELLO v1.3: the tail decodes, and re-encoding reproduces the firmware bytes.
#[test]
fn v13_hello_tail_decodes_and_reencodes_the_firmware_bytes() {
    let (fields, raw, wire) = golden("hello_resp_v13_example_car");
    let frame = protocol::Frame::decode(&raw).unwrap();
    let (info, caps) = HelloInfo::decode_with_tail(&frame).unwrap();

    assert_eq!(info.proto_ver, 0x0103);
    assert_eq!(fields["proto_ver"].as_u64().unwrap() as u16, info.proto_ver);
    assert_eq!(info.pset_ver, 0x0103);
    assert_eq!(protocol::uid_hex(&info.uid), "1112131415161718191A1B1C");
    assert_eq!(info.rate, 50);
    assert_eq!(caps.caps, fields["caps"].as_u64().unwrap() as u32);
    assert_eq!(caps.device_model, fields["device_model"].as_str().unwrap());
    assert_eq!(caps.caps, 0x0000_004F);
    assert_eq!(caps.device_model, "example_car_warman39");
    assert!(!caps.is_fallback(), "a well-formed tail must not fall back");
    assert!(caps.supports(CAP_ESTOP | CAP_MOTOR_CTRL | CAP_SERVO_CTRL | CAP_CHASSIS_DIFF | CAP_LIFT_AXIS));
    assert!(!caps.supports(protocol::CAP_IMU_GYRO), "Example_Car reports no gyro");
    assert!(caps.supports(protocol::CAP_CHASSIS_MECANUM) || caps.supports(CAP_CHASSIS_DIFF));

    let reencoded = info.encode_frame_with_tail(frame.seq, &caps).unwrap();
    assert_eq!(hex(&framing::encode(&reencoded.encode()).unwrap()), hex(&wire));
    // The v1.2 fields alone must still decode identically (back-compat).
    assert_eq!(HelloInfo::decode(&frame).unwrap(), info);
}

#[test]
fn v13_action_commands_match_the_firmware_frames() {
    // 0x31 ESTOP — empty request, result-only response.
    let estop_req = protocol::Frame::decode(&golden_l2("estop_req")).unwrap();
    assert_eq!(estop_req.cmd, CMD_ESTOP);
    assert_eq!(estop_req.payload, encode_estop());
    let estop_resp = protocol::Frame::decode(&golden_l2("estop_resp")).unwrap();
    assert_eq!(estop_resp.result, Some(ResultCode::Accepted));
    assert_eq!(parse_estop_response(&estop_resp.payload), Ok(()));

    // 0x32 MOTOR_CTRL — wheel 0, speed mode, 100 mm/s, 1000 ms cap.
    let (fields, _, _) = golden("motor_req");
    let motor_req = protocol::Frame::decode(&golden_l2("motor_req")).unwrap();
    let want = MotorCtrl {
        motor_id: fields["motor_id"].as_u64().unwrap() as u8,
        mode: fields["mode"].as_u64().unwrap() as u8,
        target: fields["target"].as_f64().unwrap() as f32,
        timeout_ms: fields["timeout_ms"].as_u64().unwrap() as u16,
    };
    assert_eq!(want, MotorCtrl { motor_id: 0, mode: 1, target: 100.0, timeout_ms: 1000 });
    assert_eq!(parse_motor_ctrl(&motor_req.payload).unwrap(), want);
    assert_eq!(encode_motor_ctrl(want), motor_req.payload);
    let motor_resp = protocol::Frame::decode(&golden_l2("motor_resp")).unwrap();
    assert_eq!(motor_resp.result, Some(ResultCode::Accepted));
    assert_eq!(parse_motor_ctrl_response(&motor_resp.payload).unwrap(), MotorCtrlAck { motor_id: 0, mode: 1 });

    // 0x33 SERVO_CTRL — bucket servo to 135°, immediate.
    let (fields, _, _) = golden("servo_req");
    let servo_req = protocol::Frame::decode(&golden_l2("servo_req")).unwrap();
    let want = ServoCtrl {
        servo_id: fields["servo_id"].as_u64().unwrap() as u8,
        angle_deg: fields["angle_deg"].as_f64().unwrap() as f32,
        duration_ms: fields["duration_ms"].as_u64().unwrap() as u16,
    };
    assert_eq!(want, ServoCtrl { servo_id: 0, angle_deg: 135.0, duration_ms: 0 });
    assert_eq!(parse_servo_ctrl(&servo_req.payload).unwrap(), want);
    assert_eq!(encode_servo_ctrl(want), servo_req.payload);
    let servo_resp = protocol::Frame::decode(&golden_l2("servo_resp")).unwrap();
    assert_eq!(parse_servo_ctrl_response(&servo_resp.payload).unwrap(), ServoCtrlAck { servo_id: 0, clamped_deg: 135.0 });

    // 0x34 CHASSIS_MOVE — 200 mm forward at 150 mm/s.
    let (fields, _, _) = golden("chassis_req");
    let chassis_req = protocol::Frame::decode(&golden_l2("chassis_req")).unwrap();
    let want = ChassisMove {
        mode: fields["mode"].as_u64().unwrap() as u8,
        value: fields["value"].as_f64().unwrap() as f32,
        speed: fields["speed"].as_f64().unwrap() as f32,
        timeout_ms: fields["timeout_ms"].as_u64().unwrap() as u16,
    };
    assert_eq!(want, ChassisMove { mode: 1, value: 200.0, speed: 150.0, timeout_ms: 1000 });
    assert_eq!(parse_chassis_move(&chassis_req.payload).unwrap(), want);
    assert_eq!(encode_chassis_move(want), chassis_req.payload);
    let chassis_resp = protocol::Frame::decode(&golden_l2("chassis_resp")).unwrap();
    assert_eq!(parse_chassis_move_response(&chassis_resp.payload).unwrap(), ChassisMoveAck { mode: 1 });

    // Round-trip the responses through our encoders as well.
    let ack = MotorCtrlAck { motor_id: 0, mode: 1 };
    assert_eq!(
        hex(&framing::encode(&protocol::Frame::response(CMD_MOTOR_CTRL, motor_resp.seq, ResultCode::Accepted, encode_motor_ctrl_response(ack)).unwrap().encode()).unwrap()),
        hex(&golden("motor_resp").2)
    );
    let ack = ServoCtrlAck { servo_id: 0, clamped_deg: 135.0 };
    assert_eq!(
        hex(&framing::encode(&protocol::Frame::response(CMD_SERVO_CTRL, servo_resp.seq, ResultCode::Accepted, encode_servo_ctrl_response(ack)).unwrap().encode()).unwrap()),
        hex(&golden("servo_resp").2)
    );
    let ack = ChassisMoveAck { mode: 1 };
    assert_eq!(
        hex(&framing::encode(&protocol::Frame::response(CMD_CHASSIS_MOVE, chassis_resp.seq, ResultCode::Accepted, encode_chassis_move_response(ack)).unwrap().encode()).unwrap()),
        hex(&golden("chassis_resp").2)
    );
}

#[test]
fn v13_error_frames_carry_the_documented_result_codes() {
    // OutOfRange still echoes the offending motor id.
    let (fields, _, _) = golden("err_range_resp");
    let range = protocol::Frame::decode(&golden_l2("err_range_resp")).unwrap();
    assert_eq!(range.cmd, CMD_MOTOR_CTRL);
    assert_eq!(range.result, Some(ResultCode::OutOfRange));
    assert_eq!(range.result.unwrap().byte(), fields["result"].as_u64().unwrap() as u8);
    assert_eq!(parse_motor_ctrl_response(&range.payload).unwrap().motor_id, fields["motor_id"].as_u64().unwrap() as u8);

    // Unknown command (0x7F): not a host command, so it only exists on the wire.
    let raw = golden_l2("err_unknowncmd_resp");
    assert_eq!(raw, vec![0xFF, 0x07, 0x08]);
    assert_eq!(raw[2], ResultCode::UnknownCommand.byte());
    assert!(protocol::Frame::decode(&raw).is_err(), "0x7F must not decode as a host frame");
}

#[test]
fn v13_state_pushes_use_the_new_reason_codes() {
    let cases: [(&str, u8, u8); 6] = [
        ("state_idle_reason02", DEVICE_STATE_IDLE, REASON_HOST_ESTOP),
        ("state_idle_reason07", DEVICE_STATE_IDLE, REASON_LINK_WATCHDOG),
        ("state_idle_reason08", DEVICE_STATE_IDLE, REASON_LOCAL_ESTOP),
        ("state_fault_reason10", DEVICE_STATE_FAULT, REASON_NO_ENCODER_FB),
        ("state_fault_reason11", DEVICE_STATE_FAULT, REASON_LIFT_STALL),
        ("state_fault_reason12", DEVICE_STATE_FAULT, REASON_LIFT_SOFT_LIMIT),
    ];
    for (name, state, reason) in cases {
        let (fields, raw, _) = golden(name);
        assert_eq!(fields["state"].as_u64().unwrap() as u8, state);
        assert_eq!(fields["reason"].as_u64().unwrap() as u8, reason);
        let frame = protocol::Frame::decode(&raw).unwrap();
        assert_eq!(frame.cmd, CMD_STATE);
        assert_eq!(frame.seq, 0, "{name} is a device push");
        assert_eq!(parse_state_report(&frame.payload).unwrap(), StateReport { state, reason });
        assert_eq!(encode_state_report(StateReport { state, reason }), frame.payload);
    }
}

#[test]
fn v13_telemetry_channels_match_the_firmware_frames() {
    let cases: [(&str, u8, usize); 3] = [
        ("telem_ch10_diag", TELEM_CH_DIAG, TELEM_CH_DIAG_VALUES),
        ("telem_ch11_motor1", TELEM_CH_MOTOR, TELEM_CH_MOTOR_VALUES),
        ("telem_ch12_servo", TELEM_CH_SERVO, TELEM_CH_SERVO_VALUES),
    ];
    for (name, ch, count) in cases {
        let (fields, raw, wire) = golden(name);
        let frame = protocol::Frame::decode(&raw).unwrap();
        assert_eq!(frame.cmd, CMD_TELEMETRY);
        let telem = Telemetry::decode(&frame.payload).unwrap();
        assert_eq!(telem.ch, ch);
        assert_eq!(u64::from(telem.ch), fields["ch"].as_u64().unwrap());
        assert_eq!(telem.values.len(), count);
        assert_eq!(telem.values.len(), fields["n"].as_u64().unwrap() as usize);
        assert_eq!(telem.ts_ms, 1000);
        // Re-encoding the decoded values reproduces the firmware bytes.
        let reencoded = protocol::Frame::device(CMD_TELEMETRY, telem.encode().unwrap()).unwrap();
        assert_eq!(hex(&framing::encode(&reencoded.encode()).unwrap()), hex(&wire), "{name}");
    }

    // Channel 0x10 carries the mod-2^24 counters as exact floats.
    let diag = Telemetry::decode(&protocol::Frame::decode(&golden_l2("telem_ch10_diag")).unwrap().payload).unwrap();
    for counter in &diag.values[4..] {
        assert_eq!(*counter, counter.trunc(), "counters must be whole numbers");
        assert!(*counter < protocol::COUNTER_WRAP as f32, "counters must be wrapped");
    }
    assert_eq!(diag.values[0], 1.0, "odom_x_mm");
    assert_eq!(diag.values[2], 3.0, "yaw_deg");
    assert_eq!(diag.values[3], 4.0, "measured_v_mmps");
}

/// Malformed HELLO tails degrade to `generic_v1_2`; the link is never refused
/// (appendix A v1.3 §1). Mirrors the in-crate matrix in `protocol`.
#[test]
fn v13_malformed_hello_tails_fall_back_without_refusing() {
    fn hello_frame(proto_ver: u16, tail: &[u8]) -> protocol::Frame {
        let info = HelloInfo {
            proto_ver,
            state: 1,
            uid: [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C],
            fw_ver: 1,
            pset_ver: 7,
            rate: 50,
        };
        let mut payload = info.encode_frame(1).unwrap().payload;
        payload.extend_from_slice(tail);
        protocol::Frame::response(protocol::CMD_HELLO, 1, ResultCode::Accepted, payload).unwrap()
    }

    let cases: [(u16, Vec<u8>, HelloTailWarning); 6] = [
        (0x0100, vec![], HelloTailWarning::NotV13),
        (0x0103, vec![], HelloTailWarning::Absent),
        (0x0103, vec![0x00, 0x00, 0x00, 0x4F], HelloTailWarning::Truncated { remaining: 4, model_len: 0 }),
        (0x0103, vec![0x00, 0x00, 0x00, 0x4F, 33], HelloTailWarning::ModelLenTooLong(33)),
        (0x0103, vec![0x00, 0x00, 0x00, 0x4F, 5, b'a', b'b', b'c'], HelloTailWarning::Truncated { remaining: 3, model_len: 5 }),
        (0x0103, vec![0x00, 0x00, 0x00, 0x4F, 3, b'a', 0x1F, b'c'], HelloTailWarning::NonVisibleAscii(0x1F)),
    ];
    for (proto_ver, tail, warning) in cases {
        let frame = hello_frame(proto_ver, &tail);
        let (info, caps) = HelloInfo::decode_with_tail(&frame).expect("a bad tail must never refuse the link");
        assert_eq!(info.proto_ver, proto_ver);
        assert_eq!(caps, HelloCaps { caps: 0, device_model: String::new(), warning: Some(warning) });
        assert!(caps.is_fallback());
        assert_eq!(HelloInfo::decode(&frame).unwrap(), info, "v1.2 fields stay decodable");
    }

    // The v1.2 fixture (proto_ver 0x0100) lands in the same fallback path.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures");
    let hello_resp = std::fs::read(root.join("golden_hello_resp.bin")).unwrap();
    let mut d = Deframer::new();
    let raw = d.push(&hello_resp).remove(0).unwrap();
    let frame = protocol::Frame::decode(&raw).unwrap();
    let (info, caps) = HelloInfo::decode_with_tail(&frame).unwrap();
    assert_eq!(info.proto_ver, 0x0100);
    assert_eq!(caps.warning, Some(HelloTailWarning::NotV13));
    assert_eq!(caps.caps, 0);
    assert!(caps.device_model.is_empty());
    // And the fallback frame still re-encodes to the fixture bytes.
    assert_eq!(hex(&framing::encode(&info.encode_frame(1).unwrap().encode()).unwrap()), hex(&hello_resp));
}
