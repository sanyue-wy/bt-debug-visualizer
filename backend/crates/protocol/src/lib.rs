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

/// v1.3 action commands (appendix A §3, `RUN_DEBUG` firmware builds only).
pub const CMD_ESTOP: u8 = 0x31;
pub const CMD_MOTOR_CTRL: u8 = 0x32;
pub const CMD_SERVO_CTRL: u8 = 0x33;
pub const CMD_CHASSIS_MOVE: u8 = 0x34;

pub const CMD_STATE: u8 = 0x40;
pub const CMD_TELEMETRY: u8 = 0x41;
pub const CMD_HEARTBEAT: u8 = 0x42;
pub const CMD_CALIB_DONE: u8 = 0x43;

pub const fn is_host_command(cmd: u8) -> bool {
    matches!(
        cmd,
        CMD_HELLO
            | CMD_PING
            | CMD_GET
            | CMD_SET
            | CMD_LIST
            | CMD_SAVE
            | CMD_REPORT_RATE
            | CMD_PSET_VERSION
            | CMD_ZERO_CALIB
            | CMD_ESTOP
            | CMD_MOTOR_CTRL
            | CMD_SERVO_CTRL
            | CMD_CHASSIS_MOVE
    )
}

pub const fn is_device_command(cmd: u8) -> bool {
    matches!(cmd, CMD_STATE | CMD_TELEMETRY | CMD_HEARTBEAT | CMD_CALIB_DONE)
}

/// Non-idempotent commands: the host must send them with `max_attempts = 1`.
///
/// Single source of truth — [`is_v13_nonidempotent`] delegates here rather than keeping a
/// second list that can drift. `CMD_ESTOP` is deliberately **absent**: it is idempotent and
/// is re-sent on its own 100 ms × 5 schedule (appendix A v1.3 §3).
pub const fn is_action_command(cmd: u8) -> bool {
    matches!(cmd, CMD_SAVE | CMD_ZERO_CALIB) || is_v13_nonidempotent(cmd)
}

/// v1.3 motion commands introduced by appendix A §3.
pub const fn is_v13_motion_command(cmd: u8) -> bool {
    matches!(cmd, CMD_MOTOR_CTRL | CMD_SERVO_CTRL | CMD_CHASSIS_MOVE)
}

/// Non-idempotent v1.3 actions: the host must send them with `max_attempts = 1`, and a
/// timeout means "unconfirmed, may already have executed" rather than "not applied".
pub const fn is_v13_nonidempotent(cmd: u8) -> bool {
    is_v13_motion_command(cmd)
}

/// Capability bits (any one of them) that a command requires; `0` = no requirement.
///
/// A bit is advertised by the firmware only when the matching callback is registered
/// (appendix A v1.3 §1), so this is the device's own statement about what it can do.
pub const fn required_caps(cmd: u8) -> u32 {
    match cmd {
        CMD_ESTOP => CAP_ESTOP,
        CMD_MOTOR_CTRL => CAP_MOTOR_CTRL,
        CMD_SERVO_CTRL => CAP_SERVO_CTRL,
        CMD_CHASSIS_MOVE => CAP_CHASSIS_DIFF | CAP_CHASSIS_MECANUM,
        _ => 0,
    }
}

/// Fail-closed capability check for the v1.3 action commands.
///
/// [`is_host_command`] answers "is this a legal host→device command byte" — a framing
/// question. This answers "did *this* device say it can do it", and must be consulted at the
/// single send point before any `0x31..0x34` frame leaves the host:
///
/// * `caps` comes from the negotiated HELLO tail, never from a profile file;
/// * `caps = 0` (v1.2 firmware, or a rejected tail) denies every action command;
/// * v1.2 commands (no required bits) stay allowed, so the v1.2 feature set is unaffected.
pub const fn caps_allow(caps: u32, cmd: u8) -> bool {
    let need = required_caps(cmd);
    need == 0 || caps & need != 0
}

// ---------------------------------------------------------------------------
// Capability bitmap (appendix A §1)
// ---------------------------------------------------------------------------

pub const CAP_ESTOP: u32 = 0x0001;
pub const CAP_MOTOR_CTRL: u32 = 0x0002;
pub const CAP_SERVO_CTRL: u32 = 0x0004;
pub const CAP_CHASSIS_DIFF: u32 = 0x0008;
pub const CAP_CHASSIS_MECANUM: u32 = 0x0010;
pub const CAP_IMU_GYRO: u32 = 0x0020;
pub const CAP_LIFT_AXIS: u32 = 0x0040;

/// Highest `proto_ver` whose HELLO response carries the caps/model tail.
pub const PROTO_VER_V1_3: u16 = 0x0103;

