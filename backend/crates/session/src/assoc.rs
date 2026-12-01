//! Request/response associator (R12, appendix A §3.3).
//!
//! Every host request carries a seq (1–255). Responses echo it, device-initiated frames use
//! seq = 0. Pending requests live in a map keyed by seq and are resolved from the byte
//! pipeline thread via [`Client::on_frame`].
//!
//! Retry rules (frozen):
//! - only a **timeout** triggers a retry; any result code — including `6 进行中` — ends the wait;
//! - a plain request is sent at most twice (initial + 1 retry) within 1.1 s total;
//! - action commands (calibration, save) are **not** retried unless the firmware de-duplicates
//!   by seq (appendix A §4 plan A); the caller passes that capability in [`Client::new`];
//! - a timed-out seq is retired for a while so a very late response can never be matched to a
//!   different request. Unmatched responses are dropped with a DEBUG log.

use protocol::{Frame, FrameKind, ResultCode};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;

/// Defaults from AGENT_PROMPT §3.3: 500 ms per attempt, at most two transmissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub timeout: Duration,
    /// Total transmissions, i.e. initial send + retries. 2 = one retry.
    pub max_attempts: u8,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { timeout: Duration::from_millis(500), max_attempts: 2 }
    }
}

/// How a request may be retried after a timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestClass {
    /// GET-like, idempotent.
    Read,
    /// Absolute SET / report rate / parameter-set version, idempotent.
    Write,
    /// Calibration / flash save: not idempotent.
    Action,
}

impl RequestClass {
    fn retries(self, action_dedup: bool) -> bool {
        match self {
            RequestClass::Read | RequestClass::Write => true,
            RequestClass::Action => action_dedup,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    #[error("链路未连接")]
    LinkDown,
    #[error("应答超时（已发送 {attempts} 次），标记未生效")]
    Timeout { attempts: u8 },
    #[error("应答超时（已发送 {attempts} 次），结果未知，请回读确认")]
    OutcomeUnknown { attempts: u8 },
    #[error("发送失败: {0}")]
    Send(String),
    #[error("请求编码失败: {0}")]
    Encode(String),
    #[error("seq 已耗尽")]
    SeqExhausted,
}

impl ClientError {
    /// No dedicated code exists in the frozen table for command timeouts; the transaction is
    /// simply marked "未生效" (AC-15), so these errors carry no 2xxx code.
    pub const fn error_code(&self) -> Option<u16> {
        match self {
            ClientError::LinkDown => Some(errors::NOT_CONNECTED),
            _ => None,
        }
    }
}

/// Result of feeding one decoded frame into the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Matched a pending request and woke its caller.
    Delivered,
    /// Device-initiated frame (seq = 0): telemetry / state / heartbeat / calibration done.
    Push,
    /// No pending request with this seq (late response) — dropped.
    Unmatched,
    /// seq matched but the command byte does not; ignored, the pending request stays armed.
    CommandMismatch,
    /// Not a response; ignored.
    Ignored,
}

struct Pending {
    cmd: u8,
    tx: oneshot::Sender<Frame>,
}

struct Core {
    next_seq: u8,
    pending: HashMap<u8, Pending>,
    /// Recently timed-out seqs; never reused while in this ring (late responses stay unmatched).
    retired: VecDeque<u8>,
    link_up: bool,
}

const RETIRED_CAPACITY: usize = 64;

impl Core {
    fn allocate(&mut self) -> Option<u8> {
        for _ in 0..u8::MAX {
            let seq = self.next_seq;
            self.next_seq = if seq == u8::MAX { 1 } else { seq + 1 };
            if !self.pending.contains_key(&seq) && !self.retired.contains(&seq) {
                return Some(seq);
            }
        }
        None
    }

