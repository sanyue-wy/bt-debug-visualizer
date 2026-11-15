//! Interop goldens (task §2.1): every byte string below was produced by the firmware reference
//! (`firmware/src/btdbg.c`) or the phase-1 fixtures. **Do not hand-edit these expectations** —
//! a mismatch means the host encoder/decoder drifted from the firmware.
//!
//! `raw` = L2 frame bytes without CRC; `wire` = COBS(payload‖CRC16) + 0x00.

use framing::Deframer;
use protocol::{
    encode_heartbeat, encode_list_request, encode_list_response, encode_ping_response,
    encode_state_report, parse_heartbeat, parse_list_request, parse_list_response,
    parse_ping_response, parse_set_response, parse_state_report, Heartbeat, HelloInfo, ListItem,
    ParamId, ResultCode, StateReport, Telemetry, Value, CMD_HEARTBEAT, CMD_LIST, CMD_PING,
    CMD_SET, CMD_STATE, CMD_TELEMETRY,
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
    assert_eq!(hex(&got[0].as_ref().expect("deframe")), hex(raw), "raw mismatch");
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
