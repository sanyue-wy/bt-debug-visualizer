//! Host-only safety regressions. Scripted transport; no hardware, server or app launch.
use bt_debugd::{configmap::Maps, host::{self, AutotuneOp, HostHandle}, metrics::Metrics,
    pipeline::{Pipeline, ServerEvent}, session::DeviceRuntime, settings::Performance};
use device::DeviceState;
use protocol::{Frame, Heartbeat, HelloCaps, HelloInfo, ResultCode, StateReport};
use session::{Client, RetryPolicy, TuneConfirm};
use std::{collections::BTreeMap, future::{poll_fn, Future}, path::{Path, PathBuf}, pin::Pin,
    sync::{Arc, Mutex, RwLock, atomic::{AtomicBool, Ordering}}, task::Poll, time::Duration};
use tokio::sync::{broadcast, mpsc};
use transport::{BluetoothTransport, TransportError};

fn decode(wire: &[u8]) -> Frame {
    Frame::decode(&framing::Deframer::new().push(wire).remove(0).unwrap()).unwrap()
}

fn state_frame(state: u8, reason: u8) -> Frame {
    Frame::device(protocol::CMD_STATE, protocol::encode_state_report(StateReport { state, reason })).unwrap()
}

fn heartbeat_frame(state: u8) -> Frame {
    Frame::device(protocol::CMD_HEARTBEAT, protocol::encode_heartbeat(Heartbeat { state })).unwrap()
}

fn response(req: &Frame) -> Frame {
    if req.cmd == protocol::CMD_HELLO {
        return HelloInfo { proto_ver: protocol::PROTO_VER_V1_3, state: DeviceState::Idle.report_value(),
            uid: [0x22; 12], fw_ver: 1, pset_ver: 0, rate: 50 }
            .encode_frame_with_tail(req.seq, &HelloCaps { caps: 0x4f,
                device_model: "example_car_warman39".into(), warning: None }).unwrap();
    }
    let payload = if req.cmd == protocol::CMD_GET {
        let id = protocol::parse_get(&req.payload).unwrap();
        protocol::encode_get_response(&id, protocol::Value::Float32(1.0))
    } else { Vec::new() };
    Frame::response(req.cmd, req.seq, ResultCode::Accepted, payload).unwrap()
}

struct Wire {
    client: Arc<Client>,
    frames: mpsc::UnboundedSender<Frame>,
    hold: Arc<AtomicBool>,
}
impl BluetoothTransport for Wire {
    fn connect(&mut self) -> Result<(), TransportError> { Ok(()) }
    fn disconnect(&mut self) {}
    fn is_connected(&self) -> bool { true }
    fn write(&mut self, wire: &[u8]) -> Result<(), TransportError> {
        let req = decode(wire);
        self.frames.send(req.clone()).unwrap();
        if !self.hold.swap(false, Ordering::SeqCst) { self.client.on_frame(&response(&req)); }
        Ok(())
    }
    fn on_data(&mut self, _: transport::DataCb) {}
    fn on_state(&mut self, _: transport::StateCb) {}
    fn name(&self) -> &str { "safety-test" }
}

