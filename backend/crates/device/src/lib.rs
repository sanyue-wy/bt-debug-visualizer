//! Device state machine and write-permission matrix (R30, chapter 4, V25, AC-41, AC-42).
//!
//! The state is always taken from firmware reports (handshake and state-change frames).
//! The host never infers "running" from local activity. Any undefined state value is treated
//! as `Fault` and reported with 2006 (R30).

use errors::{ErrorDef, STATE_NOT_ALLOWED, UNKNOWN_DEVICE_STATE, lookup};
use serde::Serialize;
use std::time::{Duration, Instant};

/// Seven states of requirements chapter 4. `Disconnected` covers "no COM port" and
/// "port open but handshake not completed".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    Disconnected,
    Idle,
    SelfTest,
    Running,
    Calibrating,
    Sleep,
    Fault,
}

impl DeviceState {
    /// Wire value reported by firmware (`docs/appendix-a-draft.md` v1.0 §5.1).
    pub const fn report_value(self) -> u8 {
        match self {
            DeviceState::Disconnected => 0,
            DeviceState::Idle => 1,
            DeviceState::SelfTest => 2,
            DeviceState::Running => 3,
            DeviceState::Calibrating => 4,
            DeviceState::Sleep => 5,
            DeviceState::Fault => 6,
        }
    }

    /// Parse a firmware report. Unknown values are `Fault` plus error 2006; never panic.
    pub fn from_report(value: u8) -> (DeviceState, Option<DeviceError>) {
        match value {
            0 => (DeviceState::Disconnected, None),
            1 => (DeviceState::Idle, None),
            2 => (DeviceState::SelfTest, None),
            3 => (DeviceState::Running, None),
            4 => (DeviceState::Calibrating, None),
            5 => (DeviceState::Sleep, None),
            6 => (DeviceState::Fault, None),
            other => (
                DeviceState::Fault,
                Some(DeviceError::new_with_detail(UNKNOWN_DEVICE_STATE, format!("unknown state report {other}"))),
            ),
        }
    }

    /// Stable wire/JSON spelling used by logs and /metrics.
    pub const fn as_str(self) -> &'static str {
        match self {
            DeviceState::Disconnected => "disconnected",
            DeviceState::Idle => "idle",
            DeviceState::SelfTest => "self_test",
            DeviceState::Running => "running",
            DeviceState::Calibrating => "calibrating",
            DeviceState::Sleep => "sleep",
            DeviceState::Fault => "fault",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            DeviceState::Disconnected => "未连接",
            DeviceState::Idle => "已连接空闲",
            DeviceState::SelfTest => "自检中",
            DeviceState::Running => "运行中",
            DeviceState::Calibrating => "标定中",
            DeviceState::Sleep => "待机休眠",
            DeviceState::Fault => "故障",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    pub read: bool,
    pub write: bool,
    pub readback_after_write: bool,
}

/// Full matrix from requirements chapter 4 — the only place these rules live.
pub const fn permissions(state: DeviceState) -> Permissions {
    use DeviceState::*;
    match state {
        Disconnected => Permissions { read: false, write: false, readback_after_write: false },
        Idle | Running | Sleep => Permissions { read: true, write: true, readback_after_write: true },
        SelfTest | Calibrating | Fault => Permissions { read: true, write: false, readback_after_write: false },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceError {
    pub code: u16,
    pub detail: Option<String>,
}

impl DeviceError {
    pub fn new(code: u16) -> Self {
        Self { code, detail: None }
    }
    pub fn new_with_detail(code: u16, detail: String) -> Self {
        Self { code, detail: Some(detail) }
    }
    pub fn info(&self) -> &'static ErrorDef {
        lookup(self.code).expect("device codes are in ERROR_TABLE")
    }
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Some(d) => write!(f, "{} {}: {d}", self.code, self.info().meaning),
            None => write!(f, "{} {}", self.code, self.info().meaning),
        }
    }
}

impl std::error::Error for DeviceError {}

/// State bookkeeping only. Behaviour (retries, dispatch) belongs to `session` in phase 3.
#[derive(Debug, Clone)]
pub struct StateMachine {
    state: DeviceState,
    previous: DeviceState,
    handshake_done: bool,
}

impl Default for StateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl StateMachine {
    pub fn new() -> Self {
        Self { state: DeviceState::Disconnected, previous: DeviceState::Disconnected, handshake_done: false }
    }

    pub fn state(&self) -> DeviceState {
        self.state
    }

    pub fn previous(&self) -> DeviceState {
        self.previous
    }

    pub fn handshake_done(&self) -> bool {
        self.handshake_done
    }

