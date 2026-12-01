//! Integration tests for the v1.3 action layer (`0x31..0x34`), the dual-speed `PING`
//! keepalive and the telemetry window (appendix A v1.3 §2/§3, `docs/ws_v13_contract.md`).
//!
//! A mock link decodes each host request and injects a forged response through
//! [`session::Client::on_frame`], so the whole send → ACK → outcome path is exercised without
//! hardware. Timing assertions are deliberately order/count based (or `≤ 50 ms`), never exact.

use errors::UNSUPPORTED_PARAM;
use framing::Deframer;
use protocol::{
    encode_chassis_move_response, encode_motor_ctrl_response, encode_servo_ctrl_response, parse_chassis_move,
    parse_motor_ctrl, parse_servo_ctrl, ChassisMoveAck, Frame, HelloCaps, MotorCtrlAck, ResultCode,
    ServoCtrlAck, CAP_CHASSIS_DIFF, CAP_CHASSIS_MECANUM, CAP_ESTOP, CAP_MOTOR_CTRL, CAP_SERVO_CTRL,
    CMD_CHASSIS_MOVE, CMD_ESTOP, CMD_MOTOR_CTRL, CMD_PING, CMD_SERVO_CTRL,
};
use pdef::ModelTable;
use session::ops::NO_RESULT_BYTE;
use session::{Client, MotionTuner, RetryPolicy, Session, TuneConfirm};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

fn table() -> ModelTable {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../config.sample/pdef/HC-05/car_primary.json");
    let text = std::fs::read_to_string(&path).expect("sample table");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    serde_json::from_value(v["payload"].clone()).expect("payload")
}

/// The model profile the harness runs against: the sealed `Example_Car` sample, unwrapped and
/// parsed as a payload. Declares wheels 0..3 (modes 0/1/3, ±400 mm/s), the lift and servo 0
/// (request window 0..270 deg), which is what the action tests below send to.
fn profile() -> pdef::ActiveProfile {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../config.sample/profiles/example_car_warman39.json");
    let text = std::fs::read_to_string(&path).expect("sample profile");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let payload = if value.get("payload").is_some() { value["payload"].clone() } else { value };
    serde_json::from_value(payload).expect("profile payload")
}

/// A mock link: `handler` turns each decoded request into the response frames to inject
/// (empty = stay silent, which drives the timeout paths). Every request is counted.
struct Harness {
    session: Session,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    total: Arc<AtomicUsize>,
    cmds: Arc<Mutex<Vec<u8>>>,
    _mock: tokio::task::JoinHandle<()>,
}

impl Harness {
    fn with_caps(caps: u32, handler: impl Fn(&Frame) -> Vec<Frame> + Send + 'static) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let client = Arc::new(Client::new(RetryPolicy::default(), true));
        client.set_link(true);
        let c = client.clone();
        let total = Arc::new(AtomicUsize::new(0));
        let t = total.clone();
        let cmds = Arc::new(Mutex::new(Vec::new()));
        let cc = cmds.clone();
        let _mock = tokio::spawn(async move {
            let mut d = Deframer::new();
            while let Some(chunk) = rx.recv().await {
                for payload in d.push(&chunk).into_iter().flatten() {
                    let Ok(req) = Frame::decode(&payload) else { continue };
                    t.fetch_add(1, Ordering::SeqCst);
                    cc.lock().unwrap().push(req.cmd);
                    for resp in handler(&req) {
                        c.on_frame(&resp);
                    }
                }
            }
        });
        let mut session = Session::new(client, table(), None);
        session.hello_caps = HelloCaps { caps, ..HelloCaps::default() };
        // The negotiated profile, exactly as HELLO would install it. The limiter is fail-closed
        // (contract §4 铁律 5), so a test that sends a motion command needs the profile that
        // declares that actuator — an undeclared id is a refusal, not a pass-through.
        session.profile = profile();
        Self { session, tx, total, cmds, _mock }
    }

    /// A fresh `send` closure over the mock link. `'static` so it does not borrow the harness,
    /// leaving the session free to be borrowed mutably while it sends.
    fn sender(&self) -> impl FnMut(&[u8]) -> Result<(), String> + 'static {
        let tx = self.tx.clone();
        move |bytes: &[u8]| tx.send(bytes.to_vec()).map_err(|e| e.to_string())
    }

    fn sent(&self) -> usize {
        self.total.load(Ordering::SeqCst)
    }

    fn sent_to(&self, cmd: u8) -> usize {
        self.cmds.lock().unwrap().iter().filter(|c| **c == cmd).count()
    }
}

fn accept(cmd: u8, seq: u8, payload: Vec<u8>) -> Vec<Frame> {
    vec![Frame::response(cmd, seq, ResultCode::Accepted, payload).unwrap()]
}