struct Rig {
    host: HostHandle,
    client: Arc<Client>,
    wire: mpsc::UnboundedReceiver<Frame>,
    hold: Arc<AtomicBool>,
    bus: broadcast::Sender<ServerEvent>,
    metrics: Arc<Metrics>,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn new() -> Self {
        let client = Arc::new(Client::new(RetryPolicy { timeout: Duration::from_millis(100), max_attempts: 2 }, true));
        client.set_link(true);
        let (tx, wire) = mpsc::unbounded_channel();
        let hold = Arc::new(AtomicBool::new(false));
        let mut rt = DeviceRuntime::new();
        rt.attach_not_connected(Box::new(Wire { client: client.clone(), frames: tx, hold: hold.clone() }));
        let table = pdef::ModelTable { model: "test".into(), business_type: "test".into(), params:
            ["TEST_KP", "SERVO1_ANGLE", "SERVO2_ANGLE", "ESTOP_RESET", "LIFT_ZERO"].iter().map(|id| pdef::ParamMeta {
                id: (*id).into(), display_name: (*id).into(), group: "test".into(), dtype: pdef::DType::Float32,
                unit: String::new(), min: 0.0, max: 180.0, step: 0.1, default: 1.0,
                persistence: pdef::Persistence::Ram, out_of_range: pdef::OutOfRange::Block,
                access: pdef::Access::Rw, param_set_version: 1, description: String::new(), condition: String::new(), migrate: None,
            }).collect() };
        let (bus, _) = broadcast::channel(256);
        let metrics = Arc::new(Metrics::default());
        let dir = tempfile::tempdir().unwrap();
        // Profile loading uses a sealed sample; parameter storage stays in the temp directory.
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.sample/profiles/example_car_warman39.json");
        std::fs::create_dir(dir.path().join("profiles")).unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&std::fs::read(source).unwrap()).unwrap();
        let mut profile = envelope["payload"].clone();
        profile["autotune"]["actuator"] = "chassis".into();
        profile["autotune"]["motor_id"] = 0.into();
        profile["autotune"]["preconditions"]["wheels_off_ground"] = true.into();
        profile["autotune"]["speed_loop"] = serde_json::json!({"kp": "TEST_KP", "ki": "SERVO1_ANGLE", "kd": "SERVO2_ANGLE"});
        let path = dir.path().join("profiles/example_car_warman39.json");
        std::fs::write(&path, serde_json::to_vec(&profile).unwrap()).unwrap();
        store::seal_file(&path).unwrap();
        let host = host::spawn(client.clone(), Arc::new(Mutex::new(rt)), bus.clone(), metrics.clone(), table,
            Arc::new(gate::Gate::from_rules(Vec::new())), PathBuf::from(dir.path()), "test".into(), vec![],
            Arc::new(RwLock::new(Performance { telemetry_batch_ms: 60_000, ..Default::default() })),
            Arc::new(Maps::default()), Arc::new(RwLock::new(Arc::new(pdef::ActiveProfile::generic_v1_2()))));
        host.set_link(true).expect("test host link should come up");
        host.hello().await.unwrap();
        let mut rig = Self { host, client, wire, hold, bus, metrics, _dir: dir };
        rig.drain();
        rig
    }
    fn drain(&mut self) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Ok(f) = self.wire.try_recv() { frames.push(f); }
        frames
    }
    async fn next(&mut self) -> Frame {
        tokio::time::timeout(Duration::from_secs(2), self.wire.recv()).await.unwrap().unwrap()
    }
    fn ack(&self, req: &Frame) { self.client.on_frame(&response(req)); }
}

// Poll once to synchronously enqueue in a known FIFO order, without letting the actor run.
async fn queue<F: Future>(f: F) -> Pin<Box<F>> {
    let mut f = Box::pin(f);
    poll_fn(|cx| {
        assert!(f.as_mut().poll(cx).is_pending(), "actor has not been scheduled yet");
        Poll::Ready(())
    }).await;
    f
}