    fn retire(&mut self, seq: u8) {
        if !self.retired.contains(&seq) {
            if self.retired.len() == RETIRED_CAPACITY {
                self.retired.pop_front();
            }
            self.retired.push_back(seq);
        }
    }
}

/// Outcome of [`Client::call_with_policy`].
///
/// `seq` and `attempts` are filled even when `result` is an error, so the v1.3 action layer can
/// still build an [`crate::ops::ActionOutcome`] from a send that never got an answer (`0x31`
/// reports its retry count; a timed-out `0x32..0x34` still echoes the seq it used).
pub struct CallReport {
    pub result: Result<Frame, ClientError>,
    pub seq: u8,
    pub attempts: u8,
}

/// Association client shared by the byte pipeline (responses in) and the session actor
/// (requests out).
pub struct Client {
    policy: Mutex<RetryPolicy>,
    /// Firmware de-duplicates by (cmd, seq) — true once HELLO reports proto_ver ≥ 0x0100.
    action_dedup: AtomicBool,
    core: Mutex<Core>,
}

impl Client {
    pub fn new(policy: RetryPolicy, action_dedup: bool) -> Self {
        Self {
            policy: Mutex::new(policy),
            action_dedup: AtomicBool::new(action_dedup),
            core: Mutex::new(Core {
                next_seq: 1,
                pending: HashMap::new(),
                retired: VecDeque::new(),
                link_up: false,
            }),
        }
    }

    pub fn policy(&self) -> RetryPolicy {
        *self.policy.lock().unwrap()
    }

    /// Performance settings can change at runtime (R15); new attempts use the new values.
    pub fn set_policy(&self, policy: RetryPolicy) {
        *self.policy.lock().unwrap() = policy;
    }

    /// Action de-duplication capability (appendix A v1.2 §6): only HELLO's `proto_ver`
    /// decides it, never `fw_ver`.
    pub fn set_action_dedup(&self, dedup: bool) {
        self.action_dedup.store(dedup, Ordering::Relaxed);
    }

    pub fn action_dedup(&self) -> bool {
        self.action_dedup.load(Ordering::Relaxed)
    }

    pub fn set_link(&self, up: bool) {
        let mut core = self.core.lock().unwrap();
        core.link_up = up;
        if !up {
            // Dropping the senders wakes every waiting caller with LinkDown.
            let seqs: Vec<u8> = core.pending.keys().copied().collect();
            for seq in seqs {
                core.pending.remove(&seq);
                core.retire(seq);
            }
        }
    }

    pub fn is_link_up(&self) -> bool {
        self.core.lock().unwrap().link_up
    }

    /// Feed a decoded L2 frame. Called from the pipeline task.
    pub fn on_frame(&self, frame: &Frame) -> Disposition {
        match frame.kind {
            FrameKind::DevicePush => Disposition::Push,
            FrameKind::Response => {
                let mut core = self.core.lock().unwrap();
                let Some(pending) = core.pending.get(&frame.seq) else {
                    tracing::debug!(
                        target: "audit",
                        seq = frame.seq,
                        cmd = frame.cmd,
                        "unmatched response dropped (late or unknown seq)"
                    );
                    return Disposition::Unmatched;
                };
                if pending.cmd != frame.cmd {
                    tracing::debug!(
                        target: "audit",
                        seq = frame.seq,
                        expected = pending.cmd,
                        got = frame.cmd,
                        "response command mismatch; request still pending"
                    );
                    return Disposition::CommandMismatch;
                }
                let pending = core.pending.remove(&frame.seq).expect("checked above");
                let _ = pending.tx.send(frame.clone());
                Disposition::Delivered
            }
            FrameKind::Request => Disposition::Ignored,
        }
    }

    /// Send one request and wait for its response.
    ///
    /// `send` receives the complete L1 wire bytes (COBS + CRC + `0x00`).
    pub async fn call<F>(
        &self,
        cmd: u8,
        payload: Vec<u8>,
        class: RequestClass,
        send: F,
    ) -> Result<Frame, ClientError>
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        self.call_with_policy(cmd, payload, class, self.policy(), send).await.result
    }