#[tokio::test]
async fn motor_ctrl_ack_order_and_outcome_fields() {
    let mut h = Harness::with_caps(CAP_MOTOR_CTRL, |req| match req.cmd {
        CMD_MOTOR_CTRL => {
            let m = parse_motor_ctrl(&req.payload).unwrap();
            accept(
                CMD_MOTOR_CTRL,
                req.seq,
                encode_motor_ctrl_response(MotorCtrlAck { motor_id: m.motor_id, mode: m.mode }),
            )
        }
        _ => Vec::new(),
    });
    let mut send = h.sender();
    let out = h.session.motor_ctrl(0, 1, 100.0, 1000, &mut send).await.unwrap();

    assert_eq!(out.cmd, CMD_MOTOR_CTRL);
    assert!(out.ok);
    assert_eq!(out.result, ResultCode::Accepted.byte());
    assert_eq!(out.attempts, 1);
    assert!(!out.unconfirmed);
    assert_eq!(out.motor_id, Some(0));
    assert_eq!(out.mode, Some(1));
    assert_eq!(h.sent_to(CMD_MOTOR_CTRL), 1);
    assert!(out.latency.sent_to_ack_ms.is_some());
    // No measurement channel is buffered, so only the first two segments exist.
    assert!(out.latency.sent_to_motion_ms.is_none());
}

#[tokio::test]
async fn estop_resends_five_times_and_is_ok_without_any_answer() {
    // Silent device: every estop attempt times out.
    let mut h = Harness::with_caps(CAP_ESTOP, |_req| Vec::new());
    let mut send = h.sender();
    let started = Instant::now();
    let out = h.session.estop(&mut send).await.expect("estop must never be Err");

    assert_eq!(out.cmd, CMD_ESTOP);
    assert_eq!(out.attempts, 5, "100 ms × 5 transmissions");
    assert!(out.unconfirmed, "no answer → outcome unknown");
    assert_eq!(out.result, NO_RESULT_BYTE);
    assert_eq!(h.sent_to(CMD_ESTOP), 5);
    // Four 100 ms waits between five sends; a loose lower bound avoids flakiness.
    assert!(started.elapsed() >= Duration::from_millis(350));
}

#[tokio::test]
async fn estop_first_try_ack_reports_one_attempt() {
    let mut h = Harness::with_caps(CAP_ESTOP, |req| accept(CMD_ESTOP, req.seq, Vec::new()));
    let mut send = h.sender();
    let out = h.session.estop(&mut send).await.unwrap();
    assert!(out.ok);
    assert_eq!(out.attempts, 1);
    assert_eq!(out.result, ResultCode::Accepted.byte());
    assert_eq!(h.sent_to(CMD_ESTOP), 1);
}

#[tokio::test]
async fn non_idempotent_action_is_sent_exactly_once() {
    // Silent device; a short profile ACK timeout keeps the test fast.
    let mut h = Harness::with_caps(CAP_SERVO_CTRL, |_req| Vec::new());
    h.session.profile.action_timeout_ms = 60;
    let mut send = h.sender();

    let out = h.session.servo_ctrl(0, 10.0, 0, &mut send).await.unwrap();
    assert_eq!(out.cmd, CMD_SERVO_CTRL);
    assert!(out.unconfirmed, "timeout means unconfirmed, may have executed");
    assert_eq!(out.result, NO_RESULT_BYTE);
    assert_eq!(out.attempts, 1);
    assert_eq!(h.sent_to(CMD_SERVO_CTRL), 1, "non-idempotent actions never auto-resend");
    assert!(out.latency.sent_to_ack_ms.is_none(), "no ACK → no first segment");
}

