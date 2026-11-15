//! L2 frame structure — frozen by `docs/appendix-a-draft.md` v1.1 (2026-11-15).
//!
//! ```text
//! L2 frame : cmd(1) | seq(1) | payload(0..252)
//! request  : cmd 0x01..0x7F, seq 1..=255
//! response : cmd|0x80, seq echoed, payload[0] = result code
//! device   : cmd 0x40..0x43, seq = 0 (push)
//! ```
//!
//! Multi-byte values are big-endian. Parameter IDs are `len(1) + ASCII ≤16`.
//! The L1 framing layer is responsible for COBS/CRC/boundaries; this crate never adds those.

use errors::{ErrorDef, L2_FRAME_FORMAT, lookup};
use std::fmt;

pub const RESPONSE_FLAG: u8 = 0x80;
/// L2 frame maximum: L1 allows 256 bytes including the two CRC bytes.
pub const MAX_L2_FRAME: usize = 254;
pub const MAX_PARAM_ID: usize = 16;

pub const CMD_HELLO: u8 = 0x01;
pub const CMD_PING: u8 = 0x02;
pub const CMD_GET: u8 = 0x10;
pub const CMD_SET: u8 = 0x11;
pub const CMD_LIST: u8 = 0x12;
pub const CMD_SAVE: u8 = 0x13;
pub const CMD_REPORT_RATE: u8 = 0x20;
pub const CMD_PSET_VERSION: u8 = 0x21;
pub const CMD_ZERO_CALIB: u8 = 0x30;

pub const CMD_STATE: u8 = 0x40;
pub const CMD_TELEMETRY: u8 = 0x41;
pub const CMD_HEARTBEAT: u8 = 0x42;
pub const CMD_CALIB_DONE: u8 = 0x43;

pub const fn is_host_command(cmd: u8) -> bool {
    matches!(cmd, CMD_HELLO | CMD_PING | CMD_GET | CMD_SET | CMD_LIST | CMD_SAVE | CMD_REPORT_RATE | CMD_PSET_VERSION | CMD_ZERO_CALIB)
}

pub const fn is_device_command(cmd: u8) -> bool {
    matches!(cmd, CMD_STATE | CMD_TELEMETRY | CMD_HEARTBEAT | CMD_CALIB_DONE)
}

pub const fn is_action_command(cmd: u8) -> bool {
    matches!(cmd, CMD_SAVE | CMD_ZERO_CALIB)
}

/// Result codes (§3, frozen).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ResultCode {
    Accepted = 0,
    OutOfRange = 1,
    UnsupportedParam = 2,
    NotPersistable = 3,
    StateNotAllowed = 4,
    TypeMismatch = 5,
    InProgress = 6,
    FrameFormat = 7,
    UnknownCommand = 8,
    Busy = 9,
}

impl ResultCode {
    pub const fn byte(self) -> u8 {
        self as u8
    }

    /// Unknown codes are treated as `Busy`, the conservative choice in the appendix.
    pub const fn from_byte_or_busy(b: u8) -> ResultCode {
        match b {
            0 => ResultCode::Accepted,
            1 => ResultCode::OutOfRange,
            2 => ResultCode::UnsupportedParam,
            3 => ResultCode::NotPersistable,
            4 => ResultCode::StateNotAllowed,
            5 => ResultCode::TypeMismatch,
            6 => ResultCode::InProgress,
            7 => ResultCode::FrameFormat,
            8 => ResultCode::UnknownCommand,
            _ => ResultCode::Busy,
        }
    }

    /// Map to the six-layer error code table; `Accepted` has none.
    pub const fn error_code(self) -> Option<u16> {
        match self {
            ResultCode::Accepted => None,
            ResultCode::OutOfRange => Some(errors::DOWNSTREAM_OUT_OF_RANGE),
            ResultCode::UnsupportedParam => Some(errors::UNSUPPORTED_PARAM),
            ResultCode::NotPersistable => Some(errors::NOT_PERSISTABLE),
            ResultCode::StateNotAllowed => Some(errors::STATE_NOT_ALLOWED),
            ResultCode::TypeMismatch => Some(errors::ILLEGAL_VALUE),
            ResultCode::InProgress => Some(errors::IN_PROGRESS),
            ResultCode::FrameFormat => Some(errors::L2_FRAME_FORMAT),
            ResultCode::UnknownCommand => Some(errors::UNSUPPORTED_PARAM),
            ResultCode::Busy => Some(errors::DEVICE_BUSY),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            ResultCode::Accepted => "成功",
            ResultCode::OutOfRange => "越界",
            ResultCode::UnsupportedParam => "不支持",
            ResultCode::NotPersistable => "不支持持久化",
            ResultCode::StateNotAllowed => "状态不允许",
            ResultCode::TypeMismatch => "类型不匹配",
            ResultCode::InProgress => "进行中",
            ResultCode::FrameFormat => "帧格式错",
            ResultCode::UnknownCommand => "未知命令",
            ResultCode::Busy => "忙",
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("1007 L2 frame too short")]
    TooShort,
    #[error("1007 L2 frame too long: {0} bytes")]
    TooLong(usize),
    #[error("1007 unknown command 0x{0:02X}")]
    UnknownCommand(u8),
    #[error("1007 truncated payload")]
    Truncated,
    #[error("1007 request seq must be 1..=255 (0 is reserved for device push)")]
    SeqZero,
    #[error("1007 device push frame must use seq=0")]
    DeviceSeqNotZero,
    #[error("1007 invalid parameter id: {0}")]
    BadParamId(String),
    #[error("1007 unknown value type 0x{0:02X}")]
    BadValueType(u8),
    #[error("1007 value outside the declared type range")]
    ValueOutOfRange,
    #[error("1007 malformed hello response: {0} bytes")]
    BadHello(usize),
    #[error("1007 frame is not the expected response")]
    WrongFrame,
}

impl ProtocolError {
    pub fn code(&self) -> u16 {
        L2_FRAME_FORMAT
    }
    pub fn info(&self) -> &'static ErrorDef {
        lookup(L2_FRAME_FORMAT).expect("1007 is in ERROR_TABLE")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Request,
    Response,
    DevicePush,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Command without the response bit.
    pub cmd: u8,
    pub seq: u8,
    pub kind: FrameKind,
    pub result: Option<ResultCode>,
    /// Command data. For responses this excludes the leading result byte.
    pub payload: Vec<u8>,
    /// Total L2 length in bytes, as received or generated.
    pub l2_len: usize,
}

impl Frame {
    pub fn is_response(&self) -> bool {
        self.kind == FrameKind::Response
    }

