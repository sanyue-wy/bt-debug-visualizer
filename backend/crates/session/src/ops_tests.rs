use super::*;
use crate::assoc::RetryPolicy;
use protocol::{
    encode_get_response, encode_list_response, encode_set_response, ListItem, CAP_CHASSIS_DIFF,
    CAP_ESTOP, CAP_LIFT_AXIS, CAP_MOTOR_CTRL, CAP_SERVO_CTRL, CMD_CHASSIS_MOVE, CMD_ESTOP, CMD_GET,
    CMD_HELLO, CMD_LIST, CMD_PSET_VERSION, CMD_REPORT_RATE, CMD_SERVO_CTRL, CMD_SET, CMD_ZERO_CALIB,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

fn table() -> ModelTable {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../config.sample/pdef/HC-05/car_primary.json");
    let text = std::fs::read_to_string(&path).expect("sample table");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    serde_json::from_value(v["payload"].clone()).expect("payload")
}

/// Legacy tables describe these pulses as ordinary rw RAM parameters, with no action metadata.
fn trigger_table() -> ModelTable {
    let mut t = table();
    for id in ["ESTOP_RESET", "LIFT_ZERO"] {
        let mut p = t.params[0].clone();
        p.id = id.into();
        p.group = "触发命令".into();
        p.dtype = DType::Uint8;
        p.min = 0.0;
        p.max = 1.0;
        p.step = 1.0;
        p.default = 0.0;
        p.access = Access::Rw;
        p.persistence = pdef::Persistence::Ram;
        t.params.push(p);
    }
    t
}

fn decode(wire: &[u8]) -> Frame {
    let mut d = framing::Deframer::new();
    let payload = d.push(wire).into_iter().next().unwrap().unwrap();
    Frame::decode(&payload).unwrap()
}

struct Harness {
    session: Session,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    frames: Arc<AtomicUsize>,
}

impl Harness {
    /// `handler` receives each decoded request and returns the response frames to inject
    /// (empty = no answer, which exercises the timeout path).
    fn new(handler: impl Fn(&Frame) -> Vec<Frame> + Send + 'static) -> Self {
        Self::new_dropping(handler, None)
    }

    /// Like `Harness::new`, but marks the link lost after `drop_after` request frames, which
    /// simulates a cable pull in the middle of a group download (AC-26).
    fn new_dropping(
        handler: impl Fn(&Frame) -> Vec<Frame> + Send + 'static,
        drop_after: Option<usize>,
    ) -> Self {
        Self::with_table(table(), handler, drop_after)
    }

    fn with_table(
        table: ModelTable,
        handler: impl Fn(&Frame) -> Vec<Frame> + Send + 'static,
        drop_after: Option<usize>,
    ) -> Self {
        let policy = RetryPolicy { timeout: Duration::from_millis(20), max_attempts: 2 };
        let client = Arc::new(Client::new(policy, false));
        client.set_link(true);
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let c = client.clone();
        let frames = Arc::new(AtomicUsize::new(0));
        let count = frames.clone();
        tokio::spawn(async move {
            while let Some(wire) = rx.recv().await {
                let n = count.fetch_add(1, Ordering::Relaxed) + 1;
                let req = decode(&wire);
                for resp in handler(&req) {
                    c.on_frame(&resp);
                }
                if drop_after.is_some_and(|limit| n >= limit) {
                    c.set_link(false);
                }
            }
        });
        let mut session = Session::new(client, table, None);
        session.state = DeviceState::Idle;
        Harness { session, tx, frames }
    }

    fn send(&self) -> impl FnMut(&[u8]) -> Result<(), String> + 'static {
        let tx = self.tx.clone();
        move |w: &[u8]| tx.send(w.to_vec()).map_err(|e| e.to_string())
    }
}

/// A v1.2 device: `proto_ver = 0x0100` and no caps tail.
const V12_PROTO_VER: u16 = 0x0100;

fn hello_info(proto_ver: u16) -> HelloInfo {
    HelloInfo { proto_ver, state: DeviceState::Idle.report_value(), uid: [0x11; 12], fw_ver: 0x0102, pset_ver: 3, rate: 50 }
}

fn hello_frame(req: &Frame) -> Vec<Frame> {
    hello_info(V12_PROTO_VER).encode_frame(req.seq).map(|f| vec![f]).unwrap_or_default()
}

/// A v1.3 device with a well-formed tail (Example_Car reports caps `0x4F`).
fn hello_frame_v13(req: &Frame, caps: u32, model: &str) -> Vec<Frame> {
    let tail = HelloCaps { caps, device_model: model.to_string(), warning: None };
    hello_info(PROTO_VER_V1_3).encode_frame_with_tail(req.seq, &tail).map(|f| vec![f]).unwrap_or_default()
}

/// A v1.3 device whose tail is malformed: `model_len` claims 40 bytes, only 3 follow.
fn hello_frame_malformed_tail(req: &Frame) -> Vec<Frame> {
    let mut payload = hello_info(PROTO_VER_V1_3).encode_frame(req.seq).unwrap().payload;
    payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x4F, 40]);
    payload.extend_from_slice(b"abc");
    Frame::response(CMD_HELLO, req.seq, ResultCode::Accepted, payload).map(|f| vec![f]).unwrap_or_default()
}