/// Maximum accepted `device_model` length on the wire.
pub const MAX_DEVICE_MODEL_LEN: usize = 32;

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
    #[error("1007 device_model must be 0..=32 visible ASCII bytes")]
    BadDeviceModel,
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

    /// v1.3 tail header: `caps(u32 BE) | model_len(u8)`.
    pub const TAIL_HEADER_LEN: usize = 5;

    /// Decode the v1.2 fields **and** the optional v1.3 tail.
    ///
    /// The base fields follow the v1.2 rules byte for byte. The tail is purely
    /// additive: a missing or malformed tail never fails the connection, it
    /// yields [`HelloCaps::default()`] (`caps = 0`, empty model) plus a
    /// [`HelloTailWarning`] for the caller to log (appendix A §1).
    pub fn decode_with_tail(frame: &Frame) -> Result<(Self, HelloCaps), ProtocolError> {
        let base = Self::decode(frame)?;
        let tail = Self::parse_tail(&base, &frame.payload);
        Ok((base, tail))
    }

    /// Parse just the tail of an already-decoded HELLO response payload.
    pub fn parse_tail(base: &HelloInfo, payload: &[u8]) -> HelloCaps {
        if base.proto_ver < PROTO_VER_V1_3 {
            return HelloCaps { warning: Some(HelloTailWarning::NotV13), ..HelloCaps::default() };
        }
        let tail = payload.get(Self::PAYLOAD_LEN..).unwrap_or(&[]);
        if tail.is_empty() {
            return HelloCaps { warning: Some(HelloTailWarning::Absent), ..HelloCaps::default() };
        }
        if tail.len() < Self::TAIL_HEADER_LEN {
            return HelloCaps {
                warning: Some(HelloTailWarning::Truncated { remaining: tail.len(), model_len: 0 }),
                ..HelloCaps::default()
            };
        }
        let caps = u32::from_be_bytes([tail[0], tail[1], tail[2], tail[3]]);
        let model_len = tail[4] as usize;
        if model_len > MAX_DEVICE_MODEL_LEN {
            return HelloCaps {
                warning: Some(HelloTailWarning::ModelLenTooLong(tail[4])),
                ..HelloCaps::default()
            };
        }
        let model = &tail[Self::TAIL_HEADER_LEN..];
        if model.len() < model_len {
            return HelloCaps {
                warning: Some(HelloTailWarning::Truncated { remaining: model.len(), model_len: tail[4] }),
                ..HelloCaps::default()
            };
        }
        let raw = &model[..model_len];
        if let Some(bad) = raw.iter().copied().find(|b| !(0x20..=0x7E).contains(b)) {
            return HelloCaps { warning: Some(HelloTailWarning::NonVisibleAscii(bad)), ..HelloCaps::default() };
        }
        HelloCaps { caps, device_model: String::from_utf8(raw.to_vec()).unwrap_or_default(), warning: None }
    }

    /// Encode a v1.3 HELLO response: the 22 v1.2 payload bytes plus the tail.
    pub fn encode_frame_with_tail(&self, seq: u8, tail: &HelloCaps) -> Result<Frame, ProtocolError> {
        if tail.device_model.len() > MAX_DEVICE_MODEL_LEN {
            return Err(ProtocolError::BadDeviceModel);
        }
        if tail.device_model.bytes().any(|b| !(0x20..=0x7E).contains(&b)) {
            return Err(ProtocolError::BadDeviceModel);
        }
        let mut payload = Vec::with_capacity(Self::PAYLOAD_LEN + Self::TAIL_HEADER_LEN + tail.device_model.len());
        payload.extend_from_slice(&self.proto_ver.to_be_bytes());
        payload.push(self.state);
        payload.extend_from_slice(&self.uid);
        payload.extend_from_slice(&self.fw_ver.to_be_bytes());
        payload.extend_from_slice(&self.pset_ver.to_be_bytes());
        payload.push(self.rate);
        payload.extend_from_slice(&tail.caps.to_be_bytes());
        payload.push(tail.device_model.len() as u8);
        payload.extend_from_slice(tail.device_model.as_bytes());
        Frame::response(CMD_HELLO, seq, ResultCode::Accepted, payload)
    }
}

/// v1.3 HELLO tail: `caps(u32 BE) | model_len(u8) | device_model_ascii`.
///
/// `Default` is the v1.2 fallback (`caps = 0`, no model), which is exactly what
/// a missing or malformed tail decodes to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HelloCaps {
    pub caps: u32,
    pub device_model: String,
    /// `Some` when the tail was absent or malformed and the fallback was used.
    pub warning: Option<HelloTailWarning>,
}

impl HelloCaps {
    pub fn supports(&self, cap: u32) -> bool {
        self.caps & cap != 0
    }

    /// `true` when this device advertised `cmd`; see [`caps_allow`].
    pub const fn supports_command(&self, cmd: u8) -> bool {
        caps_allow(self.caps, cmd)
    }

    /// `true` when the tail decoded (nothing was rejected).
    pub fn has_tail(&self) -> bool {
        self.warning.is_none()
    }

    /// `true` when no caps/model tail was usable — the host must stay on the
    /// `generic_v1_2` profile.
    ///
    /// Derived from the **data**, not just from `warning`, so the fail-closed direction is
    /// unrepresentable: an empty bitmap *and* an empty model is a fallback even if some caller
    /// built the value with `HelloCaps::default()` (which carries no warning). This matches
    /// `pdef::ActiveProfile::is_generic`.
    pub fn is_fallback(&self) -> bool {
        self.warning.is_some() || (self.caps == 0 && self.device_model.is_empty())
    }
}

/// Reason a v1.3 HELLO tail was rejected; the connection is never refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelloTailWarning {
    /// `proto_ver < 0x0103`: the device predates the tail.
    NotV13,
    /// `proto_ver >= 0x0103` but no tail bytes were sent.
    Absent,
    /// `model_len > 32`.
    ModelLenTooLong(u8),
    /// Fewer than `5 + model_len` tail bytes; `remaining` is what arrived.
    Truncated { remaining: usize, model_len: u8 },
    /// `device_model` contained a byte outside `0x20..=0x7E`.
    NonVisibleAscii(u8),
}

