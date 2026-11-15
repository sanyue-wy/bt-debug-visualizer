//! Regenerate the sample byte streams in `/fixtures` (AGENT_PROMPT §6, phase 1).
//!
//! Run from the workspace root:
//!     cargo run -p framing --example gen_fixtures
//!
//! The files are deterministic; run this again only when the wire format changes.

use framing::{encode, encode_unchecked_raw, CRC16, Deframer, MAX_FRAME};
use std::path::PathBuf;

fn out_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures")
}

fn write(dir: &PathBuf, name: &str, bytes: &[u8]) {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    println!("{name:24} {:4} bytes", bytes.len());
}

fn main() {
    let dir = out_dir();
    std::fs::create_dir_all(&dir).expect("create fixtures dir");

    // Two valid frames back to back.
    write(&dir, "valid.bin", &[encode(b"hello-1").unwrap(), encode(b"hello-2").unwrap()].concat());

    // A CRC-corrupted frame followed by a valid one: the first is dropped (1003), the second parses.
    let mut bad = encode(b"corrupt-me").unwrap();
    let mid = bad.len() / 2;
    bad[mid] ^= 0x5A;
    write(&dir, "crc_error.bin", &[bad, encode(b"after-crc").unwrap()].concat());

    // Raw body of 300 bytes (> MAX_FRAME) COBS-coded on purpose, followed by a valid frame.
    let mut raw = vec![0xAB_u8; 298];
    raw.extend_from_slice(&CRC16.checksum(&[0xAB_u8; 298]).to_be_bytes());
    assert!(raw.len() > MAX_FRAME);
    write(&dir, "oversized.bin", &[encode_unchecked_raw(&raw), encode(b"after-long").unwrap()].concat());

    // An invalid COBS sequence (code 5 claims 4 bytes, only 2 are present), then a valid frame.
    write(
        &dir,
        "bad_cobs.bin",
        &[vec![0x05, 0x41, 0x42, 0x00], encode(b"after-cobs").unwrap()].concat(),
    );

    // Three frames in a single write (sticky packets).
    write(
        &dir,
        "sticky.bin",
        &[encode(b"one").unwrap(), encode(b"two").unwrap(), encode(b"three").unwrap()].concat(),
    );

    // One complete frame; tests feed it one byte at a time to cover split packets.
    write(&dir, "split.bin", &encode(b"split-me").unwrap());

    // Unframed garbage + delimiter, then a valid frame: resynchronisation on the next 0x00.
    write(
        &dir,
        "garbage_then_valid.bin",
        &[vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x00], encode(b"after-garbage").unwrap()].concat(),
    );

    // Sanity: every fixture parses as documented.
    for (name, expect_ok) in [
        ("valid.bin", 2),
        ("crc_error.bin", 1),
        ("oversized.bin", 1),
        ("bad_cobs.bin", 1),
        ("sticky.bin", 3),
        ("split.bin", 1),
        ("garbage_then_valid.bin", 1),
    ] {
        let bytes = std::fs::read(dir.join(name)).unwrap();
        let mut d = Deframer::new();
        let results: Vec<_> = bytes.chunks(3).flat_map(|c| d.push(c)).collect();
        let ok = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(ok, expect_ok, "{name}: expected {expect_ok} valid frames, got {ok}");
        println!("{name:24} ok={ok} errors={}", results.len() - ok);
    }
}