#[tokio::test]
async fn estop_preempts_fifo_and_invalidates_every_queued_write_path() {
    let mut r = Rig::new().await;
    let h = r.host.clone();
    r.hold.store(true, Ordering::SeqCst);
    let blocked = queue(h.read_param("TEST_KP".into())).await;
    let request = r.next().await;
    let write = queue(h.write("ESTOP_RESET".into(), 1.0)).await;
    let zero_write = queue(h.write("LIFT_ZERO".into(), 1.0)).await;
    let group = queue(h.write_group("test".into(), BTreeMap::from([("TEST_KP".into(), 2.0)]))).await;
    let servos = queue(h.write_servos(vec![(1, 90.0)])).await;
    let calib = queue(h.zero_calib(1)).await;
    let motor = queue(h.motor_ctrl(0, 1, 10.0, 0)).await;
    let servo = queue(h.servo_ctrl(1, 90.0, 100)).await;
    let chassis = queue(h.chassis_move(0, 10.0, 10.0, 0)).await;
    let save = queue(h.save_flash()).await;
    let reconcile = queue(h.reconcile_version()).await;
    let rate = queue(h.set_report_rate(20)).await;
    let subscribe = queue(h.subscribe_telemetry(vec![0x11], Some(20))).await;
    let start = queue(h.autotune(AutotuneOp::Start { actuator: "chassis".into(), motor_id: None,
        confirm: TuneConfirm { wheels_off_ground: true, ..Default::default() } })).await;
    let cancel = queue(h.autotune(AutotuneOp::Cancel)).await;
    let commit = queue(h.autotune(AutotuneOp::Commit { save_to_flash: true })).await;
    let stop = queue(h.estop("host")).await;
    r.ack(&request);
    let _ = blocked.await;
    assert!(stop.await.unwrap()["ok"].as_bool().unwrap());
    for result in [write.await, zero_write.await, group.await, servos.await, calib.await,
        motor.await, servo.await, chassis.await, save.await, reconcile.await, rate.await,
        subscribe.await, start.await, cancel.await, commit.await] {
        assert_eq!(result.unwrap_err().code, errors::DEVICE_BUSY, "pre-stop intent must be explicitly discarded");
    }
    let frames = r.drain();
    assert_eq!(frames.first().map(|f| f.cmd), Some(protocol::CMD_ESTOP), "stop must beat commands ahead of it in the normal FIFO");
    assert!(!frames.iter().any(|f| matches!(f.cmd, protocol::CMD_SET | protocol::CMD_ZERO_CALIB | protocol::CMD_SAVE)));
}

#[tokio::test]
async fn motion_enqueued_while_estop_is_pending_is_rejected_after_stop() {
    let mut r = Rig::new().await;
    let h = r.host.clone();
    r.hold.store(true, Ordering::SeqCst);
    let blocked = queue(h.read_param("TEST_KP".into())).await;
    let request = r.next().await;
    let stop = queue(h.estop("host")).await;
    let motion = queue(h.motor_ctrl(0, 1, 10.0, 0)).await;
    r.ack(&request);
    let _ = blocked.await;
    assert!(stop.await.unwrap()["ok"].as_bool().unwrap());
    let err = motion.await.unwrap_err();
    assert_eq!(err.code, errors::DEVICE_BUSY);
    assert!(r.drain().iter().all(|frame| frame.cmd != protocol::CMD_MOTOR_CTRL));
}

#[tokio::test]
async fn queued_pre_fault_state_and_heartbeat_cannot_overwrite_fault() {
    let mut r = Rig::new().await;
    let h = r.host.clone();
    r.hold.store(true, Ordering::SeqCst);
    let blocked = queue(h.read_param("TEST_KP".into())).await;
    let request = r.next().await;
    // These normal-state reports sit in FIFO before the urgent fault report.
    h.push(state_frame(DeviceState::Idle.report_value(), 0));
    h.push(heartbeat_frame(DeviceState::Idle.report_value()));
    h.push(state_frame(DeviceState::Fault.report_value(), 0x10));
    r.ack(&request);
    let _ = blocked.await;
    let status = h.status().await.unwrap();
    assert_eq!(status["state"], "fault");
}

#[tokio::test]
async fn safety_stops_discard_autotune_without_rollback_or_reconnect_replay() {
    for stop_kind in ["host", "fault", "disconnect"] {
        let mut r = Rig::new().await;
        r.host.autotune(AutotuneOp::Start { actuator: "chassis".into(), motor_id: None,
            confirm: TuneConfirm { wheels_off_ground: true, ..Default::default() } }).await.unwrap();
        let h = r.host.clone();
        r.hold.store(true, Ordering::SeqCst);
        let blocked = queue(h.read_param("TEST_KP".into())).await;
        let request = r.next().await;
        let old_write = queue(h.write("ESTOP_RESET".into(), 1.0)).await;
        let stop = match stop_kind {
            "host" => Some(queue(h.estop("host")).await),
            "fault" => {
                h.push(Frame::device(protocol::CMD_STATE, vec![DeviceState::Fault.report_value(), protocol::REASON_NO_ENCODER_FB]).unwrap());
                None
            }
            _ => {
                h.set_link(false).expect("test host link should go down");
                h.set_link(true).expect("test host link should come back up");
                None
            }
        };
        r.ack(&request);
        let _ = blocked.await;
        if let Some(stop) = stop { stop.await.unwrap(); }
        h.status().await.unwrap();
        assert!(h.autotune(AutotuneOp::Status).await.is_err(), "{stop_kind}: safety cancel must remove the run, not call tuner.cancel rollback");
        assert_eq!(old_write.await.unwrap_err().code, errors::DEVICE_BUSY, "{stop_kind}: reset cannot clear the new stop");
        // Exercise both the periodic Tick and telemetry pump after a reconnect.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        h.status().await.unwrap();
        assert!(!r.drain().iter().any(|f| matches!(f.cmd, protocol::CMD_SET | protocol::CMD_MOTOR_CTRL | protocol::CMD_SAVE)), "{stop_kind}: no rollback/motion/replay");
    }
}