impl fmt::Display for HelloTailWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotV13 => write!(f, "proto_ver < 0x0103, no caps tail"),
            Self::Absent => write!(f, "caps tail absent"),
            Self::ModelLenTooLong(len) => write!(f, "model_len {len} > {MAX_DEVICE_MODEL_LEN}"),
            Self::Truncated { remaining, model_len } => {
                write!(f, "caps tail truncated: {remaining} B left, need 5 + {model_len}")
            }
            Self::NonVisibleAscii(b) => write!(f, "device_model has non-visible ASCII byte 0x{b:02X}"),
        }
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

// ---------------------------------------------------------------------------
// v1.3 action commands (appendix A §3), telemetry channels (§4), reasons (§2)
// ---------------------------------------------------------------------------

/// `CMD_ESTOP (0x31)`: request payload is empty, response is `result` only.
pub fn encode_estop() -> Vec<u8> {
    Vec::new()
}

/// `CMD_MOTOR_CTRL (0x32)` request: `motor_id(1) | mode(1) | target(f32 BE) | timeout_ms(u16 BE)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotorCtrl {
    pub motor_id: u8,
    pub mode: u8,
    pub target: f32,
    pub timeout_ms: u16,
}

pub const MOTOR_CTRL_LEN: usize = 8;
pub const MOTOR_CTRL_RESP_LEN: usize = 2;

/// `motor_id` 0..=3 are the logical wheels, `4` is the lift axis (Example_Car).
pub const MOTOR_ID_WHEEL_FIRST: u8 = 0;
pub const MOTOR_ID_WHEEL_LAST: u8 = 3;
pub const MOTOR_ID_LIFT: u8 = 4;

/// `mode`: 0 stop, 1 speed (mm/s), 2 position (mm), 3 open-loop (%).
/// Wheels accept `0/1/3` (`2` answers `OutOfRange`); the lift accepts **`0/2` only** — its `1/3`
/// are answered `2 (Unsupported)`, so a lift identification bump in speed mode cannot run (see
/// `session::autotune::identification_mode`). What a motor accepts is declared per motor in the
/// profile's `modes`; this is the `Example_Car` truth the sample profile encodes.
///
/// **This is the firmware's behaviour, not what the frozen protocol says**: the appendix declares
/// the lift accepts `0/1/2/3` (plus a "homed-only-downward" gate and `0x11`/`0x12` runtime
/// protections the firmware does not implement). The host follows the firmware — sending a mode
/// the device answers `Unsupported` is the bug — and the deviation is recorded for adjudication
/// in `docs/appendix-a-draft.md` {"上位机对表备注"}.
/// For the **`0x34`** chassis command the mode bytes mean something else entirely (`2` is turn in
/// place, in deg) — do not carry this table across commands.
pub const MOTOR_MODE_STOP: u8 = 0;
pub const MOTOR_MODE_SPEED: u8 = 1;
pub const MOTOR_MODE_POSITION: u8 = 2;
pub const MOTOR_MODE_OPEN_LOOP: u8 = 3;

pub fn encode_motor_ctrl(req: MotorCtrl) -> Vec<u8> {
    let mut out = Vec::with_capacity(MOTOR_CTRL_LEN);
    out.push(req.motor_id);
    out.push(req.mode);
    out.extend_from_slice(&req.target.to_bits().to_be_bytes());
    out.extend_from_slice(&req.timeout_ms.to_be_bytes());
    out
}

pub fn parse_motor_ctrl(payload: &[u8]) -> Result<MotorCtrl, ProtocolError> {
    let b = payload_prefix(payload, MOTOR_CTRL_LEN)?;
    Ok(MotorCtrl {
        motor_id: b[0],
        mode: b[1],
        target: f32::from_bits(u32::from_be_bytes([b[2], b[3], b[4], b[5]])),
        timeout_ms: u16::from_be_bytes([b[6], b[7]]),
    })
}

/// `CMD_MOTOR_CTRL` response payload (after the result byte): `motor_id(1) | mode(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MotorCtrlAck {
    pub motor_id: u8,
    pub mode: u8,
}

pub fn encode_motor_ctrl_response(ack: MotorCtrlAck) -> Vec<u8> {
    vec![ack.motor_id, ack.mode]
}

pub fn parse_motor_ctrl_response(payload: &[u8]) -> Result<MotorCtrlAck, ProtocolError> {
    let b = payload_prefix(payload, MOTOR_CTRL_RESP_LEN)?;
    Ok(MotorCtrlAck { motor_id: b[0], mode: b[1] })
}

/// `CMD_SERVO_CTRL (0x33)` request: `servo_id(1) | angle_deg(f32 BE) | duration_ms(u16 BE)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ServoCtrl {
    pub servo_id: u8,
    pub angle_deg: f32,
    pub duration_ms: u16,
}

pub const SERVO_CTRL_LEN: usize = 7;
pub const SERVO_CTRL_RESP_LEN: usize = 5;

/// `servo_id = 0` is the bucket servo on Example_Car.
pub const SERVO_ID_BUCKET: u8 = 0;

pub fn encode_servo_ctrl(req: ServoCtrl) -> Vec<u8> {
    let mut out = Vec::with_capacity(SERVO_CTRL_LEN);
    out.push(req.servo_id);
    out.extend_from_slice(&req.angle_deg.to_bits().to_be_bytes());
    out.extend_from_slice(&req.duration_ms.to_be_bytes());
    out
}