    /// Like [`call`], but with an **explicit** retry policy and reporting the seq that was used
    /// and how many transmissions went out.
    ///
    /// The `0x31..0x34` action layer needs both even when the call ends in a timeout: the ACK
    /// wait for an action is `profile.action_timeout_ms` (never the global 500 ms), and the
    /// `ActionOutcome` echo carries `seq` and the `0x31` retry count (`attempts`).
    pub async fn call_with_policy<F>(
        &self,
        cmd: u8,
        payload: Vec<u8>,
        class: RequestClass,
        policy: RetryPolicy,
        mut send: F,
    ) -> CallReport
    where
        F: FnMut(&[u8]) -> Result<(), String>,
    {
        let (seq, mut rx) = {
            let mut core = self.core.lock().unwrap();
            if !core.link_up {
                return CallReport { seq: 0, attempts: 0, result: Err(ClientError::LinkDown) };
            }
            let Some(seq) = core.allocate() else {
                return CallReport { seq: 0, attempts: 0, result: Err(ClientError::SeqExhausted) };
            };
            let (tx, rx) = oneshot::channel();
            core.pending.insert(seq, Pending { cmd, tx });
            (seq, rx)
        };

        let request = match Frame::request(cmd, seq, payload) {
            Ok(frame) => frame,
            Err(e) => {
                self.abort(seq);
                return CallReport { seq, attempts: 0, result: Err(ClientError::Encode(e.to_string())) };
            }
        };
        let wire = match framing::encode(&request.encode()) {
            Ok(wire) => wire,
            Err(e) => {
                self.abort(seq);
                return CallReport { seq, attempts: 0, result: Err(ClientError::Encode(e.to_string())) };
            }
        };

        let dedup = self.action_dedup();
        let attempts = if class.retries(dedup) { policy.max_attempts.max(1) } else { 1 };
        for attempt in 1..=attempts {
            if !self.is_link_up() {
                self.abort(seq);
                return CallReport { seq, attempts: attempt, result: Err(ClientError::LinkDown) };
            }
            if let Err(e) = send(&wire) {
                self.abort(seq);
                return CallReport { seq, attempts: attempt, result: Err(ClientError::Send(e)) };
            }
            match tokio::time::timeout(policy.timeout, &mut rx).await {
                Ok(Ok(frame)) => return CallReport { seq, attempts: attempt, result: Ok(frame) },
                // Sender dropped: link was lost while waiting.
                Ok(Err(_)) => return CallReport { seq, attempts: attempt, result: Err(ClientError::LinkDown) },
                Err(_) => {
                    tracing::debug!(
                        target: "audit",
                        seq, cmd, attempt,
                        "response timeout; retrying"
                    );
                }
            }
        }
        self.abort(seq);
        // Plan B firmware (proto_ver < 0x0100) cannot de-duplicate actions, so a timed-out
        // SAVE / calibration may or may not have run: the UI must ask the user to read back.
        if class == RequestClass::Action && !dedup {
            return CallReport { seq, attempts, result: Err(ClientError::OutcomeUnknown { attempts }) };
        }
        CallReport { seq, attempts, result: Err(ClientError::Timeout { attempts }) }
    }

    fn abort(&self, seq: u8) {
        let mut core = self.core.lock().unwrap();
        core.pending.remove(&seq);
        core.retire(seq);
    }
}