/// In-memory device: SET stores, GET returns, version/rate writes are accepted.
fn device_handler(
    store: Arc<std::sync::Mutex<BTreeMap<String, f64>>>,
    reject: Option<String>,
) -> impl Fn(&Frame) -> Vec<Frame> + Send + 'static {
    move |req| match req.cmd {
        CMD_SET => {
            let (id, value) = protocol::parse_set(&req.payload).expect("set payload");
            if reject.as_deref() == Some(id.as_str()) {
                return vec![Frame::response(CMD_SET, req.seq, ResultCode::UnsupportedParam, vec![]).unwrap()];
            }
            store.lock().unwrap().insert(id.as_str().to_string(), value.as_f64());
            vec![Frame::response(CMD_SET, req.seq, ResultCode::Accepted, encode_set_response(&id, value)).unwrap()]
        }
        CMD_GET => {
            let id = protocol::parse_get(&req.payload).unwrap();
            let store = store.lock().unwrap();
            match store.get(id.as_str()) {
                Some(v) => {
                    let value = Value::Float32(*v as f32);
                    vec![Frame::response(
                        CMD_GET,
                        req.seq,
                        ResultCode::Accepted,
                        encode_get_response(&id, value),
                    )
                    .unwrap()]
                }
                None => vec![Frame::response(CMD_GET, req.seq, ResultCode::UnsupportedParam, vec![]).unwrap()],
            }
        }
        CMD_PSET_VERSION => vec![Frame::response(CMD_PSET_VERSION, req.seq, ResultCode::Accepted, vec![]).unwrap()],
        CMD_REPORT_RATE => {
            let hz = protocol::parse_report_rate(&req.payload).unwrap();
            vec![Frame::response(CMD_REPORT_RATE, req.seq, ResultCode::Accepted, encode_report_rate(hz)).unwrap()]
        }
        _ => vec![],
    }
}

fn seeded() -> Arc<std::sync::Mutex<BTreeMap<String, f64>>> {
    let t = table();
    let mut m = BTreeMap::new();
    for p in &t.params {
        m.insert(p.id.clone(), p.default);
    }
    Arc::new(std::sync::Mutex::new(m))
}

#[tokio::test]
async fn hello_reports_identity_and_versions() {
    let mut h = Harness::new(|req| if req.cmd == CMD_HELLO { hello_frame(req) } else { vec![] });
    let mut send = h.send();
    let report = h.session.hello(&mut send).await.expect("hello");
    assert_eq!(report.state, DeviceState::Idle);
    assert_eq!(report.uid, "111111111111111111111111");
    assert!(report.uid_valid);
    assert_eq!(report.fw_ver, 0x0102);
    assert_eq!(report.pset_ver, 3);
    assert_eq!(h.session.device_pset_ver, 3);
    assert_eq!(h.session.report_hz, 50);
}

/// v1.3 appendix A §1: the tail unlocks `0x31..0x34` for this device only, and the gate is the
/// device's own bitmap — not the profile file, not a guess.
#[tokio::test]
async fn hello_v13_tail_reports_caps_and_enables_motion() {
    let example_car = CAP_ESTOP | CAP_MOTOR_CTRL | CAP_SERVO_CTRL | CAP_CHASSIS_DIFF | CAP_LIFT_AXIS;
    let mut h = Harness::new(move |req| {
        if req.cmd == CMD_HELLO {
            hello_frame_v13(req, example_car, "example_car_warman39")
        } else {
            vec![]
        }
    });
    let mut send = h.send();
    let report = h.session.hello(&mut send).await.expect("hello");

    assert_eq!(report.proto_ver, PROTO_VER_V1_3);
    assert_eq!(report.caps, example_car);
    assert_eq!(report.device_model, "example_car_warman39");
    assert!(!report.caps_fallback);
    assert_eq!(report.caps_warning, None);
    // v1.2 fields are untouched by the tail.
    assert_eq!(report.fw_ver, 0x0102);
    assert_eq!(report.pset_ver, 3);

    for cmd in [CMD_ESTOP, CMD_MOTOR_CTRL, CMD_SERVO_CTRL, CMD_CHASSIS_MOVE] {
        assert!(h.session.supports(cmd), "0x{cmd:02X} must be allowed by caps {example_car:#010x}");
    }
    assert!(h.session.supports_motion());
    // v1.2 commands never needed a bit.
    assert!(h.session.supports(CMD_SET) && h.session.supports(CMD_SAVE));
}

/// A v1.2 device, and a v1.3 device with a malformed tail, both land on `generic_v1_2`: the
/// link stays up, the v1.2 features keep working and nothing motion-related may be sent.
#[tokio::test]
async fn hello_v12_and_malformed_tails_fall_back_to_generic_v1_2() {
    for (name, handler) in [
        ("v1.2 (no tail)", hello_frame as fn(&Frame) -> Vec<Frame>),
        ("v1.3 malformed tail", hello_frame_malformed_tail),
    ] {
        let mut h = Harness::new(move |req| if req.cmd == CMD_HELLO { handler(req) } else { vec![] });
        let mut send = h.send();
        let report = h.session.hello(&mut send).await.unwrap_or_else(|e| panic!("{name}: 不得拒连: {e}"));

        assert_eq!(report.caps, 0, "{name}");
        assert!(report.device_model.is_empty(), "{name}");
        assert!(report.caps_fallback, "{name}");
        assert!(report.caps_warning.is_some(), "{name}");
        assert!(h.session.hello_caps.is_fallback(), "{name}");

        for cmd in [CMD_ESTOP, CMD_MOTOR_CTRL, CMD_SERVO_CTRL, CMD_CHASSIS_MOVE] {
            assert!(!h.session.supports(cmd), "{name}: 0x{cmd:02X} 未获能力位，必须拒绝");
        }
        assert!(!h.session.supports_motion(), "{name}");
        // v1.2 features stay available, and the profile is the documented fallback.
        assert!(h.session.supports(CMD_SET) && h.session.supports(CMD_SAVE), "{name}");
        assert!(h.session.profile.is_generic(), "{name}");
        assert!(!h.session.hello_caps.has_tail(), "{name}");
    }
}