#[tokio::test]
async fn in_flight_servo_batch_cannot_continue_or_retry_after_estop() {
    let mut r = Rig::new().await;
    let h = r.host.clone();
    r.hold.store(true, Ordering::SeqCst);
    let batch = queue(h.write_servos(vec![(1, 90.0), (2, 100.0)])).await;
    let first = r.next().await;
    assert_eq!(first.cmd, protocol::CMD_SET);
    let stop = queue(h.estop("host")).await;
    assert!(r.wire.try_recv().is_err(), "the currently waiting request is not immediately preempted");
    // Deliberately leave the in-flight SET unanswered: cancellation must block its retry,
    // the readback and the next servo, while allowing this attempt to finish its wait.
    tokio::time::timeout(Duration::from_millis(450), async {
        let _ = batch.await;
        stop.await.unwrap();
    }).await.unwrap();
    let frames = r.drain();
    assert!(!frames.iter().any(|f| f.cmd == protocol::CMD_SET || f.cmd == protocol::CMD_GET), "no post-stop retry/readback/next servo");
    assert!(frames.iter().any(|f| f.cmd == protocol::CMD_ESTOP));
}

#[tokio::test]
async fn valid_matched_rx_is_marked_at_ingress_not_when_actor_unblocks() {
    let mut r = Rig::new().await;
    let h = r.host.clone();
    let mut pipeline = Pipeline::new(r.bus.clone(), r.metrics.clone(), r.client.clone(), h.clone());
    r.hold.store(true, Ordering::SeqCst);
    let blocked = queue(h.read_param("TEST_KP".into())).await;
    let req = r.next().await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    let age = h.last_rx_age().as_millis();
    assert!(age >= 20);
    pipeline.process(&framing::encode(&response(&req).encode()).unwrap(), false);
    assert!(h.last_rx_age().as_millis() < 15, "matching a reply must mark RX before yielding to the busy actor");
    blocked.await.unwrap();
}

#[tokio::test]
async fn injection_and_invalid_frames_do_not_keep_the_physical_link_alive() {
    let mut r = Rig::new().await;
    let h = r.host.clone();
    let mut pipeline = Pipeline::new(r.bus.clone(), r.metrics.clone(), r.client.clone(), h.clone());
    tokio::time::sleep(Duration::from_millis(25)).await;
    let age = h.last_rx_age().as_millis();
    let push = Frame::device(protocol::CMD_STATE, vec![DeviceState::Idle.report_value(), 0]).unwrap();
    pipeline.process(&framing::encode(&push.encode()).unwrap(), true);
    h.status().await.unwrap(); // let the injected push run too
    assert!(h.last_rx_age().as_millis() >= age, "processing injected pushes must not refresh physical RX");
    pipeline.process(&[0x05, 0x11, 0x22, 0], false);
    assert!(h.last_rx_age().as_millis() >= age, "bad framing is not valid RX activity");
    let wire = framing::encode(&push.encode()).unwrap();
    pipeline.process(&wire[..3], true);
    pipeline.process(&wire[3..], false);
    h.status().await.unwrap();
    assert!(h.last_rx_age().as_millis() >= age, "physical completion of an injected fragment is still injected");
    // A new, entirely physical frame in the same stream must resume marking RX.
    pipeline.process(&wire, false);
    assert!(h.last_rx_age().as_millis() < 15);
    r.drain();
}