    /// Handshake frame supplies the initial state. `None` means the frame carried no state.
    pub fn on_handshake(&mut self, report: Option<u8>) -> Result<(), DeviceError> {
        let report = report.unwrap_or(DeviceState::Idle.report_value());
        let (state, err) = DeviceState::from_report(report);
        self.previous = self.state;
        self.state = state;
        self.handshake_done = true;
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// A state-change frame. Also used for "port lost": the caller reports `Disconnected`.
    pub fn on_state_report(&mut self, report: u8) -> Result<DeviceState, DeviceError> {
        let (state, err) = DeviceState::from_report(report);
        self.previous = self.state;
        self.state = state;
        match err {
            Some(e) => Err(e),
            None => Ok(state),
        }
    }

    pub fn on_link_lost(&mut self) {
        self.previous = self.state;
        self.state = DeviceState::Disconnected;
        self.handshake_done = false;
    }

    /// Gate every read/write through the matrix. Denied operations return 2003, never
    /// a silent no-op (chapter 4 rule 3, AC-42).
    pub fn check(&self, op: Operation) -> Result<Permissions, DeviceError> {
        let p = permissions(self.state);
        let allowed = match op {
            Operation::Read => p.read,
            Operation::Write => p.write,
        };
        if allowed {
            Ok(p)
        } else {
            Err(DeviceError::new(STATE_NOT_ALLOWED))
        }
    }
}

/// Heartbeat/watchdog: SPP disconnects often do not raise a serial error, so silence is
/// detected by timeout (R23).
#[derive(Debug, Clone)]
pub struct HeartbeatWatchdog {
    timeout: Duration,
    last_rx: Instant,
}

impl HeartbeatWatchdog {
    pub fn new(timeout: Duration, now: Instant) -> Self {
        Self { timeout, last_rx: now }
    }
    pub fn feed(&mut self, now: Instant) {
        self.last_rx = now;
    }
    pub fn timed_out(&self, now: Instant) -> bool {
        now.duration_since(self.last_rx) > self.timeout
    }
    pub fn elapsed(&self, now: Instant) -> Duration {
        now.duration_since(self.last_rx)
    }
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_matches_chapter_four_exactly() {
        let expected = [
            (DeviceState::Disconnected, false, false, false),
            (DeviceState::Idle, true, true, true),
            (DeviceState::SelfTest, true, false, false),
            (DeviceState::Running, true, true, true),
            (DeviceState::Calibrating, true, false, false),
            (DeviceState::Sleep, true, true, true),
            (DeviceState::Fault, true, false, false),
        ];
        for (state, read, write, readback) in expected {
            assert_eq!(permissions(state), Permissions { read, write, readback_after_write: readback }, "{state:?}");
        }
    }

    #[test]
    fn running_allows_write_ac_41() {
        let mut sm = StateMachine::new();
        sm.on_handshake(Some(3)).unwrap();
        assert_eq!(sm.state(), DeviceState::Running);
        assert!(sm.check(Operation::Write).is_ok(), "online tuning must be possible while running");
    }

    #[test]
    fn fault_allows_read_but_denies_write_ac_42() {
        let mut sm = StateMachine::new();
        sm.on_state_report(6).unwrap();
        assert_eq!(sm.state(), DeviceState::Fault);
        assert!(sm.check(Operation::Read).is_ok(), "fault must stay readable for on-site forensics");
        let err = sm.check(Operation::Write).unwrap_err();
        assert_eq!(err.code, STATE_NOT_ALLOWED);
    }

    #[test]
    fn calibrating_denies_write_ac_25() {
        let mut sm = StateMachine::new();
        sm.on_handshake(Some(4)).unwrap();
        assert_eq!(sm.check(Operation::Write).unwrap_err().code, STATE_NOT_ALLOWED);
        assert!(sm.check(Operation::Read).is_ok());
    }

    #[test]
    fn undefined_state_is_fault_and_reported() {
        let mut sm = StateMachine::new();
        let (state, err) = DeviceState::from_report(0x7E);
        assert_eq!(state, DeviceState::Fault);
        assert_eq!(err.unwrap().code, UNKNOWN_DEVICE_STATE);
        let err = sm.on_state_report(0x7E).unwrap_err();
        assert_eq!(err.code, UNKNOWN_DEVICE_STATE);
        assert_eq!(sm.state(), DeviceState::Fault);
    }

    #[test]
    fn link_lost_returns_to_disconnected() {
        let mut sm = StateMachine::new();
        sm.on_handshake(Some(1)).unwrap();
        assert!(sm.handshake_done());
        sm.on_link_lost();
        assert_eq!(sm.state(), DeviceState::Disconnected);
        assert!(!sm.handshake_done());
        assert!(sm.check(Operation::Read).is_err());
    }

    #[test]
    fn watchdog_detects_silence() {
        let start = Instant::now();
        let mut wd = HeartbeatWatchdog::new(Duration::from_millis(500), start);
        assert!(!wd.timed_out(start + Duration::from_millis(400)));
        wd.feed(start + Duration::from_millis(400));
        assert!(!wd.timed_out(start + Duration::from_millis(800)));
        assert!(wd.timed_out(start + Duration::from_millis(1000)));
    }
}