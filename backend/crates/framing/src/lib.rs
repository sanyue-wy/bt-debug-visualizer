//! L1 framing layer — frozen by requirements V1.2 §5.1 (R3, V2, AC-03).
//!
//! Wire format: `COBS(payload || CRC16_BE) || 0x00`.
//! - CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF, no reflection),
//!   big-endian, covering every byte before the CRC field.
//! - A frame is at most `MAX_FRAME` bytes *before* COBS encoding: payload + 2 CRC bytes.
//!   Anything longer is dropped and reported as 1001.
//! - On a bad COBS sequence or CRC mismatch the current frame is dropped; scanning resumes
//!   at the next 0x00, so a single corrupt frame never desynchronises the stream.
//!
//! Pure functions and a streaming deframer; no I/O, no time, no allocation on hot paths
//! beyond the frame buffers themselves.

use errors::{ErrorDef, FRAME_BAD_COBS, FRAME_BAD_CRC, FRAME_TOO_LONG, FRAME_TOO_SHORT};
use crc::{Crc, CRC_16_IBM_3740};

/// CRC-16/CCITT-FALSE. Check("123456789") = 0x29B1.
pub const CRC16: Crc<u16> = Crc::<u16>::new(&CRC_16_IBM_3740);

/// Maximum frame length before COBS encoding, CRC included (requirements §5.1).
pub const MAX_FRAME: usize = 256;

/// Maximum encoded length on the wire for one frame, delimiter included:
/// 256 raw bytes -> ⌈256/254⌉ COBS overhead + 1 delimiter.
pub const MAX_ENCODED: usize = MAX_FRAME + MAX_FRAME.div_ceil(254) + 1;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("1001 frame too long")]
    TooLong,
    #[error("1002 invalid COBS sequence")]
    BadCobs,
    #[error("1003 CRC mismatch")]
    BadCrc,
    #[error("1004 frame too short")]
    TooShort,
}

impl FrameError {
    pub fn code(&self) -> u16 {
        match self {
            FrameError::TooLong => FRAME_TOO_LONG,
            FrameError::BadCobs => FRAME_BAD_COBS,
            FrameError::BadCrc => FRAME_BAD_CRC,
            FrameError::TooShort => FRAME_TOO_SHORT,
        }
    }

    pub fn info(&self) -> &'static ErrorDef {
        errors::lookup(self.code()).expect("framing codes are in ERROR_TABLE")
    }
}

/// Encode payload -> `COBS(payload || crc16_be) || 0x00`.
///
/// `payload.len() + 2` must fit in [`MAX_FRAME`]; otherwise nothing can be sent.
pub fn encode(payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    if payload.len() + 2 > MAX_FRAME {
        return Err(FrameError::TooLong);
    }
    let mut raw = Vec::with_capacity(payload.len() + 2);
    raw.extend_from_slice(payload);
    raw.extend_from_slice(&CRC16.checksum(payload).to_be_bytes());

    let mut out = vec![0u8; cobs::max_encoding_length(raw.len()) + 1];
    let n = cobs::encode(&raw, &mut out);
    out.truncate(n);
    out.push(0x00);
    Ok(out)
}

/// Encode the raw (not yet COBS-coded) body `payload || CRC`, without the length check.
/// Used only by fixture generation to build deliberately oversized frames.
pub fn encode_unchecked_raw(raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; cobs::max_encoding_length(raw.len()) + 1];
    let n = cobs::encode(raw, &mut out);
    out.truncate(n);
    out.push(0x00);
    out
}

/// Streaming deframer: feed arbitrary byte chunks, receive complete payloads or errors.
///
/// Errors are per dropped frame and never affect later frames (AC-03). A `push` may return
/// several results when a chunk contains several delimiters (sticky packets).
#[derive(Default)]
pub struct Deframer {
    buf: Vec<u8>,
    overflow: bool,
}