#[tokio::test]
async fn ping_is_dual_speed_and_independent_of_action_ack_timing() {
    let mut h = Harness::with_caps(CAP_MOTOR_CTRL | CAP_ESTOP, |req| match req.cmd {
        CMD_PING => accept(CMD_PING, req.seq, Vec::new()),
        CMD_ESTOP => accept(CMD_ESTOP, req.seq, Vec::new()),
        CMD_MOTOR_CTRL => {
            let m = parse_motor_ctrl(&req.payload).unwrap();
            accept(
                CMD_MOTOR_CTRL,
                req.seq,
                encode_motor_ctrl_response(MotorCtrlAck { motor_id: m.motor_id, mode: m.mode }),
            )
        }
        _ => Vec::new(),
    });
    let mut send = h.sender();

    // Idle cadence.
    assert_eq!(h.session.ping_interval_ms(), 2000);

    // A due PING records a pure RTT on its own clock.
    let t0 = Instant::now();
    h.session.keepalive.schedule_after(t0);
    let rtt = h.session.keepalive_ping(t0 + Duration::from_millis(2000), &mut send).await.unwrap();
    assert!(rtt.is_some(), "armed + due PING goes out and is answered");
    let rtt = rtt.unwrap();

    // Motion (mode != 0) switches to 400 ms; a stop returns to 2000 ms.
    let moving = h.session.motor_ctrl(0, 1, 50.0, 0, &mut send).await.unwrap();
    assert_eq!(h.session.ping_interval_ms(), 400);
    let stopped = h.session.motor_ctrl(0, 0, 0.0, 0, &mut send).await.unwrap();
    assert_eq!(h.session.ping_interval_ms(), 2000);

    // The action's ACK timer is its own: it is measured every time, while the keepalive RTT
    // rides alongside on a separate timer and is never folded into it.
    assert!(moving.latency.sent_to_ack_ms.is_some());
    assert!(stopped.latency.sent_to_ack_ms.is_some());
    assert_eq!(moving.latency.ping_rtt_ms, Some(rtt));

    // ESTOP (idempotent) returns the cadence to idle.
    let _ = h.session.estop(&mut send).await.unwrap();
    assert_eq!(h.session.ping_interval_ms(), 2000);
}

#[tokio::test]
async fn caps_zero_rejects_all_four_actions_without_sending_bytes() {
    let mut h = Harness::with_caps(0, |_req| Vec::new());
    let mut send = h.sender();

    let outcomes = [
        h.session.estop(&mut send).await,
        h.session.motor_ctrl(0, 1, 10.0, 0, &mut send).await,
        h.session.servo_ctrl(0, 10.0, 0, &mut send).await,
        h.session.chassis_move(1, 10.0, 10.0, 0, &mut send).await,
    ];
    for res in outcomes {
        let err = res.expect_err("capability gate must reject");
        assert_eq!(err.code, UNSUPPORTED_PARAM);
    }
    assert_eq!(h.sent(), 0, "no byte may leave the host for a v1.2 (caps = 0) device");
}

#[tokio::test]
async fn servo_ctrl_backfills_the_device_clamped_angle() {
    // The device clamps to 42.0 regardless of the request, so the echo proves the backfill.
    let mut h = Harness::with_caps(CAP_SERVO_CTRL, |req| match req.cmd {
        CMD_SERVO_CTRL => {
            let s = parse_servo_ctrl(&req.payload).unwrap();
            accept(
                CMD_SERVO_CTRL,
                req.seq,
                encode_servo_ctrl_response(ServoCtrlAck { servo_id: s.servo_id, clamped_deg: 42.0 }),
            )
        }
        _ => Vec::new(),
    });
    let mut send = h.sender();
    let out = h.session.servo_ctrl(0, 10.0, 0, &mut send).await.unwrap();
    assert!(out.ok);
    assert_eq!(out.clamped_deg, Some(42.0), "UI adopts the clamped value, not the request");
}

#[tokio::test]
async fn telemetry_window_is_bounded_and_ordered() {
    let mut h = Harness::with_caps(CAP_MOTOR_CTRL, |_req| Vec::new());
    for i in 0..600u32 {
        h.session.on_telemetry(0x11, i, &[i as f32, 0.0]);
    }
    let win = h.session.telemetry_window(0x11, 512);
    assert_eq!(win.len(), 512, "window is capped");
    assert_eq!(win.first().unwrap().0, 600u32 - 512, "oldest samples are dropped");
    assert_eq!(win.last().unwrap().0, 599);
    assert!(h.session.telemetry_window(0x7f, 10).is_empty());
}

/// Contract §4 铁律 5: the magnitude limiter is **fail-closed**. An actuator or `mode` the
/// negotiated profile does not declare is refused before anything reaches the wire — never
/// passed through with the raw value, which is what an unknown model would otherwise allow.
/// The shipped `Example_Car` profile against the firmware clamp truth table: the lift accepts only
/// stop (0) and position (2) — modes 1/3 are answered `2 (Unsupported)`. Since `MotionTuner`
/// identifies with `0x32 mode = 1`, the lift run has to be refused up front, before the mechanism
/// is commanded, rather than aborting on its first command mid-run (which is what actually happens
/// on hardware, and is why the profile must not declare mode 1 for the lift either).
#[test]
fn shipped_profile_lift_is_position_only_and_its_tune_is_refused_up_front() {
    let p = profile();
    let lift = p.motor(4).expect("Example_Car declares motor 4 (升降)");
    assert_eq!(lift.modes, vec![0u8, 2], "固件对升降只接受 0(停)/2(位置)");
    assert!(!lift.modes.contains(&protocol::MOTOR_MODE_SPEED));

    let confirm = TuneConfirm { wheels_off_ground: false, homed: true, start_mid_travel: true };
    let err = match MotionTuner::new(&p, confirm) {
        Ok(_) => panic!("升降整定必须前置拒绝，而不是中途中止"),
        Err(err) => err,
    };
    assert_eq!(err.code, errors::ILLEGAL_VALUE);
    assert!(
        err.message.contains("mode=1"),
        "拒绝理由必须点明识别模式不可用：{}",
        err.message
    );
}