pub fn parse_servo_ctrl(payload: &[u8]) -> Result<ServoCtrl, ProtocolError> {
    let b = payload_prefix(payload, SERVO_CTRL_LEN)?;
    Ok(ServoCtrl {
        servo_id: b[0],
        angle_deg: f32::from_bits(u32::from_be_bytes([b[1], b[2], b[3], b[4]])),
        duration_ms: u16::from_be_bytes([b[5], b[6]]),
    })
}

/// `CMD_SERVO_CTRL` response payload: `servo_id(1) | clamped_deg(f32 BE)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ServoCtrlAck {
    pub servo_id: u8,
    /// Angle actually applied after the safety clamp — the UI must mirror this,
    /// not the requested value.
    pub clamped_deg: f32,
}

pub fn encode_servo_ctrl_response(ack: ServoCtrlAck) -> Vec<u8> {
    let mut out = Vec::with_capacity(SERVO_CTRL_RESP_LEN);
    out.push(ack.servo_id);
    out.extend_from_slice(&ack.clamped_deg.to_bits().to_be_bytes());
    out
}

pub fn parse_servo_ctrl_response(payload: &[u8]) -> Result<ServoCtrlAck, ProtocolError> {
    let b = payload_prefix(payload, SERVO_CTRL_RESP_LEN)?;
    Ok(ServoCtrlAck {
        servo_id: b[0],
        clamped_deg: f32::from_bits(u32::from_be_bytes([b[1], b[2], b[3], b[4]])),
    })
}

/// `CMD_CHASSIS_MOVE (0x34)` request: `mode(1) | value(f32 BE) | speed(f32 BE) | timeout_ms(u16 BE)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChassisMove {
    pub mode: u8,
    pub value: f32,
    pub speed: f32,
    pub timeout_ms: u16,
}

pub const CHASSIS_MOVE_LEN: usize = 11;
pub const CHASSIS_MOVE_RESP_LEN: usize = 1;

/// `mode`: 0 stop, 1 forward/backward (mm), 2 turn in place (deg), 3 strafe.
pub const CHASSIS_MODE_STOP: u8 = 0;
pub const CHASSIS_MODE_FORWARD: u8 = 1;
pub const CHASSIS_MODE_TURN: u8 = 2;
pub const CHASSIS_MODE_STRAFE: u8 = 3;

pub fn encode_chassis_move(req: ChassisMove) -> Vec<u8> {
    let mut out = Vec::with_capacity(CHASSIS_MOVE_LEN);
    out.push(req.mode);
    out.extend_from_slice(&req.value.to_bits().to_be_bytes());
    out.extend_from_slice(&req.speed.to_bits().to_be_bytes());
    out.extend_from_slice(&req.timeout_ms.to_be_bytes());
    out
}

pub fn parse_chassis_move(payload: &[u8]) -> Result<ChassisMove, ProtocolError> {
    let b = payload_prefix(payload, CHASSIS_MOVE_LEN)?;
    Ok(ChassisMove {
        mode: b[0],
        value: f32::from_bits(u32::from_be_bytes([b[1], b[2], b[3], b[4]])),
        speed: f32::from_bits(u32::from_be_bytes([b[5], b[6], b[7], b[8]])),
        timeout_ms: u16::from_be_bytes([b[9], b[10]]),
    })
}

/// `CMD_CHASSIS_MOVE` response payload: `mode(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChassisMoveAck {
    pub mode: u8,
}

pub fn encode_chassis_move_response(ack: ChassisMoveAck) -> Vec<u8> {
    vec![ack.mode]
}

pub fn parse_chassis_move_response(payload: &[u8]) -> Result<ChassisMoveAck, ProtocolError> {
    let b = payload_prefix(payload, CHASSIS_MOVE_RESP_LEN)?;
    Ok(ChassisMoveAck { mode: b[0] })
}

/// `CMD_ESTOP (0x31)` response payload: the result byte only, nothing after it.
pub fn parse_estop_response(payload: &[u8]) -> Result<(), ProtocolError> {
    if payload.is_empty() { Ok(()) } else { Err(ProtocolError::Truncated) }
}

/// v1.3 telemetry channels carried by `CMD_TELEMETRY (0x41)` (appendix A §4).
pub const TELEM_CH_DIAG: u8 = 0x10;
pub const TELEM_CH_MOTOR: u8 = 0x11;
pub const TELEM_CH_SERVO: u8 = 0x12;

/// `ch = 0x10`: `[odom_x_mm, odom_y_mm, yaw_deg, measured_v_mmps,
/// at8236_total_frames, at8236_cmd_busy, tx_drops]`.
///
/// `yaw_deg` is encoder-odometry heading, not an IMU angle; the three counters
/// arrive mod 2^24 (see [`wrap_counter`]).
pub const TELEM_CH_DIAG_VALUES: usize = 7;
/// `ch = 0x11`: `[motor_id, target, measured, output_pct, encoder_count]`.
pub const TELEM_CH_MOTOR_VALUES: usize = 5;
/// `ch = 0x12`: `[servo_cur_deg, servo_tgt_deg, lift_pos_mm, lift_tgt_mm]`.
pub const TELEM_CH_SERVO_VALUES: usize = 4;

/// Counters are sent mod `2^24` so they stay exact in `f32` (appendix A §4).
pub const COUNTER_WRAP: u32 = 1 << 24;

/// Wrap a free-running counter into the wire representation: `val & 0x00FFFFFF`.
pub fn wrap_counter(raw: u32) -> f32 {
    (raw & (COUNTER_WRAP - 1)) as f32
}