#[tokio::test]
async fn single_write_updates_local_value_from_readback() {
    let store = seeded();
    let mut h = Harness::new(device_handler(store.clone(), None));
    h.session.pset = Some(ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0));
    let mut send = h.send();
    let mut read = h.send();
    let out = h.session.write_param("POS_KP", 3.5, &mut send, &mut read).await.unwrap();
    assert_eq!(out.result, ChangeResult::Applied, "{out:?}");
    assert_eq!(out.previous, Some(2.4));
    assert!((out.readback.unwrap() - 3.5).abs() < 1e-6);
    assert!((h.session.values["POS_KP"] - 3.5).abs() < 1e-6);
    assert!((h.session.pset.as_ref().unwrap().value("POS_KP").unwrap() - 3.5).abs() < 1e-6);
    assert_eq!(store.lock().unwrap()["POS_KP"], 3.5);
}

#[tokio::test]
async fn trigger_ack_succeeds_without_readback_or_reusable_value() {
    for id in ["ESTOP_RESET", "LIFT_ZERO"] {
        let t = trigger_table();
        let mut h = Harness::with_table(
            t.clone(),
            |req| match req.cmd {
                CMD_SET => {
                    let (_, value) = protocol::parse_set(&req.payload).unwrap();
                    assert_eq!(value.as_f64(), 1.0);
                    vec![Frame::response(CMD_SET, req.seq, ResultCode::Accepted, vec![]).unwrap()]
                }
                // Pulse latches self-clear, so GET cannot verify a requested 1.
                CMD_GET => {
                    let id = protocol::parse_get(&req.payload).unwrap();
                    vec![Frame::response(CMD_GET, req.seq, ResultCode::Accepted,
                        encode_get_response(&id, Value::Uint8(0))).unwrap()]
                }
                _ => vec![],
            },
            None,
        );
        if id == "ESTOP_RESET" {
            h.session.state = DeviceState::Fault;
        }
        h.session.pset = Some(ParamSet::from_defaults(&t, "x", "uid", vec!["car".into()], 0));
        let mut send = h.send();
        let mut read = h.send();
        let out = h.session.write_param(id, 1.0, &mut send, &mut read).await.unwrap();
        assert!(out.ok(), "{id}: ACK must not fail because the pulse reads back 0");
        assert!(out.readback_ok, "{id}: no retained value needs verification");
        assert_eq!(out.readback, None, "ACK-only is not a measured result");
        assert_eq!(out.device_value, None, "ACK must not invent a retained 1");
        assert_eq!(out.result, ChangeResult::Applied);
        assert!(out.message.contains("接收") && out.message.contains("不表示"));
        assert_eq!(h.frames.load(Ordering::Relaxed), 1, "no immediate GET for a pulse");
        assert!(!h.session.values.contains_key(id));
        let pset = h.session.pset.as_ref().unwrap();
        assert!(!pset.values.contains_key(id));
        assert_eq!(pset.pset_version, 1);
        let entry = pset.change_log.last().unwrap();
        assert_eq!(entry.new_value, 1.0, "retain the explicit command in the audit only");
        assert_eq!(entry.result, ChangeResult::Applied);
    }
}