impl Deframer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop any partially received frame and reset to the idle state.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.overflow = false;
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<Result<Vec<u8>, FrameError>> {
        let mut out = Vec::new();
        for &b in chunk {
            if b == 0x00 {
                if self.overflow {
                    out.push(Err(FrameError::TooLong));
                } else if !self.buf.is_empty() {
                    out.push(Self::decode_one(&self.buf));
                }
                self.buf.clear();
                self.overflow = false;
            } else if !self.overflow {
                self.buf.push(b);
                // Encoded bytes beyond the worst-case expansion cannot be a legal frame.
                if self.buf.len() > MAX_ENCODED - 1 {
                    self.overflow = true;
                    self.buf.clear();
                }
            }
        }
        out
    }

    /// Strict COBS decoding. The `cobs` crate is lenient about a final block that claims more
    /// bytes than the frame contains; V2/AC-03 requires that to be an error (1002).
    fn decode_one(enc: &[u8]) -> Result<Vec<u8>, FrameError> {
        let mut raw = Vec::with_capacity(enc.len());
        let mut i = 0;
        while i < enc.len() {
            let code = enc[i];
            i += 1;
            if code == 0 {
                return Err(FrameError::BadCobs);
            }
            let n = (code - 1) as usize;
            if i + n > enc.len() {
                return Err(FrameError::BadCobs);
            }
            raw.extend_from_slice(&enc[i..i + n]);
            i += n;
            if code != 0xFF && i < enc.len() {
                raw.push(0x00);
            }
        }
        if raw.len() < 2 {
            return Err(FrameError::TooShort);
        }
        if raw.len() > MAX_FRAME {
            return Err(FrameError::TooLong);
        }
        let (payload, crc) = raw.split_at(raw.len() - 2);
        if CRC16.checksum(payload).to_be_bytes() != [crc[0], crc[1]] {
            return Err(FrameError::BadCrc);
        }
        Ok(payload.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../fixtures")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {name}: {e}"))
    }

    fn deframe_all(bytes: &[u8], chunk: usize) -> Vec<Result<Vec<u8>, FrameError>> {
        let mut d = Deframer::new();
        let mut out = Vec::new();
        for c in bytes.chunks(chunk) {
            out.extend(d.push(c));
        }
        out
    }

    fn payloads(results: &[Result<Vec<u8>, FrameError>]) -> Vec<Vec<u8>> {
        results.iter().filter_map(|r| r.as_ref().ok().cloned()).collect()
    }

    #[test]
    fn crc_check_vector() {
        // Requirement 1 / AGENT_PROMPT §1: CRC-16/CCITT-FALSE check value.
        assert_eq!(CRC16.checksum(b"123456789"), 0x29B1);
    }

    #[test]
    fn encode_frames_have_no_embedded_zero_and_end_with_delimiter() {
        for payload in [&b""[..], b"a", b"\x00\x00\x00", b"123456789"] {
            let frame = encode(payload).unwrap();
            assert_eq!(*frame.last().unwrap(), 0x00);
            assert!(!frame[..frame.len() - 1].contains(&0x00), "COBS output must be zero-free");
            assert!(frame.len() <= MAX_ENCODED);
        }
    }

    #[test]
    fn max_payload_is_254_bytes() {
        assert!(encode(&vec![0xAA; 254]).is_ok());
        assert_eq!(encode(&vec![0xAA; 255]), Err(FrameError::TooLong));
        assert_eq!(encode(&vec![0xAA; 300]), Err(FrameError::TooLong));
    }

    #[test]
    fn bad_frame_then_good_frame() {
        let mut d = Deframer::new();
        let good = encode(b"hello").unwrap();
        let stream = [vec![0x05, 0x11, 0x22, 0x00], good];
        let results: Vec<_> = stream.iter().flat_map(|c| d.push(c)).collect();
        assert!(matches!(results[0], Err(FrameError::BadCobs)));
        assert_eq!(results[1], Ok(b"hello".to_vec()));
    }

    #[test]
    fn corrupt_crc_is_dropped_and_next_frame_survives() {
        let mut bad = encode(b"corrupt-me").unwrap();
        let mid = bad.len() / 2;
        bad[mid] ^= 0x5A;
        let good = encode(b"next").unwrap();
        let results = deframe_all(&[bad, good].concat(), 3);
        assert!(results.iter().any(|r| matches!(r, Err(FrameError::BadCrc))));
        assert_eq!(payloads(&results).last().unwrap(), b"next");
    }

    #[test]
    fn split_and_sticky_packets() {
        let a = encode(b"alpha").unwrap();
        let b = encode(b"beta").unwrap();
        let c = encode(b"gamma").unwrap();
        let sticky = [a.clone(), b.clone(), c.clone()].concat();
        assert_eq!(payloads(&deframe_all(&sticky, 4096)), vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]);
        assert_eq!(payloads(&deframe_all(&sticky, 1)), vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]);
        assert_eq!(payloads(&deframe_all(&sticky, 7)), vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]);
        // A frame split across two pushes is reassembled.
        let mut d = Deframer::new();
        assert!(d.push(&sticky[..2]).is_empty());
        assert_eq!(payloads(&d.push(&sticky[2..])).len(), 3);
    }

    #[test]
    fn oversized_frame_is_dropped_and_stream_recovers() {
        let oversized = fixture("oversized.bin");
        let results = deframe_all(&oversized, 11);
        assert!(matches!(results[0], Err(FrameError::TooLong)), "first result: {:?}", results.first());
        assert_eq!(payloads(&results), vec![b"after-long".to_vec()]);
    }

    #[test]
    fn fixtures_match_expected_behaviour() {
        assert_eq!(
            payloads(&deframe_all(&fixture("valid.bin"), 5)),
            vec![b"hello-1".to_vec(), b"hello-2".to_vec()]
        );

        let crc = deframe_all(&fixture("crc_error.bin"), 4);
        assert!(matches!(crc[0], Err(FrameError::BadCrc)));
        assert_eq!(payloads(&crc), vec![b"after-crc".to_vec()]);

        let cobs = deframe_all(&fixture("bad_cobs.bin"), 4);
        assert!(matches!(cobs[0], Err(FrameError::BadCobs)));
        assert_eq!(payloads(&cobs), vec![b"after-cobs".to_vec()]);

        assert_eq!(
            payloads(&deframe_all(&fixture("sticky.bin"), 4096)),
            vec![b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]
        );

        assert_eq!(payloads(&deframe_all(&fixture("split.bin"), 1)), vec![b"split-me".to_vec()]);

        let noisy = deframe_all(&fixture("garbage_then_valid.bin"), 6);
        assert_eq!(payloads(&noisy), vec![b"after-garbage".to_vec()]);
    }

    proptest! {
        #[test]
        fn roundtrip_any_payload_chunked(payload in proptest::collection::vec(any::<u8>(), 0..=254), chunk in 1usize..=40) {
            let frame = encode(&payload).unwrap();
            let results = deframe_all(&frame, chunk);
            prop_assert_eq!(results.len(), 1);
            prop_assert_eq!(results[0].as_ref(), Ok(&payload));
        }

        /// Garbage followed by a delimiter never prevents the next legal frame from parsing.
        #[test]
        fn resync_after_garbage(
            garbage in proptest::collection::vec(1u8..=255, 0..=400),
            payload in proptest::collection::vec(any::<u8>(), 0..=254),
            chunk in 1usize..=32,
        ) {
            let mut stream = garbage;
            stream.push(0x00);
            stream.extend(encode(&payload).unwrap());
            let results = deframe_all(&stream, chunk);
            prop_assert_eq!(results.last().unwrap().as_ref(), Ok(&payload));
        }

        /// A truncated frame followed by a delimiter never prevents the next legal frame.
        #[test]
        fn resync_after_truncation(
            payload_a in proptest::collection::vec(any::<u8>(), 0..=254),
            cut in 0usize..=256,
            payload_b in proptest::collection::vec(any::<u8>(), 0..=254),
        ) {
            let a = encode(&payload_a).unwrap();
            let cut = cut.min(a.len());
            let mut stream = a[..cut].to_vec();
            stream.push(0x00);
            stream.extend(encode(&payload_b).unwrap());
            let results = deframe_all(&stream, 3);
            prop_assert_eq!(results.last().unwrap().as_ref(), Ok(&payload_b));
        }
    }
}