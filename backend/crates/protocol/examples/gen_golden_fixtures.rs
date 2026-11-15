//! Regenerate the golden wire samples agreed with the firmware side on 2026-11-15.
//!
//!     cargo run -p protocol --example gen_golden_fixtures
//!
//! Each file is generated from `protocol` + `framing` and then compared byte-for-byte with
//! the golden bytes from `fixtures/README.md`, so a drift in COBS, CRC16 or payload layout
//! fails the generator instead of silently rewriting the samples.

use protocol::{
    encode_set, encode_set_response, Frame, HelloInfo, ParamId, ResultCode, Value, CMD_HELLO, CMD_SET,
};
use std::path::PathBuf;

fn main() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures");
    std::fs::create_dir_all(&dir).expect("create fixtures dir");

    let hello_req = framing::encode(&Frame::request(CMD_HELLO, 1, vec![]).unwrap().encode()).unwrap();
    let hello = HelloInfo {
        proto_ver: 0x0100,
        state: 1,
        uid: [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C],
        fw_ver: 1,
        pset_ver: 7,
        rate: 50,
    };
    let hello_resp = framing::encode(&hello.encode_frame(1).unwrap().encode()).unwrap();

    let id = ParamId::new("POS_KP").unwrap();
    let value = Value::Float32(2.4);
    let set_req = framing::encode(&Frame::request(CMD_SET, 2, encode_set(&id, value)).unwrap().encode()).unwrap();
    let set_resp = framing::encode(
        &Frame::response(CMD_SET, 2, ResultCode::Accepted, encode_set_response(&id, value))
            .unwrap()
            .encode(),
    )
    .unwrap();

    let expected: [(&str, &[u8], &[u8]); 4] = [
        (
            "golden_hello_req.bin",
            &hello_req,
            &[0x05, 0x01, 0x01, 0x3E, 0x1F, 0x00],
        ),
        (
            "golden_hello_resp.bin",
            &hello_resp,
            &[
                0x03, 0x81, 0x01, 0x02, 0x01, 0x0E, 0x01, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19,
                0x1A, 0x1B, 0x1C, 0x02, 0x01, 0x01, 0x01, 0x05, 0x07, 0x32, 0xCA, 0xE1, 0x00,
            ],
        ),
        (
            "golden_set.bin",
            &set_req,
            &[
                0x11, 0x11, 0x02, 0x06, 0x50, 0x4F, 0x53, 0x5F, 0x4B, 0x50, 0x07, 0x40, 0x19, 0x99, 0x9A, 0x21,
                0xEF, 0x00,
            ],
        ),
        (
            "golden_set_resp.bin",
            &set_resp,
            &[
                0x03, 0x91, 0x02, 0x0F, 0x06, 0x50, 0x4F, 0x53, 0x5F, 0x4B, 0x50, 0x07, 0x40, 0x19, 0x99, 0x9A,
                0xB3, 0xB0, 0x00,
            ],
        ),
    ];

    for (name, actual, golden) in expected {
        assert_eq!(actual, golden, "{name}: encoder drifted from the agreed golden frame");
        let path = dir.join(name);
        std::fs::write(&path, actual).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        println!("{name:24} {:4} bytes", actual.len());
    }
}