    pub fn request(cmd: u8, seq: u8, payload: Vec<u8>) -> Result<Self, ProtocolError> {
        if seq == 0 {
            return Err(ProtocolError::SeqZero);
        }
        if !is_host_command(cmd) {
            return Err(ProtocolError::UnknownCommand(cmd));
        }
        let l2_len = 2 + payload.len();
        if l2_len > MAX_L2_FRAME {
            return Err(ProtocolError::TooLong(l2_len));
        }
        Ok(Self { cmd, seq, kind: FrameKind::Request, result: None, payload, l2_len })
    }

    pub fn response(cmd: u8, seq: u8, result: ResultCode, payload: Vec<u8>) -> Result<Self, ProtocolError> {
        if seq == 0 {
            return Err(ProtocolError::SeqZero);
        }
        if !is_host_command(cmd) {
            return Err(ProtocolError::UnknownCommand(cmd));
        }
        let l2_len = 3 + payload.len();
        if l2_len > MAX_L2_FRAME {
            return Err(ProtocolError::TooLong(l2_len));
        }
        Ok(Self { cmd, seq, kind: FrameKind::Response, result: Some(result), payload, l2_len })
    }

    pub fn device(cmd: u8, payload: Vec<u8>) -> Result<Self, ProtocolError> {
        if !is_device_command(cmd) {
            return Err(ProtocolError::UnknownCommand(cmd));
        }
        let l2_len = 2 + payload.len();
        if l2_len > MAX_L2_FRAME {
            return Err(ProtocolError::TooLong(l2_len));
        }
        Ok(Self { cmd, seq: 0, kind: FrameKind::DevicePush, result: None, payload, l2_len })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.l2_len);
        match self.kind {
            FrameKind::Request => {
                out.push(self.cmd);
                out.push(self.seq);
                out.extend_from_slice(&self.payload);
            }
            FrameKind::Response => {
                out.push(self.cmd | RESPONSE_FLAG);
                out.push(self.seq);
                out.push(self.result.unwrap_or(ResultCode::Busy).byte());
                out.extend_from_slice(&self.payload);
            }
            FrameKind::DevicePush => {
                out.push(self.cmd);
                out.push(0);
                out.extend_from_slice(&self.payload);
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < 2 {
            return Err(ProtocolError::TooShort);
        }
        if bytes.len() > MAX_L2_FRAME {
            return Err(ProtocolError::TooLong(bytes.len()));
        }
        let cmd_byte = bytes[0];
        let seq = bytes[1];
        let rest = &bytes[2..];
        if cmd_byte & RESPONSE_FLAG != 0 {
            let cmd = cmd_byte & !RESPONSE_FLAG;
            if !is_host_command(cmd) {
                return Err(ProtocolError::UnknownCommand(cmd));
            }
            let (&result, data) = rest.split_first().ok_or(ProtocolError::Truncated)?;
            return Ok(Self {
                cmd,
                seq,
                kind: FrameKind::Response,
                result: Some(ResultCode::from_byte_or_busy(result)),
                payload: data.to_vec(),
                l2_len: bytes.len(),
            });
        }
        if is_device_command(cmd_byte) {
            if seq != 0 {
                return Err(ProtocolError::DeviceSeqNotZero);
            }
            return Ok(Self {
                cmd: cmd_byte,
                seq,
                kind: FrameKind::DevicePush,
                result: None,
                payload: rest.to_vec(),
                l2_len: bytes.len(),
            });
        }
        if is_host_command(cmd_byte) {
            if seq == 0 {
                return Err(ProtocolError::SeqZero);
            }
            return Ok(Self {
                cmd: cmd_byte,
                seq,
                kind: FrameKind::Request,
                result: None,
                payload: rest.to_vec(),
                l2_len: bytes.len(),
            });
        }
        Err(ProtocolError::UnknownCommand(cmd_byte))
    }
}

/// Host request sequence: 1..=255, wraps to 1 (0 stays reserved for device frames).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeqCounter {
    next: u8,
}

impl Default for SeqCounter {
    fn default() -> Self {
        Self { next: 1 }
    }
}

impl SeqCounter {
    pub fn next_seq(&mut self) -> u8 {
        let seq = self.next;
        self.next = if seq == 255 { 1 } else { seq + 1 };
        seq
    }