#[tokio::test]
async fn explicit_trigger_writes_preserve_state_validation() {
    for (id, state) in [
        ("LIFT_ZERO", DeviceState::Fault),
        ("ESTOP_RESET", DeviceState::Disconnected),
        ("ESTOP_RESET", DeviceState::SelfTest),
        ("ESTOP_RESET", DeviceState::Calibrating),
    ] {
        let mut h = Harness::with_table(trigger_table(), |_| vec![], None);
        h.session.state = state;
        let mut send = h.send();
        let mut read = h.send();
        let err = h.session.write_param(id, 1.0, &mut send, &mut read).await.unwrap_err();
        assert_eq!(err.code, errors::STATE_NOT_ALLOWED);
        assert_eq!(h.frames.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn trigger_readback_never_enters_reusable_values() {
    let t = trigger_table();
    let mut h = Harness::with_table(
        t.clone(),
        |req| {
            let id = protocol::parse_get(&req.payload).unwrap();
            vec![Frame::response(CMD_GET, req.seq, ResultCode::Accepted,
                encode_get_response(&id, Value::Uint8(1))).unwrap()]
        },
        None,
    );
    h.session.pset = Some(ParamSet::from_defaults(&t, "x", "uid", vec!["car".into()], 0));
    let mut send = h.send();
    for id in ["ESTOP_RESET", "LIFT_ZERO"] {
        h.session.values.insert(id.into(), 1.0);
        h.session.pset.as_mut().unwrap().values.insert(id.into(), crate::paramset::StoredValue {
            value: 1.0, wire_type: ValueType::Uint8.byte(), updated_at_ms: 0,
        });
        assert_eq!(h.session.read_param(id, &mut send).await.unwrap(), 1.0);
        assert!(!h.session.values.contains_key(id));
        assert!(!h.session.pset.as_ref().unwrap().values.contains_key(id));
    }
}

#[tokio::test]
async fn trigger_lost_ack_is_never_retried_even_with_action_dedup() {
    for dedup in [false, true] {
        for id in ["ESTOP_RESET", "LIFT_ZERO"] {
            let t = trigger_table();
            let mut h = Harness::with_table(t.clone(), |_| vec![], None);
            h.session.client.set_action_dedup(dedup);
            h.session.client.set_policy(RetryPolicy {
                timeout: Duration::from_millis(20), max_attempts: 3,
            });
            h.session.pset = Some(ParamSet::from_defaults(&t, "x", "uid", vec!["car".into()], 0));
            let mut send = h.send();
            let mut read = h.send();
            let out = h.session.write_param(id, 1.0, &mut send, &mut read).await.unwrap();
            assert_eq!(h.frames.load(Ordering::Relaxed), 1, "{id}, dedup={dedup}");
            assert!(!out.ok());
            assert_eq!(out.result, ChangeResult::Timeout);
            assert!(out.message.contains("未知"));
            let pset = h.session.pset.as_ref().unwrap();
            assert!(!pset.values.contains_key(id));
            assert_eq!(pset.change_log.len(), 1);
            assert_eq!(pset.change_log[0].result, ChangeResult::Timeout);
        }
    }
}

#[tokio::test]
async fn trigger_rejection_preserves_the_device_code_and_audit_without_retry() {
    for id in ["ESTOP_RESET", "LIFT_ZERO"] {
        for code in [ResultCode::StateNotAllowed, ResultCode::Busy] {
            let t = trigger_table();
            let mut h = Harness::with_table(
                t.clone(),
                move |req| {
                    assert_eq!(req.cmd, CMD_SET);
                    vec![Frame::response(CMD_SET, req.seq, code, vec![]).unwrap()]
                },
                None,
            );
            h.session.client.set_action_dedup(true);
            h.session.pset = Some(ParamSet::from_defaults(&t, "x", "uid", vec!["car".into()], 0));
            let mut send = h.send();
            let mut read = h.send();
            let out = h.session.write_param(id, 1.0, &mut send, &mut read).await.unwrap();
            assert_eq!(out.result, ChangeResult::Rejected);
            assert_eq!(out.code, code.error_code());
            assert!(!out.ok());
            assert_eq!(out.readback, None);
            assert_eq!(h.frames.load(Ordering::Relaxed), 1);
            let pset = h.session.pset.as_ref().unwrap();
            assert!(!pset.values.contains_key(id));
            assert_eq!(pset.change_log[0].code, code.error_code());
        }
    }
}

#[tokio::test]
async fn group_download_excludes_legacy_triggers_and_trigger_only_is_a_noop() {
    for group in ["diff", "触发命令"] {
        let t = trigger_table();
        let store = seeded();
        let mut h = Harness::with_table(t.clone(), device_handler(store.clone(), None), None);
        let mut pset = ParamSet::from_defaults(&t, "x", "uid", vec!["car".into()], 0);
        // Simulate legacy/in-memory values, bypassing normal insertion and deserialization.
        for id in ["ESTOP_RESET", "LIFT_ZERO"] {
            pset.values.insert(id.into(), crate::paramset::StoredValue {
                value: 1.0, wire_type: ValueType::Uint8.byte(), updated_at_ms: 0,
            });
        }
        h.session.pset = Some(pset);
        let mut values = BTreeMap::from([
            ("ESTOP_RESET".into(), 1.0), ("LIFT_ZERO".into(), 1.0),
        ]);
        if group == "diff" {
            values.insert("POS_KP".into(), 3.5);
        } else {
            // Bulk writes must not inherit the single-write fault-reset exception.
            h.session.state = DeviceState::Fault;
            h.session.device_pset_ver = 7; // Excluded-only batches are no-ops, even with stale versions.
        }
        let mut send = h.send();
        let mut read = h.send();
        let out = h.session.write_group(group, &values, &mut send, &mut read).await.unwrap();
        let expected = usize::from(group == "diff");
        assert_eq!(out.applied, expected);
        assert_eq!(out.failed, 0);
        assert_eq!(out.items.len(), expected);
        assert_eq!(out.version_bumped, expected > 0);
        assert_eq!(h.frames.load(Ordering::Relaxed), expected * 3); // SET, GET, version
        assert!(!store.lock().unwrap().contains_key("ESTOP_RESET"));
        assert!(!store.lock().unwrap().contains_key("LIFT_ZERO"));
    }
}

#[tokio::test]
async fn group_download_excludes_triggers_missing_from_the_table() {
    let mut h = Harness::new(|_| panic!("an unknown-table trigger must never be sent"));
    let values = BTreeMap::from([("ESTOP_RESET".into(), 1.0), ("LIFT_ZERO".into(), 1.0)]);
    let mut send = h.send();
    let mut read = h.send();
    let out = h.session.write_group("legacy", &values, &mut send, &mut read).await.unwrap();
    assert_eq!(out.applied, 0);
    assert_eq!(out.failed, 0);
    assert!(!out.version_bumped);
    assert_eq!(h.frames.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn trigger_list_readback_does_not_become_a_reusable_target() {
    let mut t = trigger_table();
    t.params.retain(|p| p.id == "ESTOP_RESET" || p.id == "LIFT_ZERO");
    let mut h = Harness::with_table(
        t,
        |req| {
            assert_eq!(req.cmd, CMD_LIST);
            let index = protocol::parse_list_request(&req.payload).unwrap();
            let id = if index == 0 { "ESTOP_RESET" } else { "LIFT_ZERO" };
            let item = ListItem {
                total: 2, index, id: ParamId::new(id).unwrap(),
                value: Value::Uint8(1),
            };
            vec![Frame::response(CMD_LIST, req.seq, ResultCode::Accepted,
                encode_list_response(&item).unwrap()).unwrap()]
        },
        None,
    );
    let mut send = h.send();
    let out = h.session.read_all(&mut send).await.unwrap();
    assert_eq!(out.source, "list");
    for id in ["ESTOP_RESET", "LIFT_ZERO"] {
        assert!(!out.values.contains_key(id));
        assert!(!h.session.values.contains_key(id));
    }
}

#[tokio::test]
async fn apply_diff_excludes_trigger_entries_even_when_supplied_directly() {
    let t = trigger_table();
    let store = seeded();
    let mut h = Harness::with_table(t.clone(), device_handler(store.clone(), None), None);
    h.session.pset = Some(ParamSet::from_defaults(&t, "x", "uid", vec!["car".into()], 0));
    let entries = BTreeMap::from([
        ("ESTOP_RESET".into(), 1.0), ("LIFT_ZERO".into(), 1.0), ("POS_KP".into(), 3.5),
    ]);
    let mut send = h.send();
    let mut read = h.send();
    let out = h.session.apply_diff(&entries, &mut send, &mut read).await.unwrap();
    assert_eq!(out.applied, 1);
    assert_eq!(out.items[0].param_id, "POS_KP");
    assert_eq!(h.frames.load(Ordering::Relaxed), 3);
    assert!(!store.lock().unwrap().contains_key("ESTOP_RESET"));
    assert!(!store.lock().unwrap().contains_key("LIFT_ZERO"));
}

#[tokio::test]
async fn motion_32_34_surface_state04_and_busy09_without_retry_or_status_change() {
    for cmd in [CMD_MOTOR_CTRL, CMD_CHASSIS_MOVE] {
        for code in [ResultCode::StateNotAllowed, ResultCode::Busy] {
            let mut h = Harness::new(move |req| {
                if req.cmd == CMD_HELLO {
                    return hello_frame_v13(req, CAP_MOTOR_CTRL | CAP_CHASSIS_DIFF, "Example_Car");
                }
                assert_eq!(req.cmd, cmd);
                vec![Frame::response(req.cmd, req.seq, code, vec![]).unwrap()]
            });
            let mut send = h.send();
            h.session.hello(&mut send).await.unwrap();
            let out = if cmd == CMD_MOTOR_CTRL {
                h.session.motor_ctrl(0, 1, 4.0, 100, &mut send).await.unwrap()
            } else {
                h.session.chassis_move(1, 100.0, 10.0, 100, &mut send).await.unwrap()
            };
            assert!(!out.ok);
            assert!(!out.unconfirmed, "a rejection is known, not an unknown timeout");
            assert_eq!(out.result, code.byte());
            assert_eq!(out.attempts, 1);
            assert!(out.message.is_some());
            assert_eq!(h.frames.load(Ordering::Relaxed), 2, "HELLO + one action, no retry");
            assert_eq!(h.session.state, DeviceState::Idle);
            assert_eq!(h.session.keepalive.interval_ms(), PING_INTERVAL_IDLE_MS);
        }
    }
}

#[tokio::test]
async fn rejected_write_keeps_both_sides_and_records_the_code() {
    let store = seeded();
    let mut h = Harness::new(device_handler(store.clone(), Some("POS_KP".into())));
    h.session.pset = Some(ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0));
    h.session.values.insert("POS_KP".into(), 2.4);
    let mut send = h.send();
    let mut read = h.send();
    let out = h.session.write_param("POS_KP", 3.5, &mut send, &mut read).await.unwrap();
    assert_eq!(out.result, ChangeResult::Rejected);
    assert_eq!(out.code, Some(errors::UNSUPPORTED_PARAM));
    assert_eq!(h.session.values["POS_KP"], 2.4);
    assert_eq!(store.lock().unwrap()["POS_KP"], 2.4);
    let pset = h.session.pset.as_ref().unwrap();
    assert_eq!(pset.value("POS_KP"), Some(2.4));
    assert_eq!(pset.change_log.len(), 1);
    assert_eq!(pset.change_log[0].result, ChangeResult::Rejected);
}

#[tokio::test]
async fn timeout_marks_not_applied_without_touching_values() {
    let mut h = Harness::new(|_| vec![]);
    h.session.pset = Some(ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0));
    h.session.values.insert("POS_KP".into(), 2.4);
    let mut send = h.send();
    let mut read = h.send();
    let out = h.session.write_param("POS_KP", 3.5, &mut send, &mut read).await.unwrap();
    assert_eq!(out.result, ChangeResult::Timeout);
    assert!(!out.readback_ok);
    assert_eq!(h.session.values["POS_KP"], 2.4);
    assert_eq!(h.session.pset.as_ref().unwrap().value("POS_KP"), Some(2.4));
    assert_eq!(h.frames.load(Ordering::Relaxed), 2, "timeout retries exactly once");
}

#[tokio::test]
async fn out_of_range_is_blocked_before_any_frame() {
    let mut h = Harness::new(|_| vec![]);
    h.session.values.insert("POS_OUT_LIM".into(), 800.0);
    let mut send = h.send();
    let mut read = h.send();
    let err = h.session.write_param("POS_KP", 100.0, &mut send, &mut read).await.unwrap_err();
    assert_eq!(err.code, errors::DOWNSTREAM_OUT_OF_RANGE);
    assert_eq!(h.frames.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn group_stops_at_first_failure_and_keeps_the_prefix() {
    let store = seeded();
    let mut h = Harness::new(device_handler(store.clone(), Some("POS_KI".into())));
    h.session.pset = Some(ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0));
    let mut values = BTreeMap::new();
    values.insert("POS_KP".to_string(), 3.5);
    values.insert("POS_KD".to_string(), 0.2);
    values.insert("POS_KI".to_string(), 0.5);
    let mut send = h.send();
    let mut read = h.send();
    let out = h.session.write_group("位置环", &values, &mut send, &mut read).await.unwrap();
    assert!(out.partial);
    assert_eq!(out.applied, 1);
    assert_eq!(out.failed, 1);
    assert_eq!(out.stopped_at.as_deref(), Some("POS_KI"));
    assert_eq!(out.items.len(), 2, "items after the failure are not sent");
    assert!(!out.version_bumped);
    assert_eq!(h.session.pset.as_ref().unwrap().pset_version, 1);
    assert_eq!(store.lock().unwrap()["POS_KP"], 3.5);
}

fn twelve_param_table() -> ModelTable {
    let params = (1..=12)
        .map(|i| pdef::ParamMeta {
            id: format!("P{i}"),
            display_name: format!("参数 {i}"),
            group: "G".into(),
            dtype: pdef::DType::Float32,
            unit: String::new(),
            min: 0.0,
            max: 10.0,
            step: 0.1,
            default: 0.0,
            persistence: pdef::Persistence::Ram,
            out_of_range: pdef::OutOfRange::Block,
            access: pdef::Access::Rw,
            param_set_version: 1,
            description: String::new(),
            condition: String::new(),
            migrate: None,
        })
        .collect();
    ModelTable { model: "test".into(), business_type: "test".into(), params }
}

#[tokio::test]
async fn group_of_twelve_stops_at_the_ninth_rejection_without_resending() {
    let t = twelve_param_table();
    let store = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
    let base = device_handler(store.clone(), None);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let mut h = Harness::with_table(
        t.clone(),
        move |req| {
            if req.cmd == CMD_SET {
                // OI-07 / --reject-nth 9:1: the ninth SET answers 0x01.
                if counter.fetch_add(1, Ordering::Relaxed) + 1 == 9 {
                    return vec![
                        Frame::response(CMD_SET, req.seq, ResultCode::OutOfRange, vec![]).unwrap(),
                    ];
                }
            }
            base(req)
        },
        None,
    );
    h.session.pset = Some(ParamSet::from_defaults(&t, "x", "uid", vec!["test".into()], 0));
    h.session.device_pset_ver = 1;
    let values: BTreeMap<String, f64> = (1..=12).map(|i| (format!("P{i}"), i as f64 * 0.1)).collect();
    let mut send = h.send();
    let mut read = h.send();
    let out = h.session.write_group("G", &values, &mut send, &mut read).await.unwrap();
    assert!(out.partial);
    assert_eq!(out.applied, 8);
    assert_eq!(out.failed, 1);
    assert_eq!(out.stopped_at.as_deref(), Some("P9"));
    assert_eq!(out.items.len(), 9, "items after the failure are not sent");
    assert!(!out.version_bumped);
    assert_eq!(h.session.pset.as_ref().unwrap().pset_version, 1);
    // The eight applied items are not re-sent: exactly nine SET transmissions.
    assert_eq!(attempts.load(Ordering::Relaxed), 9);
    let pset = h.session.pset.as_ref().unwrap();
    assert_eq!(pset.change_log.len(), 9);
    assert_eq!(pset.change_log.iter().filter(|c| c.result == ChangeResult::Applied).count(), 8);
    assert_eq!(pset.change_log.iter().filter(|c| c.result != ChangeResult::Applied).count(), 1);
    let store = store.lock().unwrap();
    assert_eq!(store.len(), 8);
    assert!(!store.contains_key("P9"));
}

#[tokio::test]
async fn successful_group_bumps_version_and_writes_it_to_the_device() {
    let store = seeded();
    let written = Arc::new(AtomicUsize::new(0));
    let w = written.clone();
    let base = device_handler(store, None);
    let mut h = Harness::new(move |req| {
        if req.cmd == CMD_PSET_VERSION {
            w.fetch_add(1, Ordering::Relaxed);
        }
        base(req)
    });
    h.session.pset = Some(ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0));
    h.session.device_pset_ver = 1;
    let mut values = BTreeMap::new();
    values.insert("POS_KP".to_string(), 3.5);
    values.insert("POS_KI".to_string(), 0.5);
    let mut send = h.send();
    let mut read = h.send();
    let out = h.session.write_group("位置环", &values, &mut send, &mut read).await.unwrap();
    assert!(!out.partial);
    assert!(out.version_bumped);
    assert_eq!(out.pset_version, 2);
    assert_eq!(h.session.pset.as_ref().unwrap().pset_version, 2);
    assert_eq!(h.session.device_pset_ver, 2);
    assert_eq!(written.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn group_is_refused_when_device_and_local_versions_differ() {
    let mut h = Harness::new(|_| vec![]);
    h.session.pset = Some(ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0));
    h.session.device_pset_ver = 7;
    let mut values = BTreeMap::new();
    values.insert("POS_KP".to_string(), 3.5);
    values.insert("POS_KI".to_string(), 0.5);
    let mut send = h.send();
    let mut read = h.send();
    let err = h.session.write_group("位置环", &values, &mut send, &mut read).await.unwrap_err();
    assert_eq!(err.code, errors::STATE_NOT_ALLOWED);
    assert_eq!(h.frames.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn read_all_falls_back_to_get_and_marks_illegal_values() {
    let t = table();
    let total = t.params.len();
    let mut h = Harness::new(move |req| match req.cmd {
        CMD_LIST => vec![Frame::response(CMD_LIST, req.seq, ResultCode::UnknownCommand, vec![]).unwrap()],
        CMD_GET => {
            let id = protocol::parse_get(&req.payload).unwrap();
            let raw = if id.as_str() == "POS_KP" {
                99.0
            } else {
                t.params.iter().find(|p| p.id == id.as_str()).map(|p| p.default).unwrap_or(0.0)
            };
            let value = if id.as_str() == "ENC_CPR" {
                Value::Uint16(raw as u16)
            } else if id.as_str() == "GYRO_FILT" || id.as_str() == "REPORT_HZ" {
                Value::Uint8(raw as u8)
            } else {
                Value::Float32(raw as f32)
            };
            vec![Frame::response(CMD_GET, req.seq, ResultCode::Accepted, encode_get_response(&id, value)).unwrap()]
        }
        _ => vec![],
    });
    let mut send = h.send();
    let out = h.session.read_all(&mut send).await.unwrap();
    assert_eq!(out.source, "get");
    assert_eq!(out.values.len(), total);
    assert_eq!(out.values["POS_KP"], 99.0);
    assert!(out.illegal.contains(&"POS_KP".to_string()));
    assert!((out.values["POS_KD"] - 0.1).abs() < 1e-6);
}

fn sample_value(p: &pdef::ParamMeta) -> Value {
    match p.dtype {
        DType::Uint16 => Value::Uint16(p.default as u16),
        DType::Uint8 | DType::Enum | DType::Bool => Value::Uint8(p.default as u8),
        _ => Value::Float32(p.default as f32),
    }
}

#[tokio::test]
async fn read_all_skips_table_rows_the_firmware_does_not_implement() {
    let t = table();
    let t2 = t.clone();
    let mut h = Harness::new(move |req| match req.cmd {
        CMD_LIST => {
            let index = protocol::parse_list_request(&req.payload).unwrap();
            // Firmware implements the original 25 rows only; the servo slots are absent.
            let total = 25u16;
            if index >= total {
                return vec![];
            }
            let p = &t2.params[index as usize];
            let item = ListItem {
                total,
                index,
                id: ParamId::new(p.id.clone()).unwrap(),
                value: sample_value(p),
            };
            vec![Frame::response(CMD_LIST, req.seq, ResultCode::Accepted, encode_list_response(&item).unwrap()).unwrap()]
        }
        CMD_GET => {
            let id = protocol::parse_get(&req.payload).unwrap();
            if id.as_str().starts_with("SERVO") {
                return vec![Frame::response(CMD_GET, req.seq, ResultCode::UnsupportedParam, vec![]).unwrap()];
            }
            let p = t2.params.iter().find(|p| p.id == id.as_str()).unwrap();
            vec![Frame::response(CMD_GET, req.seq, ResultCode::Accepted, encode_get_response(&id, sample_value(p))).unwrap()]
        }
        _ => vec![],
    });
    let mut send = h.send();
    let out = h.session.read_all(&mut send).await.unwrap();
    assert_eq!(out.source, "list+get");
    assert_eq!(out.values.len(), 25);
    assert!(!out.values.contains_key("SERVO1_ANGLE"));
}

#[tokio::test]
async fn list_sweep_reads_every_item_by_index() {
    let t = table();
    let total = t.params.len() as u16;
    assert_eq!(total, 33);
    let t2 = t.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let mut h = Harness::new(move |req| match req.cmd {
        CMD_LIST => {
            count.fetch_add(1, Ordering::Relaxed);
            let index = protocol::parse_list_request(&req.payload).unwrap();
            let p = &t2.params[index as usize];
            let item = ListItem {
                total,
                index,
                id: ParamId::new(p.id.clone()).unwrap(),
                value: sample_value(p),
            };
            vec![Frame::response(CMD_LIST, req.seq, ResultCode::Accepted, encode_list_response(&item).unwrap()).unwrap()]
        }
        _ => vec![],
    });
    let mut send = h.send();
    let out = h.session.read_all(&mut send).await.unwrap();
    assert_eq!(out.source, "list");
    assert_eq!(out.values.len(), t.params.len());
    assert_eq!(out.values["POS_KP"], 2.4f32 as f64);
    // One request per item, no GET fallback.
    assert_eq!(calls.load(Ordering::Relaxed), t.params.len());
}

#[tokio::test]
async fn list_total_change_restarts_once_then_fails_with_1007() {
    let t = table();
    let t2 = t.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let mut h = Harness::new(move |req| match req.cmd {
        CMD_LIST => {
            count.fetch_add(1, Ordering::Relaxed);
            let index = protocol::parse_list_request(&req.payload).unwrap();
            // Acceptance case: at the 10th item `total` grows by one.
            let total = if index >= 9 { 34 } else { 33 };
            let p = &t2.params[index as usize];
            let item = ListItem {
                total,
                index,
                id: ParamId::new(p.id.clone()).unwrap(),
                value: sample_value(p),
            };
            vec![Frame::response(CMD_LIST, req.seq, ResultCode::Accepted, encode_list_response(&item).unwrap()).unwrap()]
        }
        _ => vec![],
    });
    let mut send = h.send();
    let err = h.session.read_all(&mut send).await.unwrap_err();
    assert_eq!(err.code, errors::L2_FRAME_FORMAT);
    assert!(err.message.contains("total"));
    // 10 requests in the first sweep + 10 in the restart.
    assert_eq!(calls.load(Ordering::Relaxed), 20);
}

#[tokio::test]
async fn list_index_mismatch_is_discarded_and_requested_again() {
    let t = table();
    let t2 = t.clone();
    let total = t.params.len();
    let wrong_once = Arc::new(AtomicUsize::new(0));
    let flag = wrong_once.clone();
    let mut h = Harness::new(move |req| match req.cmd {
        CMD_LIST => {
            let index = protocol::parse_list_request(&req.payload).unwrap();
            let answered = if index == 1 && flag.fetch_add(1, Ordering::Relaxed) == 0 {
                0 // wrong index once; the host must discard it and re-request index 1
            } else {
                index
            };
            let p = &t2.params[answered as usize];
            let item = ListItem {
                total: t2.params.len() as u16,
                index: answered,
                id: ParamId::new(p.id.clone()).unwrap(),
                value: sample_value(p),
            };
            vec![Frame::response(CMD_LIST, req.seq, ResultCode::Accepted, encode_list_response(&item).unwrap()).unwrap()]
        }
        _ => vec![],
    });
    let mut send = h.send();
    let out = h.session.read_all(&mut send).await.unwrap();
    assert_eq!(out.source, "list");
    assert_eq!(out.values.len(), total);
    assert_eq!(out.values["POS_KI"], 0.0);
}

#[tokio::test]
async fn report_rate_uses_the_device_echo() {
    let mut h = Harness::new(|req| {
        if req.cmd == CMD_REPORT_RATE {
            vec![Frame::response(CMD_REPORT_RATE, req.seq, ResultCode::Accepted, vec![20]).unwrap()]
        } else {
            vec![]
        }
    });
    let mut send = h.send();
    assert_eq!(h.session.set_report_rate(20, &mut send).await.unwrap(), 20);
    assert_eq!(h.session.report_hz, 20);
    let err = h.session.set_report_rate(0, &mut send).await.unwrap_err();
    assert_eq!(err.code, errors::DOWNSTREAM_OUT_OF_RANGE);
    assert_eq!(h.frames.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn calibration_is_an_action_with_mask_validation() {
    let mut h = Harness::new(|req| {
        if req.cmd == CMD_ZERO_CALIB {
            vec![Frame::response(CMD_ZERO_CALIB, req.seq, ResultCode::InProgress, vec![]).unwrap()]
        } else {
            vec![]
        }
    });
    let mut send = h.send();
    let err = h.session.zero_calib(0x09, &mut send).await.unwrap_err();
    assert_eq!(err.code, errors::ILLEGAL_VALUE);
    assert_eq!(h.frames.load(Ordering::Relaxed), 0);
    assert_eq!(h.session.zero_calib(0x07, &mut send).await.unwrap(), CalibReply::InProgress);
}

// --- Phase 4: anomaly recovery (R16/V14) ------------------------------------------------

#[tokio::test]
async fn hello_with_other_proto_version_is_rejected_with_1005() {
    let mut h = Harness::new(|req| {
        if req.cmd == CMD_HELLO {
            HelloInfo {
                proto_ver: SUPPORTED_PROTO_VER + 1,
                state: DeviceState::Idle.report_value(),
                uid: [0x11; 12],
                fw_ver: 0x0102,
                pset_ver: 0,
                rate: 50,
            }
            .encode_frame(req.seq)
            .map(|f| vec![f])
            .unwrap_or_default()
        } else {
            vec![]
        }
    });
    let mut send = h.send();
    let err = h.session.hello(&mut send).await.unwrap_err();
    assert_eq!(err.code, errors::PROTOCOL_VERSION_MISMATCH);
    assert!(err.message.contains("协议版本不匹配"), "{}", err.message);
    assert!(h.session.hello.is_none(), "a mismatched HELLO must not be cached");
}

#[tokio::test]
async fn link_loss_mid_group_keeps_applied_items_and_stops() {
    let store = seeded();
    // SET + GET(readback) of the first item, then the cable is pulled.
    let mut h = Harness::new_dropping(device_handler(store.clone(), None), Some(2));
    h.session.pset = Some(ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0));
    let mut values = BTreeMap::new();
    values.insert("POS_KP".to_string(), 3.5);
    values.insert("POS_KI".to_string(), 0.5);
    let mut send = h.send();
    let mut read = h.send();
    let out = h.session.write_group("位置环", &values, &mut send, &mut read).await.unwrap();
    assert!(out.partial, "link loss must mark the batch partial");
    assert_eq!(out.applied, 1, "the first item stays applied");
    assert_eq!(out.stopped_at.as_deref(), Some("POS_KI"));
    assert!(!out.version_bumped, "a partial batch must not bump the version");
    assert_eq!(h.session.pset.as_ref().unwrap().pset_version, 1);
    assert_eq!(store.lock().unwrap()["POS_KP"], 3.5);
    assert_ne!(store.lock().unwrap()["POS_KI"], 0.5, "the failed item was not written");
}

#[tokio::test]
async fn servo_batch_writes_every_slot_and_keeps_going_after_a_rejection() {
    let store = seeded();
    let mut h = Harness::new(device_handler(store.clone(), Some("SERVO2_ANGLE".into())));
    let mut pset = ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 5);
    pset.pset_version = 5;
    h.session.pset = Some(pset);
    h.session.device_pset_ver = 5;
    let mut send = h.send();
    let mut read = h.send();
    let out = h
        .session
        .write_servos(&[(1, 30.0), (2, 60.0), (3, 120.0)], &mut send, &mut read)
        .await
        .unwrap();
    assert_eq!(out.applied, 2, "{out:?}");
    assert_eq!(out.failed, 1);
    assert_eq!(out.servos.len(), 3);
    assert_eq!(out.servos[1].param_id, "SERVO2_ANGLE");
    assert_eq!(out.servos[1].result, ChangeResult::Rejected);
    assert_eq!(store.lock().unwrap()["SERVO1_ANGLE"], 30.0);
    assert_eq!(store.lock().unwrap()["SERVO3_ANGLE"], 120.0);
    assert_eq!(store.lock().unwrap()["SERVO2_ANGLE"], 90.0, "rejected slot keeps its value");
    assert_eq!(
        h.session.pset.as_ref().unwrap().pset_version,
        5,
        "servo angles are actions; the parameter-set version must not move"
    );
}

#[tokio::test]
async fn servo_batch_rejects_bad_index_and_range_before_sending() {
    let store = seeded();
    let mut h = Harness::new(device_handler(store.clone(), None));
    h.session.pset = Some(ParamSet::from_defaults(&table(), "x", "uid", vec!["car".into()], 0));
    let mut send = h.send();
    let mut read = h.send();
    for bad in [vec![(0u8, 90.0)], vec![(9u8, 90.0)], vec![(1u8, 90.0), (1u8, 120.0)]] {
        let err = h.session.write_servos(&bad, &mut send, &mut read).await.unwrap_err();
        assert_eq!(err.code, errors::ILLEGAL_VALUE, "{bad:?}: {err}");
    }
    let err = h.session.write_servos(&[(1, 300.0)], &mut send, &mut read).await.unwrap_err();
    assert_eq!(err.code, errors::DOWNSTREAM_OUT_OF_RANGE, "{err}");
    assert_eq!(store.lock().unwrap()["SERVO1_ANGLE"], 90.0, "nothing was sent");
}

/// A motion burst shorter than the idle keepalive period must still feed the firmware's
/// 1500 ms command-gap watchdog: entering motion re-arms the schedule with the 400 ms period.
#[test]
fn entering_motion_rearms_the_keepalive() {
    let mut k = Keepalive::new();
    let t0 = Instant::now();
    k.schedule_after(t0); // idle: next PING due 700 ms later
    assert!(!k.is_due(t0 + Duration::from_millis(600)));
    k.set_motion_at(true, t0 + Duration::from_millis(500));
    assert!(
        k.is_due(t0 + Duration::from_millis(1000)),
        "motion cadence re-arms to 400 ms, well inside the device watchdog"
    );
}