#[tokio::test]
async fn safety_stop_interrupts_autotune_cancel_before_queued_baseline_rollback() {
    for stop_kind in ["host", "fault", "disconnect"] {
        let mut r = Rig::new().await;
        let h = r.host.clone();
        h.read_param("TEST_KP".into()).await.unwrap(); // seed a real rollback baseline
        h.autotune(AutotuneOp::Start { actuator: "chassis".into(), motor_id: None,
            confirm: TuneConfirm { wheels_off_ground: true, ..Default::default() } }).await.unwrap();
        r.drain();
        r.hold.store(true, Ordering::SeqCst);
        // Operator cancel normally sends ESTOP followed by baseline SET. Hold that first
        // ESTOP so a new safety event lands while pump_autotune already owns its command Vec.
        let cancel = queue(h.autotune(AutotuneOp::Cancel)).await;
        let tuner_stop = r.next().await;
        assert_eq!(tuner_stop.cmd, protocol::CMD_ESTOP);
        let stop = match stop_kind {
            "host" => Some(queue(h.estop("host")).await),
            "fault" => {
                h.push(Frame::device(protocol::CMD_STATE, vec![DeviceState::Fault.report_value(), protocol::REASON_LIFT_STALL]).unwrap());
                None
            }
            _ => {
                h.set_link(false).expect("test host link should go down");
                h.set_link(true).expect("test host link should come back up");
                None
            }
        };
        r.ack(&tuner_stop);
        let _ = cancel.await;
        if let Some(stop) = stop { stop.await.unwrap(); }
        h.status().await.unwrap();
        assert!(h.autotune(AutotuneOp::Status).await.is_err());
        assert!(!r.drain().iter().any(|f| f.cmd == protocol::CMD_SET), "{stop_kind}: pending baseline rollback must not resume");
    }
}

#[tokio::test]
async fn disconnect_reconnect_cannot_resume_in_flight_group_or_servo_batch() {
    for servos in [false, true] {
        let mut r = Rig::new().await;
        let h = r.host.clone();
        r.hold.store(true, Ordering::SeqCst);
        let batch: Pin<Box<dyn Future<Output = Result<serde_json::Value, session::OpsError>> + '_>> = if servos {
            queue(h.write_servos(vec![(1, 90.0), (2, 100.0)])).await
        } else {
            queue(h.write_group("test".into(), BTreeMap::from([("TEST_KP".into(), 1.0), ("SERVO1_ANGLE".into(), 90.0)]))).await
        };
        let first = r.next().await;
        assert_eq!(first.cmd, protocol::CMD_SET);
        h.set_link(false).expect("test host link should go down");
        h.set_link(true).expect("test host link should come back up");
        r.ack(&first);
        let _ = batch.await;
        h.hello().await.unwrap();
        assert!(!r.drain().iter().any(|f| matches!(f.cmd, protocol::CMD_SET | protocol::CMD_GET | protocol::CMD_PSET_VERSION)), "reconnect must not refresh an old operation's generation");
        // New explicit post-reconnect intent is still possible; cancellation is not an
        // automatic unlock, nor a permanent host-side ban on operator recovery.
        assert!(h.write("TEST_KP".into(), 1.0).await.is_ok());
        assert!(r.drain().iter().any(|f| f.cmd == protocol::CMD_SET));
    }
}

#[tokio::test]
async fn host_estop_blocks_remaining_group_writes_and_version_bump() {
    let mut r = Rig::new().await;
    let h = r.host.clone();
    r.hold.store(true, Ordering::SeqCst);
    let batch = queue(h.write_group("test".into(), BTreeMap::from([("TEST_KP".into(), 1.0), ("SERVO1_ANGLE".into(), 90.0)]))).await;
    let first = r.next().await;
    let stop = queue(h.estop("host")).await;
    r.ack(&first);
    let _ = batch.await;
    stop.await.unwrap();
    assert!(!r.drain().iter().any(|f| matches!(f.cmd, protocol::CMD_SET | protocol::CMD_GET | protocol::CMD_PSET_VERSION)));
}