/// Smallest forward delta between two mod-2^24 counters (the host must unwrap).
pub fn counter_delta(prev: f32, now: f32) -> f32 {
    let d = now - prev;
    if d < 0.0 { d + COUNTER_WRAP as f32 } else { d }
}

/// `CMD_STATE (0x40)` state bytes referenced by the v1.3 reason table.
pub const DEVICE_STATE_IDLE: u8 = 1;
pub const DEVICE_STATE_FAULT: u8 = 6;

/// Device `reason` codes for `CMD_STATE (0x40)` (appendix A §2).
///
/// `0x02` is our own ESTOP, `0x07` the host-link watchdog, `0x08` the physical
/// PB12 button; `0x10..0x12` are faults.
pub const REASON_HOST_ESTOP: u8 = 0x02;
pub const REASON_LINK_WATCHDOG: u8 = 0x07;
pub const REASON_LOCAL_ESTOP: u8 = 0x08;
pub const REASON_NO_ENCODER_FB: u8 = 0x10;
pub const REASON_LIFT_STALL: u8 = 0x11;
pub const REASON_LIFT_SOFT_LIMIT: u8 = 0x12;

/// Reserved frame length of a `CMD_ESTOP` request, for asserting the empty payload.
pub const ESTOP_LEN: usize = 0;