    pub fn peek(&self) -> u8 {
        self.next
    }
}

// ---------------------------------------------------------------------------
// Parameter IDs and values (§1.5, §1.6)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ParamId(String);

impl ParamId {
    pub fn new(id: impl Into<String>) -> Result<Self, ProtocolError> {
        let id = id.into();
        if id.is_empty() || id.len() > MAX_PARAM_ID || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(ProtocolError::BadParamId(id));
        }
        Ok(Self(id))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ParamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub fn encode_param_id(id: &ParamId) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + id.as_str().len());
    out.push(id.as_str().len() as u8);
    out.extend_from_slice(id.as_str().as_bytes());
    out
}

pub fn decode_param_id(bytes: &[u8], pos: &mut usize) -> Result<ParamId, ProtocolError> {
    let len = *bytes.get(*pos).ok_or(ProtocolError::Truncated)? as usize;
    *pos += 1;
    if len == 0 || len > MAX_PARAM_ID {
        return Err(ProtocolError::BadParamId(format!("length {len}")));
    }
    let end = *pos + len;
    let slice = bytes.get(*pos..end).ok_or(ProtocolError::Truncated)?;
    let text = std::str::from_utf8(slice).map_err(|_| ProtocolError::BadParamId("non-ASCII".into()))?;
    let id = ParamId::new(text)?;
    *pos = end;
    Ok(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ValueType {
    Int8 = 1,
    Int16 = 2,
    Int32 = 3,
    Uint8 = 4,
    Uint16 = 5,
    Uint32 = 6,
    Float32 = 7,
}

impl ValueType {
    pub const fn byte(self) -> u8 {
        self as u8
    }
    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(ValueType::Int8),
            2 => Some(ValueType::Int16),
            3 => Some(ValueType::Int32),
            4 => Some(ValueType::Uint8),
            5 => Some(ValueType::Uint16),
            6 => Some(ValueType::Uint32),
            7 => Some(ValueType::Float32),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    Int8(i8),
    Int16(i16),
    Int32(i32),
    Uint8(u8),
    Uint16(u16),
    Uint32(u32),
    Float32(f32),
}

impl Value {
    pub const fn value_type(self) -> ValueType {
        match self {
            Value::Int8(_) => ValueType::Int8,
            Value::Int16(_) => ValueType::Int16,
            Value::Int32(_) => ValueType::Int32,
            Value::Uint8(_) => ValueType::Uint8,
            Value::Uint16(_) => ValueType::Uint16,
            Value::Uint32(_) => ValueType::Uint32,
            Value::Float32(_) => ValueType::Float32,
        }
    }

    pub fn as_f64(self) -> f64 {
        match self {
            Value::Int8(v) => v as f64,
            Value::Int16(v) => v as f64,
            Value::Int32(v) => v as f64,
            Value::Uint8(v) => v as f64,
            Value::Uint16(v) => v as f64,
            Value::Uint32(v) => v as f64,
            Value::Float32(v) => v as f64,
        }
    }

    /// Convert from the numeric value used by the metadata table/UI, checking the declared range.
    pub fn from_f64_for_type(value_type: ValueType, v: f64) -> Result<Value, ProtocolError> {
        if !v.is_finite() {
            return Err(ProtocolError::ValueOutOfRange);
        }
        let bad = || ProtocolError::ValueOutOfRange;
        Ok(match value_type {
            ValueType::Int8 => Value::Int8(i8::try_from(v as i64).map_err(|_| bad())?),
            ValueType::Int16 => Value::Int16(i16::try_from(v as i64).map_err(|_| bad())?),
            ValueType::Int32 => Value::Int32(i32::try_from(v as i64).map_err(|_| bad())?),
            ValueType::Uint8 => Value::Uint8(u8::try_from(v as i64).map_err(|_| bad())?),
            ValueType::Uint16 => Value::Uint16(u16::try_from(v as i64).map_err(|_| bad())?),
            ValueType::Uint32 => Value::Uint32(u32::try_from(v as i64).map_err(|_| bad())?),
            ValueType::Float32 => {
                let f = v as f32;
                if f.is_finite() { Value::Float32(f) } else { return Err(bad()); }
            }
        })
    }

    /// `type(1) + 4 bytes, big-endian` (§1.6).
    pub fn encode(self) -> [u8; 5] {
        let mut out = [0u8; 5];
        out[0] = self.value_type().byte();
        let word: [u8; 4] = match self {
            Value::Int8(v) => (v as i32).to_be_bytes(),
            Value::Int16(v) => (v as i32).to_be_bytes(),
            Value::Int32(v) => v.to_be_bytes(),
            Value::Uint8(v) => (v as u32).to_be_bytes(),
            Value::Uint16(v) => (v as u32).to_be_bytes(),
            Value::Uint32(v) => v.to_be_bytes(),
            Value::Float32(v) => v.to_bits().to_be_bytes(),
        };
        out[1..].copy_from_slice(&word);
        out
    }

    pub fn decode(bytes: &[u8], pos: &mut usize) -> Result<Value, ProtocolError> {
        let type_byte = *bytes.get(*pos).ok_or(ProtocolError::Truncated)?;
        let value_type = ValueType::from_byte(type_byte).ok_or(ProtocolError::BadValueType(type_byte))?;
        let raw = bytes.get(*pos + 1..*pos + 5).ok_or(ProtocolError::Truncated)?;
        *pos += 5;
        let word = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let signed = word as i32;
        Ok(match value_type {
            ValueType::Int8 => Value::Int8(i8::try_from(signed).map_err(|_| ProtocolError::ValueOutOfRange)?),
            ValueType::Int16 => Value::Int16(i16::try_from(signed).map_err(|_| ProtocolError::ValueOutOfRange)?),
            ValueType::Int32 => Value::Int32(signed),
            ValueType::Uint8 => Value::Uint8(u8::try_from(word).map_err(|_| ProtocolError::ValueOutOfRange)?),
            ValueType::Uint16 => Value::Uint16(u16::try_from(word).map_err(|_| ProtocolError::ValueOutOfRange)?),
            ValueType::Uint32 => Value::Uint32(word),
            ValueType::Float32 => Value::Float32(f32::from_bits(word)),
        })
    }
}

// ---------------------------------------------------------------------------
// Command payloads
// ---------------------------------------------------------------------------

/// HELLO response (§5.1): `cmd(1)+seq(1)+result(1)+22 = 25` bytes unencoded, 27 with CRC.
/// Trailing bytes beyond the 22-byte payload are reserved for minor extensions and ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloInfo {
    pub proto_ver: u16,
    pub state: u8,
    pub uid: [u8; 12],
    pub fw_ver: u16,
    pub pset_ver: u32,
    pub rate: u8,
}

impl HelloInfo {
    /// Minimum L2 length: cmd + seq + result + 22 payload bytes.
    pub const L2_LEN: usize = 25;
    pub const PAYLOAD_LEN: usize = 22;

    pub fn encode_frame(&self, seq: u8) -> Result<Frame, ProtocolError> {
        let mut payload = Vec::with_capacity(Self::PAYLOAD_LEN);
        payload.extend_from_slice(&self.proto_ver.to_be_bytes());
        payload.push(self.state);
        payload.extend_from_slice(&self.uid);
        payload.extend_from_slice(&self.fw_ver.to_be_bytes());
        payload.extend_from_slice(&self.pset_ver.to_be_bytes());
        payload.push(self.rate);
        Frame::response(CMD_HELLO, seq, ResultCode::Accepted, payload)
    }

    pub fn decode(frame: &Frame) -> Result<Self, ProtocolError> {
        if frame.kind != FrameKind::Response || frame.cmd != CMD_HELLO {
            return Err(ProtocolError::BadHello(frame.l2_len));
        }
        if frame.result != Some(ResultCode::Accepted) {
            return Err(ProtocolError::BadHello(frame.l2_len));
        }
        // frame.payload excludes the result byte; total L2 = 2 (header) + 1 (result) + payload.
        if frame.l2_len < Self::L2_LEN {
            return Err(ProtocolError::BadHello(frame.l2_len));
        }
        let p = &frame.payload;
        if p.len() < Self::PAYLOAD_LEN {
            return Err(ProtocolError::BadHello(frame.l2_len));
        }
        let mut uid = [0u8; 12];
        uid.copy_from_slice(&p[3..15]);
        Ok(Self {
            proto_ver: u16::from_be_bytes([p[0], p[1]]),
            state: p[2],
            uid,
            fw_ver: u16::from_be_bytes([p[15], p[16]]),
            pset_ver: u32::from_be_bytes([p[17], p[18], p[19], p[20]]),
            rate: p[21],
        })
    }
}

/// 24 uppercase hex digits (T4).
pub fn uid_hex(uid: &[u8; 12]) -> String {
    uid.iter().map(|b| format!("{b:02X}")).collect()
}

/// A UID of all 0x00 or all 0xFF is invalid (§5.1.1).
pub fn uid_is_valid(uid: &[u8; 12]) -> bool {
    !uid.iter().all(|b| *b == 0x00) && !uid.iter().all(|b| *b == 0xFF)
}

pub fn encode_get(id: &ParamId) -> Vec<u8> {
    encode_param_id(id)
}

pub fn parse_get(payload: &[u8]) -> Result<ParamId, ProtocolError> {
    let mut pos = 0;
    let id = decode_param_id(payload, &mut pos)?;
    if pos != payload.len() {
        return Err(ProtocolError::Truncated);
    }
    Ok(id)
}

pub fn encode_set(id: &ParamId, value: Value) -> Vec<u8> {
    let mut out = encode_param_id(id);
    out.extend_from_slice(&value.encode());
    out
}

pub fn parse_set(payload: &[u8]) -> Result<(ParamId, Value), ProtocolError> {
    let mut pos = 0;
    let id = decode_param_id(payload, &mut pos)?;
    let value = Value::decode(payload, &mut pos)?;
    if pos != payload.len() {
        return Err(ProtocolError::Truncated);
    }
    Ok((id, value))
}

pub fn encode_get_response(id: &ParamId, value: Value) -> Vec<u8> {
    encode_set(id, value)
}

/// SET response payload echoes `id + value` after the result byte (golden frame 2026-11-15).
pub fn encode_set_response(id: &ParamId, value: Value) -> Vec<u8> {
    encode_set(id, value)
}

pub fn parse_set_response(frame: &Frame) -> Result<(ParamId, Value), ProtocolError> {
    if frame.kind != FrameKind::Response || frame.cmd != CMD_SET {
        return Err(ProtocolError::WrongFrame);
    }
    parse_set(&frame.payload)
}

pub fn parse_get_response(payload: &[u8]) -> Result<(ParamId, Value), ProtocolError> {
    parse_set(payload)
}

/// LIST request payload: `index (u16 BE)` — one item per request (appendix A v1.2 §7).
pub fn encode_list_request(index: u16) -> Vec<u8> {
    index.to_be_bytes().to_vec()
}

pub fn parse_list_request(payload: &[u8]) -> Result<u16, ProtocolError> {
    match payload {
        [a, b] => Ok(u16::from_be_bytes([*a, *b])),
        _ => Err(ProtocolError::Truncated),
    }
}

/// One LIST item: `total (u16) | index (u16) | id_len | id | type | value(4B BE)`.
#[derive(Debug, Clone, PartialEq)]
pub struct ListItem {
    pub total: u16,
    pub index: u16,
    pub id: ParamId,
    pub value: Value,
}

pub fn encode_list_response(item: &ListItem) -> Result<Vec<u8>, ProtocolError> {
    let mut out = Vec::with_capacity(6 + item.id.as_str().len() + 5);
    out.extend_from_slice(&item.total.to_be_bytes());
    out.extend_from_slice(&item.index.to_be_bytes());
    out.extend_from_slice(&encode_param_id(&item.id));
    out.extend_from_slice(&item.value.encode());
    if 2 + out.len() > MAX_L2_FRAME {
        return Err(ProtocolError::TooLong(2 + out.len()));
    }
    Ok(out)
}

pub fn parse_list_response(payload: &[u8]) -> Result<ListItem, ProtocolError> {
    if payload.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    let total = u16::from_be_bytes([payload[0], payload[1]]);
    let index = u16::from_be_bytes([payload[2], payload[3]]);
    let mut pos = 4;
    let id = decode_param_id(payload, &mut pos)?;
    let value = Value::decode(payload, &mut pos)?;
    if pos != payload.len() {
        return Err(ProtocolError::Truncated);
    }
    Ok(ListItem { total, index, id, value })
}

pub fn encode_report_rate(hz: u8) -> Vec<u8> {
    vec![hz]
}

pub fn parse_report_rate(payload: &[u8]) -> Result<u8, ProtocolError> {
    match payload {
        [hz] => Ok(*hz),
        _ => Err(ProtocolError::Truncated),
    }
}

pub fn encode_pset_version(version: u32) -> Vec<u8> {
    version.to_be_bytes().to_vec()
}

pub fn parse_pset_version(payload: &[u8]) -> Result<u32, ProtocolError> {
    match payload {
        [a, b, c, d] => Ok(u32::from_be_bytes([*a, *b, *c, *d])),
        _ => Err(ProtocolError::Truncated),
    }
}

pub fn encode_zero_calib(mask: u8) -> Vec<u8> {
    vec![mask & 0x07]
}

/// PING response payload (after the result byte): `state`. Longer payloads are accepted and
/// their tail ignored (appendix A v1.2 §5.3).
pub fn parse_ping_response(payload: &[u8]) -> Result<u8, ProtocolError> {
    payload.first().copied().ok_or(ProtocolError::Truncated)
}

pub fn encode_ping_response(state: u8) -> Vec<u8> {
    vec![state]
}

/// STATE push: `state(1) | reason(1)`. reason 0x00 means "no reason".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateReport {
    pub state: u8,
    pub reason: u8,
}