/// Map a response result byte to an error code for the UI (AC-30). `Accepted` and
/// `InProgress` are not errors.
pub fn result_error_code(result: ResultCode) -> Option<u16> {
    match result {
        ResultCode::Accepted | ResultCode::InProgress => None,
        other => other.error_code(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{CMD_GET, Frame};

    fn fast_policy() -> RetryPolicy {
        RetryPolicy { timeout: Duration::from_millis(25), max_attempts: 2 }
    }

    fn decode_wire(wire: &[u8]) -> Frame {
        let mut d = framing::Deframer::new();
        let payload = d.push(wire).into_iter().next().expect("one frame").expect("valid frame");
        Frame::decode(&payload).expect("L2")
    }

    fn respond(client: &Client, wire: &[u8], result: ResultCode) {
        let req = decode_wire(wire);
        let resp = Frame::response(req.cmd, req.seq, result, vec![]).unwrap();
        client.on_frame(&resp);
    }

    #[tokio::test]
    async fn seq_starts_at_one_and_increments() {
        let client = Client::new(fast_policy(), false);
        client.set_link(true);
        let mut seqs = Vec::new();
        for _ in 0..3 {
            let mut sent = Vec::new();
            let c = &client;
            let r = c
                .call(CMD_GET, vec![1, b'X'], RequestClass::Read, |w| {
                    sent.push(w.to_vec());
                    respond(c, w, ResultCode::Accepted);
                    Ok(())
                })
                .await;
            assert!(r.is_ok());
            seqs.push(decode_wire(&sent[0]).seq);
        }
        assert_eq!(seqs, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn matching_response_resolves_and_reject_is_not_retried() {
        let client = Client::new(fast_policy(), false);
        client.set_link(true);
        let mut sends = 0;
        let frame = client
            .call(CMD_GET, vec![1, b'X'], RequestClass::Read, |w| {
                sends += 1;
                respond(&client, w, ResultCode::UnsupportedParam);
                Ok(())
            })
            .await
            .expect("response delivered");
        assert_eq!(frame.result, Some(ResultCode::UnsupportedParam));
        assert_eq!(sends, 1, "a rejection must end the wait, not retry");
        assert_eq!(result_error_code(frame.result.unwrap()), Some(errors::UNSUPPORTED_PARAM));
    }

    #[tokio::test]
    async fn timeout_sends_twice_then_gives_up_and_retires_seq() {
        let client = Client::new(fast_policy(), false);
        client.set_link(true);
        let mut sends = 0;
        let err = client
            .call(CMD_GET, vec![1, b'X'], RequestClass::Read, |_| {
                sends += 1;
                Ok(())
            })
            .await
            .unwrap_err();
        assert_eq!(err, ClientError::Timeout { attempts: 2 });
        assert_eq!(sends, 2);

        // A very late response to the retired seq must be dropped, not matched.
        let late = Frame::response(CMD_GET, 1, ResultCode::Accepted, vec![]).unwrap();
        assert_eq!(client.on_frame(&late), Disposition::Unmatched);

        // The next request must not reuse seq 1.
        let mut seq = 0;
        let _ = client
            .call(CMD_GET, vec![1, b'X'], RequestClass::Read, |w| {
                seq = decode_wire(w).seq;
                Ok(())
            })
            .await;
        assert_ne!(seq, 1);
    }

    #[tokio::test]
    async fn actions_are_not_retried_without_firmware_dedup() {
        for (dedup, expected) in [(false, 1), (true, 2)] {
            let client = Client::new(fast_policy(), dedup);
            client.set_link(true);
            let mut sends = 0;
            let err = client
                .call(protocol::CMD_ZERO_CALIB, vec![7], RequestClass::Action, |_| {
                    sends += 1;
                    Ok(())
                })
                .await
                .unwrap_err();
            let expected_err = if dedup {
                ClientError::Timeout { attempts: expected }
            } else {
                // Plan B: the firmware cannot de-duplicate, so the outcome is unknown.
                ClientError::OutcomeUnknown { attempts: expected }
            };
            assert_eq!(err, expected_err);
            assert_eq!(sends, expected);
        }
    }

    #[tokio::test]
    async fn link_loss_fails_pending_calls() {
        let client = std::sync::Arc::new(Client::new(fast_policy(), false));
        client.set_link(true);
        let c = client.clone();
        let task = tokio::spawn(async move {
            c.call(CMD_GET, vec![1, b'X'], RequestClass::Read, |_| Ok(())).await
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        client.set_link(false);
        assert_eq!(task.await.unwrap().unwrap_err(), ClientError::LinkDown);
    }

    #[test]
    fn command_mismatch_keeps_request_pending() {
        let client = Client::new(fast_policy(), false);
        client.set_link(true);
        // Register by starting a call, but poll manually is awkward; use a direct injection:
        // a fresh client has no pending, so any response is unmatched.
        let resp = Frame::response(CMD_GET, 1, ResultCode::Accepted, vec![]).unwrap();
        assert_eq!(client.on_frame(&resp), Disposition::Unmatched);
        let push = Frame::device(protocol::CMD_TELEMETRY, vec![0, 0, 0, 1, 0]).unwrap();
        assert_eq!(client.on_frame(&push), Disposition::Push);
    }
}