/// `0x34` shares one `speed` field between **mm/s** (translation) and **deg/s** (rotation), so
/// each mode is bounded by its own declared envelope: a turn-in-place asking for 400 is clamped
/// to the declared 90 deg/s before it reaches the wire. Sending it raw is what used to happen —
/// the firmware answers `Accepted` and quietly clamps to 90, so the UI would report a speed the
/// machine never used.
#[tokio::test]
async fn chassis_speed_is_bounded_per_mode_by_its_own_unit_envelope() {
    let seen = Arc::new(Mutex::new(Vec::<(u8, f32, f32)>::new()));
    let sink = seen.clone();
    let mut h = Harness::with_caps(CAP_CHASSIS_DIFF, move |req| match req.cmd {
        CMD_CHASSIS_MOVE => {
            let m = parse_chassis_move(&req.payload).unwrap();
            sink.lock().unwrap().push((m.mode, m.value, m.speed));
            accept(
                CMD_CHASSIS_MOVE,
                req.seq,
                encode_chassis_move_response(ChassisMoveAck { mode: m.mode }),
            )
        }
        _ => Vec::new(),
    });
    let mut send = h.sender();

    h.session.chassis_move(1, 100.0, 400.0, 0, &mut send).await.unwrap();
    h.session.chassis_move(2, 90.0, 400.0, 0, &mut send).await.unwrap();

    let seen = seen.lock().unwrap();
    assert_eq!(seen[0], (1, 100.0, 400.0), "mode 1 的 speed 是 mm/s，400 合法");
    assert_eq!(seen[1], (2, 90.0, 90.0), "mode 2 的 speed 是 deg/s，请求 400 必须钳到 90");
}

/// The firmware answers a **zero target** on a moving chassis mode with `1 (Range)`, so the host
/// refuses it locally: nothing goes on the wire and the reason names the stop command.
#[tokio::test]
async fn chassis_moving_mode_with_a_zero_target_never_reaches_the_wire() {
    let mut h = Harness::with_caps(CAP_CHASSIS_DIFF, |_req| Vec::new());
    let mut send = h.sender();

    for mode in [1u8, 2] {
        let err = h.session.chassis_move(mode, 0.0, 100.0, 0, &mut send).await.unwrap_err();
        assert_eq!(err.code, errors::DOWNSTREAM_OUT_OF_RANGE, "mode {mode} 的 0 目标必须本地拒绝");
    }
    assert_eq!(h.sent(), 0);
    // Stop (mode 0) with a zero target is the legitimate "don't move" command.
    let stop = h.session.chassis_move(0, 0.0, 0.0, 0, &mut send).await;
    assert_eq!(h.sent_to(CMD_CHASSIS_MOVE), 1, "停止仍要下发");
    drop(stop);
}

#[tokio::test]
async fn undeclared_actuator_or_mode_is_refused_before_the_wire() {
    let mut h = Harness::with_caps(
        CAP_MOTOR_CTRL | CAP_SERVO_CTRL | CAP_CHASSIS_DIFF | CAP_CHASSIS_MECANUM,
        |_req| Vec::new(),
    );
    let mut send = h.sender();

    // Wheel 0 accepts modes 0/1/3: mode 2 is the lift's position loop, so a wheel never gets it.
    let err = h.session.motor_ctrl(0, 2, 10.0, 0, &mut send).await.unwrap_err();
    assert_eq!(err.code, errors::DOWNSTREAM_OUT_OF_RANGE);
    // Servo 7 is not in the profile even though the capability bit is set.
    let err = h.session.servo_ctrl(7, 10.0, 0, &mut send).await.unwrap_err();
    assert_eq!(err.code, errors::DOWNSTREAM_OUT_OF_RANGE);
    // The chassis is a differential base: mode 3 (strafe) is mecanum-only.
    let err = h.session.chassis_move(3, 10.0, 100.0, 0, &mut send).await.unwrap_err();
    assert_eq!(err.code, errors::DOWNSTREAM_OUT_OF_RANGE);

    assert_eq!(h.sent(), 0, "a refused action never reaches the transport");
}