pub fn parse_state_report(payload: &[u8]) -> Result<StateReport, ProtocolError> {
    match payload {
        [state, reason] => Ok(StateReport { state: *state, reason: *reason }),
        _ => Err(ProtocolError::Truncated),
    }
}

pub fn encode_state_report(report: StateReport) -> Vec<u8> {
    vec![report.state, report.reason]
}

/// HEARTBEAT push: `state(1)`, 1 Hz.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heartbeat {
    pub state: u8,
}

pub fn parse_heartbeat(payload: &[u8]) -> Result<Heartbeat, ProtocolError> {
    payload.first().map(|state| Heartbeat { state: *state }).ok_or(ProtocolError::Truncated)
}

pub fn encode_heartbeat(hb: Heartbeat) -> Vec<u8> {
    vec![hb.state]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalibrationDone {
    pub result: ResultCode,
    pub mask: u8,
}

pub fn parse_calibration_done(payload: &[u8]) -> Result<CalibrationDone, ProtocolError> {
    match payload {
        [result, mask] => Ok(CalibrationDone { result: ResultCode::from_byte_or_busy(*result), mask: *mask }),
        _ => Err(ProtocolError::Truncated),
    }
}

pub fn encode_calibration_done(done: CalibrationDone) -> Vec<u8> {
    vec![done.result.byte(), done.mask]
}

/// TELEMETRY push: `ch(1) | ts_ms(u32 BE) | cnt(1) | cnt × float32 BE` (appendix A v1.2 §5.4).
/// The frame length must match `cnt` exactly; anything else is a frame-format error.
#[derive(Debug, Clone, PartialEq)]
pub struct Telemetry {
    pub ch: u8,
    pub ts_ms: u32,
    pub values: Vec<f32>,
}

impl Telemetry {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        if self.values.len() > u8::MAX as usize {
            return Err(ProtocolError::TooLong(self.values.len()));
        }
        let mut out = Vec::with_capacity(6 + self.values.len() * 4);
        out.push(self.ch);
        out.extend_from_slice(&self.ts_ms.to_be_bytes());
        out.push(self.values.len() as u8);
        for v in &self.values {
            out.extend_from_slice(&v.to_be_bytes());
        }
        if 2 + out.len() > MAX_L2_FRAME {
            return Err(ProtocolError::TooLong(2 + out.len()));
        }
        Ok(out)
    }

    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        if payload.len() < 6 {
            return Err(ProtocolError::Truncated);
        }
        let ch = payload[0];
        let ts_ms = u32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]]);
        let cnt = payload[5] as usize;
        if payload.len() != 6 + cnt * 4 {
            return Err(ProtocolError::Truncated);
        }
        let mut values = Vec::with_capacity(cnt);
        for i in 0..cnt {
            let o = 6 + i * 4;
            values.push(f32::from_be_bytes([payload[o], payload[o + 1], payload[o + 2], payload[o + 3]]));
        }
        Ok(Self { ch, ts_ms, values })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_codes_match_frozen_table() {
        for (byte, code) in [
            (0, ResultCode::Accepted),
            (1, ResultCode::OutOfRange),
            (2, ResultCode::UnsupportedParam),
            (3, ResultCode::NotPersistable),
            (4, ResultCode::StateNotAllowed),
            (5, ResultCode::TypeMismatch),
            (6, ResultCode::InProgress),
            (7, ResultCode::FrameFormat),
            (8, ResultCode::UnknownCommand),
            (9, ResultCode::Busy),
        ] {
            assert_eq!(ResultCode::from_byte_or_busy(byte), code);
        }
        assert_eq!(ResultCode::from_byte_or_busy(0xAA), ResultCode::Busy);
        assert_eq!(ResultCode::Busy.error_code(), Some(errors::DEVICE_BUSY));
        assert_eq!(ResultCode::Accepted.error_code(), None);
    }

    #[test]
    fn request_response_and_device_frames_roundtrip() {
        let req = Frame::request(CMD_SET, 7, vec![1, 2, 3]).unwrap();
        let bytes = req.encode();
        assert_eq!(bytes, vec![CMD_SET, 7, 1, 2, 3]);
        assert_eq!(Frame::decode(&bytes).unwrap(), req);

        let resp = Frame::response(CMD_SET, 7, ResultCode::OutOfRange, vec![9]).unwrap();
        let bytes = resp.encode();
        assert_eq!(bytes, vec![CMD_SET | RESPONSE_FLAG, 7, 1, 9]);
        let decoded = Frame::decode(&bytes).unwrap();
        assert_eq!(decoded.kind, FrameKind::Response);
        assert_eq!(decoded.result, Some(ResultCode::OutOfRange));
        assert_eq!(decoded.seq, 7);

        let push = Frame::device(CMD_HEARTBEAT, encode_heartbeat(Heartbeat { state: 1 })).unwrap();
        let decoded = Frame::decode(&push.encode()).unwrap();
        assert_eq!(decoded.kind, FrameKind::DevicePush);
        assert_eq!(decoded.seq, 0);
    }

    #[test]
    fn invalid_frames_are_rejected() {
        assert_eq!(Frame::request(CMD_GET, 0, vec![]), Err(ProtocolError::SeqZero));
        assert_eq!(Frame::device(CMD_HEARTBEAT, vec![]).unwrap().seq, 0);
        assert_eq!(Frame::decode(&[0x55, 1]).unwrap_err(), ProtocolError::UnknownCommand(0x55));
        assert_eq!(Frame::decode(&[CMD_HELLO]).unwrap_err(), ProtocolError::TooShort);
        assert_eq!(Frame::decode(&[CMD_HELLO | RESPONSE_FLAG, 1]).unwrap_err(), ProtocolError::Truncated);
        assert_eq!(Frame::decode(&[CMD_HEARTBEAT, 1, 0]).unwrap_err(), ProtocolError::DeviceSeqNotZero);
        assert_eq!(Frame::decode(&[CMD_GET, 0]).unwrap_err(), ProtocolError::SeqZero);
        let too_long = vec![CMD_GET; MAX_L2_FRAME + 1];
        assert!(matches!(Frame::decode(&too_long), Err(ProtocolError::TooLong(_))));
    }

    #[test]
    fn seq_counter_wraps_without_zero() {
        let mut c = SeqCounter::default();
        let mut seen = Vec::new();
        for _ in 0..300 {
            seen.push(c.next_seq());
        }
        assert_eq!(seen[0], 1);
        assert_eq!(seen[254], 255);
        assert_eq!(seen[255], 1);
        assert!(!seen.contains(&0));
    }

    #[test]
    fn param_id_is_variable_length_ascii_up_to_16() {
        let id = ParamId::new("GYRO_BIAS_X").unwrap();
        let enc = encode_param_id(&id);
        assert_eq!(enc[0], 11);
        let mut pos = 0;
        assert_eq!(decode_param_id(&enc, &mut pos).unwrap(), id);
        assert_eq!(pos, enc.len());
        assert!(ParamId::new("").is_err());
        assert!(ParamId::new("A".repeat(17)).is_err());
        assert!(ParamId::new("BAD ID").is_err());
        assert!(ParamId::new("ok_lower_1").is_ok());
        assert!(matches!(decode_param_id(&[5, b'A'], &mut 0), Err(ProtocolError::Truncated)));
    }

    #[test]
    fn values_are_big_endian_type_plus_four_bytes() {
        assert_eq!(Value::Int16(-2).encode(), [0x02, 0xFF, 0xFF, 0xFF, 0xFE]);
        assert_eq!(Value::Uint16(0x1234).encode(), [0x05, 0x00, 0x00, 0x12, 0x34]);
        assert_eq!(Value::Int32(1).encode(), [0x03, 0x00, 0x00, 0x00, 0x01]);
        assert_eq!(Value::Uint32(0xDEADBEEF).encode(), [0x06, 0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(Value::Float32(1.0).encode(), [0x07, 0x3F, 0x80, 0x00, 0x00]);

        for value in [
            Value::Int8(-1),
            Value::Int16(-300),
            Value::Int32(70000),
            Value::Uint8(200),
            Value::Uint16(50000),
            Value::Uint32(4_000_000_000),
            Value::Float32(3.5),
        ] {
            let bytes = value.encode();
            let mut pos = 0;
            assert_eq!(Value::decode(&bytes, &mut pos).unwrap(), value);
        }

        assert_eq!(Value::decode(&[0x08, 0, 0, 0, 0], &mut 0).unwrap_err(), ProtocolError::BadValueType(8));
        assert_eq!(Value::decode(&[0x04, 0, 0, 1, 0], &mut 0).unwrap_err(), ProtocolError::ValueOutOfRange);
    }

    #[test]
    fn hello_is_25_bytes_and_ignores_trailing_extension_bytes() {
        let hello = HelloInfo {
            proto_ver: 1,
            state: 1,
            uid: [0x11; 12],
            fw_ver: 0x0102,
            pset_ver: 7,
            rate: 50,
        };
        let bytes = hello.encode_frame(3).unwrap().encode();
        assert_eq!(bytes.len(), HelloInfo::L2_LEN);
        assert_eq!(HelloInfo::decode(&Frame::decode(&bytes).unwrap()).unwrap(), hello);

        // A later minor revision may append bytes; they are ignored (2026-11-15 decision).
        let mut extended = bytes.clone();
        extended.extend_from_slice(&[0xAA, 0xBB]);
        let decoded = HelloInfo::decode(&Frame::decode(&extended).unwrap()).unwrap();
        assert_eq!(decoded, hello);
    }

    #[test]
    fn uid_hex_and_validity() {
        let uid = [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x10, 0x20, 0x30, 0x40];
        assert_eq!(uid_hex(&uid), "0123456789ABCDEF10203040");
        assert!(uid_is_valid(&uid));
        assert!(!uid_is_valid(&[0x00; 12]));
        assert!(!uid_is_valid(&[0xFF; 12]));
    }

    #[test]
    fn command_payload_helpers() {
        let id = ParamId::new("POS_KP").unwrap();
        let (parsed_id, value) = parse_set(&encode_set(&id, Value::Float32(2.5))).unwrap();
        assert_eq!(parsed_id, id);
        assert_eq!(value, Value::Float32(2.5));

        let item = ListItem { total: 3, index: 0, id: id.clone(), value: Value::Float32(1.0) };
        assert_eq!(parse_list_response(&encode_list_response(&item).unwrap()).unwrap(), item);
        assert_eq!(parse_list_request(&encode_list_request(2)).unwrap(), 2);

        assert_eq!(parse_report_rate(&encode_report_rate(20)).unwrap(), 20);
        assert_eq!(parse_pset_version(&encode_pset_version(9)).unwrap(), 9);
        assert_eq!(parse_state_report(&encode_state_report(StateReport { state: 3, reason: 0 })).unwrap(), StateReport { state: 3, reason: 0 });
        assert_eq!(parse_heartbeat(&encode_heartbeat(Heartbeat { state: 5 })).unwrap(), Heartbeat { state: 5 });
        assert_eq!(parse_ping_response(&encode_ping_response(1)).unwrap(), 1);
        assert_eq!(parse_calibration_done(&encode_calibration_done(CalibrationDone { result: ResultCode::Accepted, mask: 7 })).unwrap().mask, 7);

        let t = Telemetry { ch: 2, ts_ms: 1234, values: vec![0.5, -0.25, 1.0] };
        assert_eq!(Telemetry::decode(&t.encode().unwrap()).unwrap(), t);
        assert!(Telemetry::decode(&[2, 0, 0, 4, 0xD2, 2, 0, 0, 0, 0]).is_err(), "length must match cnt");
    }

    #[test]
    fn hello_rejects_non_accepted_or_wrong_length() {
        let frame = Frame::response(CMD_HELLO, 1, ResultCode::Busy, vec![]).unwrap();
        assert!(HelloInfo::decode(&frame).is_err());
        let frame = Frame::response(CMD_HELLO, 1, ResultCode::Accepted, vec![0; 5]).unwrap();
        assert!(HelloInfo::decode(&frame).is_err());
    }

    /// Golden frames confirmed on 2026-11-15 (also stored in `fixtures/golden_*.bin`).
    /// Layered on top of L1 so a CRC or COBS mismatch is caught here too.
    mod golden {
        use super::*;

        const HELLO_REQ: [u8; 6] = [0x05, 0x01, 0x01, 0x3E, 0x1F, 0x00];
        const HELLO_RESP: [u8; 29] = [
            0x03, 0x81, 0x01, 0x02, 0x01, 0x0E, 0x01, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A,
            0x1B, 0x1C, 0x02, 0x01, 0x01, 0x01, 0x05, 0x07, 0x32, 0xCA, 0xE1, 0x00,
        ];
        const SET_REQ: [u8; 18] = [
            0x11, 0x11, 0x02, 0x06, 0x50, 0x4F, 0x53, 0x5F, 0x4B, 0x50, 0x07, 0x40, 0x19, 0x99, 0x9A, 0x21, 0xEF,
            0x00,
        ];
        const SET_RESP: [u8; 19] = [
            0x03, 0x91, 0x02, 0x0F, 0x06, 0x50, 0x4F, 0x53, 0x5F, 0x4B, 0x50, 0x07, 0x40, 0x19, 0x99, 0x9A, 0xB3,
            0xB0, 0x00,
        ];

        fn wire(frame: Frame) -> Vec<u8> {
            framing::encode(&frame.encode()).expect("golden frame encodes")
        }

        /// Strip COBS/CRC from a golden wire sample and return the L2 bytes.
        fn l2(bytes: &[u8]) -> Vec<u8> {
            let mut deframer = framing::Deframer::new();
            let mut frames: Vec<_> = deframer.push(bytes).into_iter().collect();
            assert_eq!(frames.len(), 1, "golden sample must hold exactly one frame");
            frames.pop().unwrap().expect("golden frame decodes")
        }

        fn pos_kp() -> ParamId {
            ParamId::new("POS_KP").unwrap()
        }

        #[test]
        fn hello_request_matches_golden_bytes() {
            let frame = Frame::request(CMD_HELLO, 1, vec![]).unwrap();
            assert_eq!(wire(frame), HELLO_REQ);
        }

        #[test]
        fn hello_response_matches_golden_bytes() {
            let hello = HelloInfo {
                proto_ver: 0x0100,
                state: 1,
                uid: [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C],
                fw_ver: 1,
                pset_ver: 7,
                rate: 50,
            };
            let frame = hello.encode_frame(1).unwrap();
            assert_eq!(wire(frame), HELLO_RESP);
            assert_eq!(HelloInfo::decode(&Frame::decode(&l2(&HELLO_RESP)).unwrap()).unwrap(), hello);
            assert!(uid_is_valid(&hello.uid));
            assert_eq!(uid_hex(&hello.uid), "1112131415161718191A1B1C");
        }

        #[test]
        fn set_request_matches_golden_bytes() {
            let frame = Frame::request(CMD_SET, 2, encode_set(&pos_kp(), Value::Float32(2.4))).unwrap();
            assert_eq!(wire(frame), SET_REQ);
        }

        #[test]
        fn set_response_echoes_id_and_value_like_the_golden_frame() {
            let frame =
                Frame::response(CMD_SET, 2, ResultCode::Accepted, encode_set_response(&pos_kp(), Value::Float32(2.4)))
                    .unwrap();
            assert_eq!(wire(frame.clone()), SET_RESP);
            let (id, value) = parse_set_response(&Frame::decode(&l2(&SET_RESP)).unwrap()).unwrap();
            assert_eq!(id, pos_kp());
            assert_eq!(value, Value::Float32(2.4));
            assert_eq!(parse_set_response(&Frame::request(CMD_SET, 2, vec![]).unwrap()).unwrap_err(), ProtocolError::WrongFrame);
        }
    }
}