fn payload_prefix(payload: &[u8], len: usize) -> Result<&[u8], ProtocolError> {
    payload.get(..len).ok_or(ProtocolError::Truncated)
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

    /// v1.3 samples copied from the firmware's `docs/v13_golden_frames.json`
    /// (`source_tag = btdbg-sdk-ready`). The wires are byte-for-byte firmware
    /// output, CRC included, so any encoder drift fails here.
    mod v13_golden {
        use super::*;

        fn wire(frame: &Frame) -> Vec<u8> {
            framing::encode(&frame.encode()).expect("golden frame encodes")
        }

        /// Strip COBS/CRC from a golden wire sample and return the L2 bytes.
        fn l2(bytes: &[u8]) -> Vec<u8> {
            let mut deframer = framing::Deframer::new();
            let mut frames: Vec<_> = deframer.push(bytes).into_iter().collect();
            assert_eq!(frames.len(), 1, "golden sample must hold exactly one frame");
            frames.pop().unwrap().expect("golden frame decodes")
        }

        fn from_hex(s: &str) -> Vec<u8> {
            (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect()
        }

        // 0x31 ESTOP ---------------------------------------------------------
        const ESTOP_REQ: &str = "0531020be900";
        const ESTOP_RESP: &str = "03b10203633100";

        #[test]
        fn estop_frames_match_golden_bytes() {
            let req = Frame::request(CMD_ESTOP, 2, encode_estop()).unwrap();
            assert_eq!(wire(&req), from_hex(ESTOP_REQ));
            assert_eq!(l2(&from_hex(ESTOP_REQ)), req.encode());

            let resp = Frame::response(CMD_ESTOP, 2, ResultCode::Accepted, vec![]).unwrap();
            assert_eq!(wire(&resp), from_hex(ESTOP_RESP));
            let decoded = Frame::decode(&l2(&from_hex(ESTOP_RESP))).unwrap();
            assert_eq!(decoded.result, Some(ResultCode::Accepted));
            assert_eq!(parse_estop_response(&decoded.payload), Ok(()));
        }

        // 0x32 MOTOR_CTRL ----------------------------------------------------
        const MOTOR_REQ: &str = "033203040142c8010503e8febd00";
        const MOTOR_RESP: &str = "03b203010401f04c00";
        const ERR_RANGE_RESP: &str = "08b206010901c1a100";

        #[test]
        fn motor_ctrl_frames_match_golden_bytes() {
            let req = MotorCtrl { motor_id: 0, mode: 1, target: 100.0, timeout_ms: 1000 };
            let frame = Frame::request(CMD_MOTOR_CTRL, 3, encode_motor_ctrl(req)).unwrap();
            assert_eq!(wire(&frame), from_hex(MOTOR_REQ));
            assert_eq!(parse_motor_ctrl(&frame.payload).unwrap(), req);

            let ack = MotorCtrlAck { motor_id: 0, mode: 1 };
            let frame = Frame::response(CMD_MOTOR_CTRL, 3, ResultCode::Accepted, encode_motor_ctrl_response(ack)).unwrap();
            assert_eq!(wire(&frame), from_hex(MOTOR_RESP));
            let decoded = Frame::decode(&l2(&from_hex(MOTOR_RESP))).unwrap();
            assert_eq!(parse_motor_ctrl_response(&decoded.payload).unwrap(), ack);
        }

        /// `OutOfRange` still carries `motor_id | mode`, so the error text can
        /// name the offending motor.
        #[test]
        fn motor_ctrl_out_of_range_keeps_the_echoed_id() {
            let frame = Frame::response(
                CMD_MOTOR_CTRL,
                6,
                ResultCode::OutOfRange,
                encode_motor_ctrl_response(MotorCtrlAck { motor_id: 9, mode: 1 }),
            )
            .unwrap();
            assert_eq!(wire(&frame), from_hex(ERR_RANGE_RESP));
            let decoded = Frame::decode(&l2(&from_hex(ERR_RANGE_RESP))).unwrap();
            assert_eq!(decoded.result, Some(ResultCode::OutOfRange));
            assert_eq!(parse_motor_ctrl_response(&decoded.payload).unwrap().motor_id, 9);
        }

        /// Unknown-command replies use `cmd = 0x7F`, which is not a host
        /// command: they only ever arrive from the device, so this checks the
        /// L1 layer still round-trips the exact bytes.
        #[test]
        fn unknown_command_reply_passes_through_l1_unchanged() {
            let raw = l2(&from_hex("06ff07081b6000"));
            assert_eq!(raw, vec![0xFF, 0x07, 0x08]);
            assert_eq!(framing::encode(&raw).unwrap(), from_hex("06ff07081b6000"));
            assert!(Frame::decode(&raw).is_err(), "0x7F is not a host command");
        }

        // 0x33 SERVO_CTRL ----------------------------------------------------
        const SERVO_REQ: &str = "033304034307010101030d7d00";
        const SERVO_RESP: &str = "03b304010343070102f30100";

        #[test]
        fn servo_ctrl_frames_match_golden_bytes() {
            let req = ServoCtrl { servo_id: SERVO_ID_BUCKET, angle_deg: 135.0, duration_ms: 0 };
            let frame = Frame::request(CMD_SERVO_CTRL, 4, encode_servo_ctrl(req)).unwrap();
            assert_eq!(wire(&frame), from_hex(SERVO_REQ));
            assert_eq!(parse_servo_ctrl(&frame.payload).unwrap(), req);

            let ack = ServoCtrlAck { servo_id: 0, clamped_deg: 135.0 };
            let frame = Frame::response(CMD_SERVO_CTRL, 4, ResultCode::Accepted, encode_servo_ctrl_response(ack)).unwrap();
            assert_eq!(wire(&frame), from_hex(SERVO_RESP));
            let decoded = Frame::decode(&l2(&from_hex(SERVO_RESP))).unwrap();
            assert_eq!(parse_servo_ctrl_response(&decoded.payload).unwrap(), ack);
        }

        // 0x34 CHASSIS_MOVE --------------------------------------------------
        const CHASSIS_REQ: &str = "06340501434801034316010503e8313c00";
        const CHASSIS_RESP: &str = "03b4050401443100";

        #[test]
        fn chassis_move_frames_match_golden_bytes() {
            let req = ChassisMove { mode: CHASSIS_MODE_FORWARD, value: 200.0, speed: 150.0, timeout_ms: 1000 };
            let frame = Frame::request(CMD_CHASSIS_MOVE, 5, encode_chassis_move(req)).unwrap();
            assert_eq!(wire(&frame), from_hex(CHASSIS_REQ));
            assert_eq!(parse_chassis_move(&frame.payload).unwrap(), req);

            let ack = ChassisMoveAck { mode: 1 };
            let frame = Frame::response(CMD_CHASSIS_MOVE, 5, ResultCode::Accepted, encode_chassis_move_response(ack)).unwrap();
            assert_eq!(wire(&frame), from_hex(CHASSIS_RESP));
            assert_eq!(parse_chassis_move_response(&Frame::decode(&l2(&from_hex(CHASSIS_RESP))).unwrap().payload).unwrap(), ack);
        }

        // 0x40 STATE pushes with the v1.3 reason codes ------------------------
        #[test]
        fn v13_state_reason_frames_match_golden_bytes() {
            // (golden wire, state, reason)
            let cases: [(&str, u8, u8); 6] = [
                ("0240050102f92f00", DEVICE_STATE_IDLE, REASON_HOST_ESTOP),
                ("0240050107a98a00", DEVICE_STATE_IDLE, REASON_LINK_WATCHDOG),
                ("0240050108586500", DEVICE_STATE_IDLE, REASON_LOCAL_ESTOP),
                ("024005061052cb00", DEVICE_STATE_FAULT, REASON_NO_ENCODER_FB),
                ("024005061142ea00", DEVICE_STATE_FAULT, REASON_LIFT_STALL),
                ("0240050612728900", DEVICE_STATE_FAULT, REASON_LIFT_SOFT_LIMIT),
            ];
            for (expected, state, reason) in cases {
                let report = StateReport { state, reason };
                let frame = Frame::device(CMD_STATE, encode_state_report(report)).unwrap();
                assert_eq!(wire(&frame), from_hex(expected), "state {state} reason 0x{reason:02X}");
                let decoded = Frame::decode(&l2(&from_hex(expected))).unwrap();
                assert_eq!(parse_state_report(&decoded.payload).unwrap(), report);
            }
        }

        // 0x41 TELEMETRY on the v1.3 channels ---------------------------------
        #[test]
        fn v13_telemetry_channels_match_golden_bytes() {
            let cases: [(&str, Telemetry); 3] = [
                (
                    "02410210010603e8073f80010240010103404001034080010340a0010340c0010340e00103ce8500",
                    Telemetry { ch: TELEM_CH_DIAG, ts_ms: 1000, values: vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0] },
                ),
                (
                    "02410211010403e8050101010342c8010342c60103414801034220010339c600",
                    Telemetry { ch: TELEM_CH_MOTOR, ts_ms: 1000, values: vec![0.0, 100.0, 99.0, 12.5, 40.0] },
                ),
                (
                    "02410212010603e804430701034307010341200103412001032a2100",
                    Telemetry { ch: TELEM_CH_SERVO, ts_ms: 1000, values: vec![135.0, 135.0, 10.0, 10.0] },
                ),
            ];
            for (expected, telem) in cases {
                assert_eq!(telem.values.len(), expected_value_count(telem.ch), "ch 0x{:02X}", telem.ch);
                let frame = Frame::device(CMD_TELEMETRY, telem.encode().unwrap()).unwrap();
                assert_eq!(wire(&frame), from_hex(expected), "ch 0x{:02X}", telem.ch);
                let decoded = Frame::decode(&l2(&from_hex(expected))).unwrap();
                assert_eq!(Telemetry::decode(&decoded.payload).unwrap(), telem);
            }
        }

        fn expected_value_count(ch: u8) -> usize {
            match ch {
                TELEM_CH_DIAG => TELEM_CH_DIAG_VALUES,
                TELEM_CH_MOTOR => TELEM_CH_MOTOR_VALUES,
                TELEM_CH_SERVO => TELEM_CH_SERVO_VALUES,
                other => panic!("unexpected v1.3 channel 0x{other:02X}"),
            }
        }

        // HELLO v1.3 tail -----------------------------------------------------
        const HELLO_V13: &str = "038101100103011112131415161718191a1b1c020101040103320101194f146578616d706c655f6361725f7761726d616e3339272600";

        #[test]
        fn hello_v13_tail_matches_golden_bytes() {
            let info = HelloInfo {
                proto_ver: PROTO_VER_V1_3,
                state: 1,
                uid: [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C],
                fw_ver: 1,
                pset_ver: 0x0103,
                rate: 50,
            };
            let caps = HelloCaps { caps: 0x0000_004F, device_model: "example_car_warman39".into(), warning: None };
            let frame = info.encode_frame_with_tail(1, &caps).unwrap();
            assert_eq!(wire(&frame), from_hex(HELLO_V13));

            let decoded = Frame::decode(&l2(&from_hex(HELLO_V13))).unwrap();
            let (base, tail) = HelloInfo::decode_with_tail(&decoded).unwrap();
            assert_eq!(base, info);
            assert_eq!(tail, caps);
            assert_eq!(tail.caps, CAP_ESTOP | CAP_MOTOR_CTRL | CAP_SERVO_CTRL | CAP_CHASSIS_DIFF | CAP_LIFT_AXIS);
            assert!(tail.supports(CAP_ESTOP) && tail.supports(CAP_LIFT_AXIS));
            assert!(!tail.supports(CAP_IMU_GYRO), "Example_Car has no gyro");
            assert!(!tail.is_fallback());
        }

        /// Any absent or malformed tail degrades to `generic_v1_2`; the host
        /// never refuses the link (appendix A §1).
        #[test]
        fn hello_tail_malformed_falls_back_without_refusing() {
            let v12 = HelloInfo {
                proto_ver: 0x0100,
                state: 1,
                uid: [0x22; 12],
                fw_ver: 2,
                pset_ver: 7,
                rate: 50,
            };
            let tail_of = |proto_ver: u16, extra: &[u8]| {
                let mut info = v12.clone();
                info.proto_ver = proto_ver;
                let mut payload = info.encode_frame(1).unwrap().payload;
                payload.extend_from_slice(extra);
                HelloInfo::parse_tail(&info, &payload)
            };

            let generic = HelloCaps::default();
            assert_eq!(generic.caps, 0);
            assert!(generic.device_model.is_empty());

            // proto_ver < 0x0103 with no tail.
            let got = tail_of(0x0100, &[]);
            assert_eq!((got.caps, &got.device_model[..]), (0, ""));
            assert_eq!(got.warning, Some(HelloTailWarning::NotV13));

            // v1.3 but the tail never arrived.
            let got = tail_of(PROTO_VER_V1_3, &[]);
            assert_eq!(got.warning, Some(HelloTailWarning::Absent));

            // v1.3 with a partial header (3 of 5 bytes).
            let got = tail_of(PROTO_VER_V1_3, &[0x00, 0x00, 0x4F]);
            assert_eq!(got.warning, Some(HelloTailWarning::Truncated { remaining: 3, model_len: 0 }));

            // model_len > 32.
            let mut extra = vec![0x00, 0x00, 0x00, 0x4F, 33];
            extra.extend_from_slice(&[b'a'; 33]);
            let got = tail_of(PROTO_VER_V1_3, &extra);
            assert_eq!(got, HelloCaps { warning: Some(HelloTailWarning::ModelLenTooLong(33)), ..generic.clone() });

            // remaining < 5 + model_len.
            let got = tail_of(PROTO_VER_V1_3, &[0x00, 0x00, 0x00, 0x4F, 5, b'a', b'b', b'c']);
            assert_eq!(got.warning, Some(HelloTailWarning::Truncated { remaining: 3, model_len: 5 }));

            // Non-visible ASCII inside the model.
            let got = tail_of(PROTO_VER_V1_3, &[0x00, 0x00, 0x00, 0x4F, 3, b'a', 0x1F, b'c']);
            assert_eq!(got.warning, Some(HelloTailWarning::NonVisibleAscii(0x1F)));

            // Every fallback keeps the v1.2 fields decodable and the link open.
            for proto_ver in [0x0100u16, PROTO_VER_V1_3] {
                let mut info = v12.clone();
                info.proto_ver = proto_ver;
                let frame = info.encode_frame(1).unwrap();
                assert_eq!(HelloInfo::decode(&frame).unwrap(), info);
                assert!(HelloInfo::decode_with_tail(&frame).unwrap().1.is_fallback());
            }
            assert_eq!(HelloTailWarning::NotV13.to_string(), "proto_ver < 0x0103, no caps tail");
        }

        #[test]
        fn v13_commands_are_host_commands_and_actions_are_not_retried() {
            for cmd in [CMD_ESTOP, CMD_MOTOR_CTRL, CMD_SERVO_CTRL, CMD_CHASSIS_MOVE] {
                assert!(is_host_command(cmd), "0x{cmd:02X} must be a host command");
                assert!(Frame::request(cmd, 1, vec![]).is_ok());
                assert!(!is_device_command(cmd));
            }
            assert!(is_v13_motion_command(CMD_MOTOR_CTRL));
            assert!(is_v13_nonidempotent(CMD_SERVO_CTRL));
            assert!(!is_v13_nonidempotent(CMD_ESTOP), "ESTOP is idempotent and may be re-sent");
            assert!(!is_host_command(0x7F));

            // One source of truth for the retry class: the motion commands are actions,
            // ESTOP is not (it has its own 100 ms × 5 re-send schedule).
            for cmd in [CMD_MOTOR_CTRL, CMD_SERVO_CTRL, CMD_CHASSIS_MOVE] {
                assert!(is_action_command(cmd), "0x{cmd:02X} must be an Action (max_attempts = 1)");
                assert_eq!(is_action_command(cmd), is_v13_nonidempotent(cmd));
            }
            assert!(!is_action_command(CMD_ESTOP));
            assert!(is_action_command(CMD_SAVE) && is_action_command(CMD_ZERO_CALIB));
        }

        #[test]
        fn motion_commands_need_the_capability_bit_from_hello() {
            assert_eq!(required_caps(CMD_ESTOP), CAP_ESTOP);
            assert_eq!(required_caps(CMD_MOTOR_CTRL), CAP_MOTOR_CTRL);
            assert_eq!(required_caps(CMD_SERVO_CTRL), CAP_SERVO_CTRL);
            assert_eq!(required_caps(CMD_CHASSIS_MOVE), CAP_CHASSIS_DIFF | CAP_CHASSIS_MECANUM);
            assert_eq!(required_caps(CMD_SET), 0, "v1.2 commands carry no requirement");

            // v1.2 firmware, or a rejected tail: nothing motion-related may be sent.
            for cmd in [CMD_ESTOP, CMD_MOTOR_CTRL, CMD_SERVO_CTRL, CMD_CHASSIS_MOVE] {
                assert!(!caps_allow(0, cmd), "0x{cmd:02X} must be denied with caps = 0");
            }
            // v1.2 commands keep working without any bitmap.
            assert!(caps_allow(0, CMD_SET) && caps_allow(0, CMD_SAVE));

            let example_car = 0x0000_004F;
            assert!(caps_allow(example_car, CMD_ESTOP));
            assert!(caps_allow(example_car, CMD_MOTOR_CTRL));
            assert!(caps_allow(example_car, CMD_SERVO_CTRL));
            assert!(caps_allow(example_car, CMD_CHASSIS_MOVE), "diff chassis only");
            assert!(!caps_allow(CAP_ESTOP, CMD_MOTOR_CTRL), "one bit does not unlock the rest");
            assert!(!caps_allow(CAP_MOTOR_CTRL | CAP_SERVO_CTRL, CMD_ESTOP));

            // Same rule through the decoded tail.
            let tail = HelloCaps { caps: example_car, device_model: "example_car_warman39".into(), warning: None };
            assert!(tail.has_tail());
            assert!(tail.supports_command(CMD_CHASSIS_MOVE));
            assert!(!tail.is_fallback());
            let bare = HelloCaps::default();
            assert!(!bare.supports_command(CMD_ESTOP));
            assert!(bare.is_fallback(), "default() is the fallback, warning or not");
            let v13_without_callbacks = HelloCaps { caps: 0, device_model: "bare_v13".into(), warning: None };
            assert!(!v13_without_callbacks.is_fallback(), "a real model is not a fallback");
            assert!(!v13_without_callbacks.supports_command(CMD_MOTOR_CTRL));
        }

        #[test]
        fn counters_wrap_and_unwrap_mod_2_24() {
            assert_eq!(wrap_counter(0x0123_4567), 0x23_4567 as f32);
            assert_eq!(wrap_counter(0x00FF_FFFF), 16_777_215.0);
            assert_eq!(wrap_counter(0xFFFF_FFFF), 16_777_215.0);
            assert_eq!(counter_delta(16_777_215.0, 3.0), 4.0, "delta across the wrap");
            assert_eq!(counter_delta(10.0, 14.0), 4.0);
            assert_eq!(counter_delta(10.0, 10.0), 0.0);
        }

        #[test]
        fn v13_payload_lengths_are_fixed() {
            assert_eq!(MOTOR_CTRL_LEN, encode_motor_ctrl(MotorCtrl { motor_id: 4, mode: 2, target: -1.5, timeout_ms: 0 }).len());
            assert_eq!(SERVO_CTRL_LEN, encode_servo_ctrl(ServoCtrl { servo_id: 0, angle_deg: 0.0, duration_ms: 0 }).len());
            assert_eq!(CHASSIS_MOVE_LEN, encode_chassis_move(ChassisMove { mode: 3, value: 0.0, speed: 0.0, timeout_ms: 0 }).len());
            assert_eq!(ESTOP_LEN, encode_estop().len());
            assert_eq!(parse_motor_ctrl(&[0; MOTOR_CTRL_LEN - 1]), Err(ProtocolError::Truncated));
            assert_eq!(parse_servo_ctrl(&[0; SERVO_CTRL_LEN - 1]), Err(ProtocolError::Truncated));
            assert_eq!(parse_chassis_move(&[0; CHASSIS_MOVE_LEN - 1]), Err(ProtocolError::Truncated));
        }
    }
}